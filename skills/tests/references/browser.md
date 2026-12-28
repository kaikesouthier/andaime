# Tests that drive a page

Names are Playwright's (checked for 1.66, December 2026). In Python they are written `to_have_text`, `get_by_role`; for
`waitForResponse` there is `with page.expect_response(...) as r:` around the click.

## What makes it an end-to-end test

- It opens the built product in a browser, does what a person does, and then **loads the page again** or opens another one
  and finds the result there. Without the second look the page may only have changed its own state.
- Assert the record's own value (a name, an amount), not a heading that is also there when the list is empty.
- The product's own API answers for itself. Give a made-up answer (`page.route`) only for another company's service, or
  for one test that wants to see an error on the page.
- Fetching HTML and searching it is no browser test. If no browser starts here, look for one that is installed and give
  its path in `launchOptions.executablePath`. If there is none, the test stays red and your report says so.

## Starting the product

```ts
// playwright.config.ts
webServer: {
  command: 'node dist/server.js',               // the built product
  env: { PORT: '0' },
  wait: { stdout: /listening on .*:(?<e2e_port>\d+)/i },    // from 1.57; the port lands in process.env.E2E_PORT
  reuseExistingServer: false,
},
// in the test file
test.use({ baseURL: `http://127.0.0.1:${process.env.E2E_PORT}` });
```

`reuseExistingServer: true` takes whatever already answers on the port: an old build, or another copy of the project.
Before 1.57 start the server in a fixture and read its output there.

## Waiting

| Instead of | Write |
|---|---|
| `waitForTimeout(2000)` | an assertion on what should be there: `await expect(row).toHaveText('Paid')` |
| `waitUntil: 'networkidle'` | the same; pages that poll or stream never become idle |
| `expect(await x.isVisible()).toBe(true)`, `await x.count()` | `await expect(x).toBeVisible()`, `await expect(x).toHaveCount(3)` |
| click, then `waitForResponse` | `const r = page.waitForResponse(...)`, click, `await r` |
| a value that is not on the page | `await expect.poll(() => readRow(id)).toBe('paid')` |

- The assertions on the right try again for 5 seconds. The ones on plain values (`toBe`, `toEqual`) look once. An
  assertion without `await` proves nothing.
- `expect(fn).toPass()` has no limit of its own; give it `{ timeout: 10_000 }`.
- **"It is gone" is true too early.** `toBeHidden()` and `toHaveCount(0)` hold on a page that is still empty. First wait
  for something that shows the loading has ended, or for the thing itself before you remove it.
- A click right after loading does nothing on a page rendered on the server whose scripts are not attached yet. A person
  with a slow line meets the same fault: keep the button disabled until the page is ready, and do not put a sleep into
  the test.
- `alert`, `confirm` and `prompt` are answered with "cancel" by themselves. A test of "delete, then confirm" needs
  `page.once('dialog', d => d.accept())` before the click.

## Finding things

`getByRole('button', { name: 'Save' })` and `getByLabel('Amount')` find what a person finds, and fail when a field has no
label. Use `getByTestId` where the text changes with language or content. Chains of class names and `nth(3)` break with
the next change of the layout. `force: true` clicks what a person could not click.

## Side by side

- Tests in one file run one after the other, files run beside each other. Each test makes its own record with a unique
  name (`testInfo.testId`) and looks only for that one. "The list has 3 rows" fails as soon as another test adds one.
- Sign in once and reuse it with `storageState`. It holds cookies and local storage, IndexedDB only when saved with
  `indexedDB: true`, and never session storage. When tests change things on the account, each worker gets its own
  account (`testInfo.parallelIndex`).
- `page.route` sees nothing that a service worker fetches. Set `serviceWorkers: 'block'` for that test, unless the
  worker is what you test.

## Time on the page

`await page.clock.install({ time })` before `goto`, then `fastForward('30:00')` for "signed out after half an hour".
`setFixedTime` is enough when only the shown date matters. The server's clock does not move with it.

## Faults nobody asserted

A page can look right and throw. Collect them in each test and assert at the end that there were none:

```ts
const faults: string[] = [];
page.on('pageerror', e => faults.push(e.message));
page.on('console', m => { if (m.type() === 'error') faults.push(m.text()); });
page.on('response', r => { if (r.status() >= 500) faults.push(`${r.status()} ${r.url()}`); });
// ... the test ...
expect(faults).toEqual([]);
```

A test that wants to see a refusal takes that one message out of the list, by its text.

## Before you hand in

```sh
npx playwright test f.spec.ts --repeat-each=20 --workers=4 --retries=0 --trace=retain-on-failure --forbid-only
```

With retries a test that fails first and passes later is called "flaky" and the run is a success, unless
`--fail-on-flaky-tests` is set. Take one screenshot at the end of the journey and look at it: is it the page you think?

Sources: playwright.dev/docs (test-assertions, actionability, navigations, network, dialogs, clock, test-webserver,
test-parallel, auth, test-cli, api/class-page).
