# Old and new side by side

## When it is needed

- Users you cannot change in the same moment: other programs, installed apps, a published package, stored data, messages
  in a queue, an old version that still runs while the new one is being rolled out.
- A replacement too large for one change that can be reviewed.

If all users are in this tree and go out together, change them all at once. Then an alias, a switch or a second
version "for later" is only waste.

## The three steps

| Step | What happens | How to see that it is done |
|---|---|---|
| 1. Add | The new form stands beside the old one. The old one behaves exactly as before. | The old tests pass without an edit. |
| 2. Move | The users change one after another. The program works after each. | Count the users of the old form with one search. Write the command and the number into the report. |
| 3. Remove | The old form goes, with switch, adapter and double writing. | The search finds nothing. For users outside: the count of old calls stayed at 0 for as long as the rarest user needs, for example a monthly job. |

Steps 1 and 2 without step 3 leave the code worse than before. If your task is only one of them, say in the report which
one, how many users are left and what comes next. Do not remove the old form while one user is left.

**Order of roll-out:** to bring in a new form, first everybody who reads learns it, then the writers send it. To take the
old form away, first the writers stop, then the readers forget it.

## By kind

- **Function, class, library:** send all callers through one place first, without a change in behaviour. Then exchange
  what stands behind it. If that place only passes calls on in the end, remove it too.
- **Answer of an interface:** add the new field, fill both from the same source, move the readers, remove the old one. A
  renamed field is one added and one removed.
- **Required input:** first optional, and a missing value means the old behaviour. Required only when all senders send
  it, otherwise requests that worked get a 400.
- **New value in a fixed list** (status, type): old readers may fail on it. Look at what each reader does with an unknown
  value before the first one is sent.
- **Messages and jobs:** those already waiting have the old form. The reader handles both until the queue has been empty
  once after the switch.
- **Sessions, tokens, cache entries, files:** the new code reads what the old one wrote. If you must be able to go back,
  the old code also reads what the new one writes. Test both directions, or use a new key.
- **Routes and pages:** the new part takes only its own paths; everything else goes the old way. Before a catch-all rule
  goes in, list the routes that work today and call each one afterwards. An early match takes over without an error.
- **Stored data:** at every moment one of the two places is the true one; write down which. Write to both, fill in the old
  rows, compare, switch reading, then stop the old writing. Both writes stand in one transaction. If they cannot, one
  will fail alone some day: compare again right before you switch. For the statements open `databases`.

## The switch

- One place decides, and the rest asks it. Two places that read the setting will differ one day.
- Without a setting the old way holds, until the move is decided.
- Test both positions, and the change of position in the middle of something: signed in on the old way, next click on
  the new one.
- Rules both ways need (price, permission, validation) stand in one function that both call. A copied rule drifts apart.

## Compare before you switch

- Run both on real or recorded inputs, answer with the old one, and log each difference with its input.
- Only for reading. If both ways write, send or charge, it happens twice. There, write through one way and compare the
  stored result.
- Report how many were compared as well as how many differed: "0 differences" of 0 comparisons looks the same.
- Explain each difference: a fault in the new one, or an old fault that the task wants gone.

## What comes back from review

- The new design is there with its tests, and the entry still goes to the old one.
- Half moved: the first load of the page reads the old store and the refresh reads the new one.
- An adapter that swallows what the new side cannot do yet. It must fail loudly or go the old way.
- The old tests were deleted with the old code, and their cases exist nowhere now. Move the cases first.

Sources (read December 2026): https://martinfowler.com/bliki/ParallelChange.html ·
https://martinfowler.com/bliki/BranchByAbstraction.html · https://martinfowler.com/bliki/StranglerFigApplication.html ·
https://github.com/github/scientist (comparing while running, and why only for reads)
