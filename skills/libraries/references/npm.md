# A package for npm

## package.json

```json
{
  "name": "NAME", "version": "0.1.0", "license": "MIT", "type": "module",
  "engines": { "node": ">=22.12" },
  "exports": {
    ".": { "types": "./dist/index.d.ts", "default": "./dist/index.js" },
    "./register": { "types": "./dist/register.d.ts", "default": "./dist/register.js" },
    "./package.json": "./package.json"
  },
  "files": ["dist"],
  "sideEffects": ["./dist/register.js"],
  "scripts": { "prepack": "npm run build" }
}
```

- `exports` is the public surface: what is not listed cannot be imported (`ERR_PACKAGE_PATH_NOT_EXPORTED`). In each entry
  `types` comes first and `default` last, because the first match wins.
- Adding `exports` to a package that had none is a break. List every path callers could use before, also `./package.json`.
- `engines` only warns at installation. Code that needs a newer Node still reaches users of an old one.
- `sideEffects` tells bundlers which files they must keep. No `register` entry and no file that does something on import?
  Then drop that entry above and write `false`. CSS files and a `register` belong into the list, or they vanish from the
  user's build.
- `prepack` runs before `npm pack` and `npm publish`, so nobody ships an old build.

## ES module, CommonJS or both

- New package: ES modules only. `require()` can load them since Node 20.19 and 22.12, which covers every Node line that is
  supported at the end of 2026. The condition: no `await` at the top level, in no file that it loads. Otherwise `require`
  throws `ERR_REQUIRE_ASYNC_MODULE`. `require` then returns the names, and the default export stands under `.default`. So
  export names.
- A package that is CommonJS today stays so, unless the task says otherwise. The switch changes what `require` returns and
  is a break.
- Both formats only if a caller you know needs it (an older Node, a tool that cannot do it). Then one program can load both
  copies: two states, two error classes, `instanceof` false. Keep the logic in one format and let the other only pass it on.
  Each format gets types of its own: `.d.mts` beside `.mjs`, `.d.cts` beside `.cjs`, each in its own `import` or `require` block.

## Types

- A package named in an `import` of your `.d.ts` files is a normal dependency, also when it is an `@types/...`. As a
  development dependency it is missing at the user's.
- Check as a user with strict settings would, in the folder of the trial below. Write `use.mts`, which imports each entry and
  calls each export once. `skipLibCheck` hides errors in `.d.ts` files, so it is off:
  `npx -p typescript tsc --noEmit --strict --skipLibCheck false --module nodenext use.mts`. Plain `npx tsc` in a folder
  without TypeScript fetches another package of that name.
- If the registry is reachable: `npx --yes @arethetypeswrong/cli --pack .` and `npx --yes publint` find wrong entries. For a
  package with ES modules only add `--profile esm-only` to the first, or it asks for the CommonJS form you left out.

## Dependencies

- `peerDependencies`: a host that must exist only once in the program, such as a framework your package plugs into. Give a
  range as wide as you tested, and add the same package to `devDependencies` for your tests. npm installs it for the user
  since version 7. If it can be missing, mark it `optional` in `peerDependenciesMeta` and load it only when used.
- No `workspace:`, `file:` or `link:` in the packed `package.json`. They point to nothing at the user's.

## Files

- Without `files`, npm packs the whole folder except what `.gitignore` names. So a build folder in `.gitignore` is missing,
  and an `.env` that is not in it is shipped. An `.npmignore` replaces the `.gitignore`: what stood only there gets shipped.
- package.json, README, LICENSE and the files of `main` and `bin` always come along.
- Read your own data files with `new URL('./data.json', import.meta.url)`, not from the current folder.

## Try the archive

Run it in the package folder with bash. It installs the archive elsewhere and runs each `js` block of the README there.

```sh
NAME=$(node -p 'require("./package.json").name'); T=$(mktemp -d)
npm pack --pack-destination "$T"
node -e '
const fs = require("fs");
const blocks = [...fs.readFileSync("README.md", "utf8").matchAll(/```js\r?\n([\s\S]*?)```/g)];
if (!blocks.length) throw new Error("no js example in the README");
blocks.forEach((b, i) => fs.writeFileSync(`${process.argv[1]}/readme-${i}.mjs`, b[1]));' "$T"
cd "$T" && npm init -y >/dev/null && npm install ./*.tgz
tar tzf *.tgz
tar xzOf *.tgz package/package.json | grep -E '"(workspace|file|link):'
node --input-type=module -e "console.log(Object.keys(await import('$NAME')))"
node -e "console.log(Object.keys(require('$NAME')))"
for f in readme-*.mjs; do node "$f" || echo "FAILED $f"; done
```

Good: the list has every file and none too many, `grep` finds nothing, both lines show the same names (apart from
`default`, `__esModule` and `module.exports`) and only those you want, no FAILED.

Does an import do something? Save as `side.mjs` in the same folder, then `node side.mjs NAME`. It must print `[] 0 []`:

```js
const before = new Set(Object.getOwnPropertyNames(globalThis)), n = process.eventNames().length;
await import(process.argv[2]);
console.log(Object.getOwnPropertyNames(globalThis).filter(k => !before.has(k)),
  process.eventNames().length - n, process.getActiveResourcesInfo());
```

Sources (read in December 2026): https://docs.npmjs.com/cli/v11/configuring-npm/package-json,
https://nodejs.org/api/packages.html, https://nodejs.org/api/modules.html (loading ES modules with require),
https://www.typescriptlang.org/docs/handbook/declaration-files/publishing.html
