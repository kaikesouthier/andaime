// Vitest: every test runs in jsdom, from the panel directory.
import { fileURLToPath } from 'node:url';
import { defineConfig } from 'vitest/config';

export default defineConfig({
  root: fileURLToPath(new URL('..', import.meta.url)),
  // The contract fixtures live beside the panel (`contracts/*.json`); allow the repo root for
  // their `?raw` imports in `src/test/contract.test.ts`.
  server: { fs: { allow: ['..'] } },
  test: {
    environment: 'jsdom',
    include: ['src/**/*.test.ts'],
    restoreMocks: true,
    unstubGlobals: true,
  },
});
