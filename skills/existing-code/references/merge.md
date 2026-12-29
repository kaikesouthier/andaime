# A merge with the work of others

Below, `main` is the branch you bring in and `HEAD` is your branch. If there is a remote, `git fetch` first and take
`origin/main`: a local `main` is often old.

Some machines do the merge for you, and Git's data is read-only then (`index.lock: Read-only file system`). `git fetch`,
`git merge` and `git checkout -- <file>` fail there, and trying again does not help: you only write the files. `git show`,
`git diff` and `git log` work, so `git show origin/main:<file> > <file>` takes a file as it is on `main`.

## Before

- Do others have your branch already? Then merge. A rebase writes your commits anew, and theirs no longer fit.
- Start from a clean working tree. Then `git merge --abort` brings you back if it goes wrong.
- See what the others did since you branched off: `git log --oneline HEAD..main` and `git diff --stat HEAD...main` (three
  dots: their changes since the common commit). Your own: `git diff --stat main...HEAD`.
- Files on both lists need your eyes even when no conflict appears. Look also whether they have built meanwhile what you
  built: then one of the two goes.

## Each conflict

1. See all three versions, not only two. `git checkout --conflict=diff3 -- <file>` writes the conflict again with the
   common text in the middle, below `|||||||`. It throws away what you had already resolved in that file.
   `git show :1:<path from the root>` is the common version, `:2:` ours, `:3:` theirs.
2. Say for each side what it changed against the common text, and why: `git log --merge -p -- <file>` shows the commits.
3. Write the result that does both. Taking one whole side removes the work of the other. Do that only if you can point
   to where its purpose lives now.

In a rebase the words are swapped: `--ours` is the branch you move onto, `--theirs` is your own work.

| Kind | What to do |
|---|---|
| Both added to a list (imports, routes, menu, settings) | Keep both. Then check order, double keys, commas. In a list of routes the order can decide. |
| They moved or deleted the file, you edited it ("deleted by us/them") | Find the new place and make your edit there. Do not bring the old file back. |
| One side only reformatted | Take the formatted text and make the small change again. |
| Both solved the same thing | Keep one, move the callers of the other to it, delete the other with its test. |
| Both added a migration with the same number or parent | Renumber the one that is not yet on `main`. Never change one that has already run somewhere. Django: `makemigrations --merge`. |
| Lock file | See below. |
| Generated file, compiled styles, client from a schema | Resolve the source, then run the generator. Do not merge the output by hand. |
| Expected pictures or snapshots | Make them again after the merge and look at them. They now show both changes. |
| Tests | Keep the cases of both sides. A case that fails now is a finding, not a leftover. |

**Lock files.** Resolve the manifest by hand first. Then:

- npm: `npm install --package-lock-only`; pnpm: `pnpm install`. Both read a lock file with conflict marks and join it (tried with npm 11).
- cargo, composer and others: take the lock file of `main` whole, then run your own small command again (`cargo check`,
  `composer require …`), so that only your change comes on top.
- Then see that lock and manifest agree: `npm ci`, `pnpm install --frozen-lockfile`, `cargo build --locked`.

## No conflict, and broken all the same

Git compares lines, not meaning. The usual cases:

- They renamed or removed a function, or added a required argument; you added a call in the old form.
- They changed an answer or a field; your new page reads the old one.
- They tightened a rule (login, validation); your new route or test data does not meet it.
- Both took the same number, port, key, route or file name in different files.
- They extended an interface; your fake or second implementation lacks the new part.

How to find them: build and type check, then the tests of **both** sides, not only yours. In languages without a type
check, take each name from `git diff HEAD...main | grep -E '^-.*(def|function|class|export) '` and search your code
for it. Take that list before the merge is committed; afterwards the command shows nothing.

## After

- `git diff --check HEAD` before the merge is committed: it reports "leftover conflict marker".
- **The best check:** right after `main` is merged in, `git diff main` must read like your task and nothing else. Each
  removed line in it is one you meant to remove. A removed line you do not know is the work of somebody else that got
  lost.
- Run the program once and use one function of theirs and one of yours that touch the same place.
- Name in the report each conflict where you had to choose, and what you chose. If two purposes contradict each other,
  that is a question for the owner, not for the merge.

Sources (read December 2026): https://git-scm.com/docs/gitmergeconflicts · https://git-scm.com/docs/git-checkout ·
https://git-scm.com/docs/git-diff · https://docs.npmjs.com/cli/v6/configuring-npm/package-locks · https://pnpm.io/git ·
https://doc.rust-lang.org/cargo/faq.html · https://getcomposer.org/doc/articles/resolving-merge-conflicts.md ·
https://docs.djangoproject.com/en/5.2/topics/migrations/
