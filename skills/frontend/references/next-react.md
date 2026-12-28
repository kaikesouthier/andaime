# React and Next.js (App Router)

Checked in December 2026 with Next.js 16.5 and React 19.3. Read the installed version first:
`node -p "require('next/package.json').version"`. From 16.2 on, the documents of exactly that version lie in
`node_modules/next/dist/docs/`; search there before you write from memory. In a React project without Next.js only the
last part counts.

## What changed between versions

| Thing | Up to 15 | 16 |
|---|---|---|
| `params`, `searchParams`, `cookies()`, `headers()` | plain values in 14; promises in 15, plain use still tolerated | only promises: `const { id } = await params` |
| Code before each request | `middleware.ts` | `proxy.ts` with the function `proxy`; the old name still works but is deprecated. Extend the one that is there. |
| Lint | `next lint`, also inside `next build` | both gone: run ESLint itself |
| Bundler of `next build` | webpack | Turbopack; if the project has a `webpack` setting the build stops, and `next build --webpack` keeps the old way |

## Server file or client file

- `'use client'` is the first statement of a file, before the imports, and holds for the whole file. It cannot stand in
  the middle or in a function. A file with `useState`, `useEffect` or `onClick` needs it, or is imported only by files
  that have it. A file without any of these does not get it.
- A client component cannot be `async`. The usual split: `page.tsx` (server) checks the session, loads the data and
  gives plain values to `ThingClient.tsx`. Functions and class instances cannot be passed down, except server actions.
- The page checks the session with the project's helper, like its neighbours. An imported guard that is never called is a
  finding; so is a comment that says the layout does it.
- Nothing is imported from `route.ts`. What page and route both need goes into its own module. If the project has a data
  module that makes the owner checks itself, a server page may call it directly; otherwise it goes through the API.
- `redirect()` works by throwing. Inside `try` your own `catch` swallows it: call it after the block. It answers 307. If a
  `loading.tsx` or `<Suspense>` above has begun to send the page, the status is 200 already, and the browser is sent on
  from inside the page; `notFound()` then gives 200 too. If the task names a status, answer from a route handler or
  before the page (`proxy.ts`).
- Cookies can be read while a page renders, but set or deleted only in a server action or a route handler.

## Data that is old or missing after the build

- Without `cookies()`, `headers()`, `searchParams` or `await connection()`, a page is rendered once, during
  `next build`, and its `fetch` runs then. The build fails because no backend runs, or the page shows the data of that
  moment until the next build. See the table at the end of the build: `○` is fixed, `ƒ` renders for each request. For
  live data put `await connection()` (from `next/server`) before the fetch. Projects with `cacheComponents` have other
  rules: read them in the documents.
- `NEXT_PUBLIC_*` is written into the scripts during the build, and only where it stands in full as
  `process.env.NEXT_PUBLIC_NAME`. A server variable read before any of the calls above is fixed too.
- `useSearchParams()` on a fixed page needs `<Suspense>` around the component that calls it. `next dev` does not
  complain; `next build` fails.
- After a change, the list shows old rows until you call `router.refresh()` or, in a server action, `revalidatePath()`.

## Starting the build

With `output: 'standalone'` the build leaves out the static files, and every page comes without styles:

```sh
npm run build
cp -r public .next/standalone/ 2>/dev/null; cp -r .next/static .next/standalone/.next/
PORT=3000 HOSTNAME=127.0.0.1 node .next/standalone/server.js   # open it under the same host
```

If the project has its own script for this, use that one. In a monorepo `server.js` can lie deeper. `.env.local` is not
copied: set its values when you start. `next build` and `next dev` may write into `tsconfig.json` and `next-env.d.ts`,
and from 16.5 on `next dev` into `AGENTS.md`: look at the diff and take out what the task did not ask for.

## Different on server and browser

A message about hydration, or a part that is gone after loading, comes from a first render that differs: the time, a
random number, the local time zone or language, `localStorage`, `typeof window`, a `<div>` or list inside `<p>`, a button
inside a link. Render the same on both sides: pass the value down from the server, or read it with `useSyncExternalStore`
and a server value as its third argument, with the place reserved. `setState` directly in an effect does it too, but is a
lint error with `eslint-config-next` 16 (`react-hooks/set-state-in-effect`). `suppressHydrationWarning` is for one text such as a
time, not for a component.

## Effects and state

- An effect that depends on an object, list or function made during rendering runs after every render; when it sets state,
  it never stops. Depend on the id or the text, or create the object inside. Watch the request list for ten seconds: it
  must be quiet.
- A loading effect needs an end that ignores late answers: `let old = false; ...; return () => { old = true; }`, and it
  sets state only if `!old`. With Strict Mode each effect runs twice in development, on purpose.
- `useState(props.items)` reads the value only once. When new data comes from above and must be seen, use the prop
  directly or give the component a `key` with the id.
- What can be worked out from props or state is worked out while rendering, not kept in a second state.
- `<form action={fn}>` empties its uncontrolled fields when `fn` ends without throwing, so also when it returns an error.
  Return the typed values and give them back as `defaultValue`.
- Errors thrown while rendering go to `error.tsx`, which is a client file. A failed click or effect does not get there:
  show that yourself.

Sources: https://nextjs.org/docs/app/guides/upgrading/version-16,
https://nextjs.org/docs/app/guides/caching-without-cache-components,
https://nextjs.org/docs/app/api-reference/config/next-config-js/output,
https://nextjs.org/docs/app/api-reference/file-conventions/loading (status codes),
https://nextjs.org/docs/app/guides/preventing-flash-before-hydration, https://react.dev/reference/react/useEffect,
https://react.dev/reference/react-dom/components/form
