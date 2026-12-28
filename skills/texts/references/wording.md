# Dialogs, errors, mails, selling pages

## Errors

A person needs three things: what is wrong, what to do, what happened to their work. Write one text for each cause the
code can tell apart; when it cannot, say so honestly and do not guess a cause.

| Not | But |
|---|---|
| Invalid input | Enter a name of 3 to 40 characters. |
| This field is required | Enter your mail address. |
| Error 409 | A server named "web-1" exists already. Choose another name. |
| Something went wrong | The server could not be started. Your settings are saved. Try again in a few minutes. |
| Unauthorized | You are signed out. Sign in again; your draft is kept. |
| You forgot the date | Choose a date. |

- The limits in the sentence are the ones in the code. Read them from the same constant as a placeholder.
- "Your draft is kept", "nothing was charged": only after you have seen in the code that it is so.
- Sign-in and password reset give one answer whether or not the address exists ("If there is an account for this
  address, a mail is on its way"). Do not make this text more helpful; open `security`.
- When support can help, show a number they can search for in the log.

## Dialogs before something is lost

- Title: the question with the name of the thing. "Delete the server web-1?"
- Body: what goes, what stays, whether it can be undone. "Its disk is deleted too. Backups stay for 7 days." Each half
  must be true in the code.
- Buttons: "Delete server" and "Keep server". "Cancel" is unclear when the thing itself is a cancellation: "Cancel
  subscription" beside "Cancel".
- A word to type is the name of the thing, or a word from the language file; the comparison uses the same entry. Test it
  in each language.

## After an action

| What the program did | What it may say |
|---|---|
| finished and answered | "Server deleted." |
| put into a queue | "The server is being deleted." Then follow the state to its end. |
| called the mail service, which took it | "We sent a mail to anna@example.com." |
| did it for a part | "3 of 5 files were moved. 2 are open in another program." |
| does not know | "We could not confirm this. Look at the list before you try again." |

## Mails

- Subject: the matter in the first words, with the name of the thing. "Invoice 2041: €24.00 due on 4 March 2026".
- First sentence: what happened or what is wanted. Then the one action, and for security matters what to do "if this was
  not you".
- Language, form of numbers and time zone are the recipient's, from the stored account. The job that sends has no page
  and no visitor.
- Dates with the month as a word, times with their zone. "Tomorrow" is wrong when the mail is read a day later.
- There is a plain text part, with the full link written out and the same facts as the HTML part.
- How to check: write every mail in every language into files with real data, then once with each optional value missing
  ("Hello ," is the usual fault). Read subject, HTML and text. Open each link: it leads to the recipient's language.

## Selling pages that stay true

Take each claim from the task or from the product, and note where it is proven. A sentence without a proof is taken out
or replaced by a strength that is true. Do not fill the gap with a warning about what is missing.

| Kind of sentence | Proof it needs |
|---|---|
| a number (99.9%, 2,000 customers, "3 times faster") | a source with a date, given by the owner or measured |
| a function ("daily backups") | the code or setting that does it, switched on in the plan that is sold |
| "24/7", "in minutes", "always", "all", "unlimited" | the terms or a measurement; otherwise the real limit |
| a customer's voice, a logo, a rating, a certificate | given by the owner; never invented, not even as an example |
| a comparison with others | the owner's source; without one, say what this product does |
| a price | the same source as the order form, with the period and whether tax is in it |

The heading, the table of plans, the questions and answers, the page description and every language make the same claim.
After a change, search for the old number in all of them.

## Words that the law binds

When the page sells to consumers, these are not a matter of taste. Name them in your report; a lawyer decides, not you.
EU (state: end of 2026; details differ by country):

- **The button that orders** says that it costs money: "Order with obligation to pay" or words just as clear, and
  nothing else on it. With a label like "Continue" or "Sign up" the customer is not bound. (Directive 2011/83, Art. 8(2))
- **Withdrawing online:** where the customer has a right to withdraw, the site needs a function for it since 19 June
  2026, easy to find for the whole period: "withdraw from contract here", then "confirm withdrawal", or words just as
  clear. A mail confirms it with date and time. (Directive 2011/83, Art. 11a)
- **A reduced price** shows the earlier one: the lowest of at least the last 30 days. (Directive 98/6, Art. 6a)
- **Reviews** are called reviews of real buyers only if someone checks that they are. Invented ones are forbidden.
  (Directive 2005/29, Annex I, 23b and 23c)
- **"Only today", "free", "your right to 14 days"**: forbidden when the offer does not end, when more than
  delivery must be paid, or when the law gives that right to everyone and the page sells it as special. (Annex I, 7, 20, 10)
- **"Green", "eco", "climate neutral"**: since 27 September 2026 general claims need proven excellent performance, and
  neutral by offsetting may not be said of a product. (Directive 2024/825)

Brazil: a precise statement in advertising binds the seller and becomes part of the contract; leaving out an essential
fact is misleading too. (Law 8.078/1990, Art. 30 and 37)

Sources: https://design-system.service.gov.uk/components/error-message/ ,
https://www.legislation.gov.uk/eudr/2011/83/article/8 , https://www.legislation.gov.uk/eudr/2019/2161/article/2 and
/article/3 , https://www.legislation.gov.uk/eudr/2005/29/annex/I ,
https://eur-lex.europa.eu/eli/dir/2023/2673/oj/eng ,
https://www.eccnet.eu/news/new-law-makes-it-easier-cancel-online-purchases ,
https://enterprise.gov.ie/en/what-we-do/the-business-environment/empowering-consumers-for-the-green-transition/ ,
https://www.planalto.gov.br/ccivil_03/leis/l8078compilado.htm
