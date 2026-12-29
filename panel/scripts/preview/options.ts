// What the preview was started with: its flags, its numbers and where it listens.

export const args = process.argv.slice(2);
export const CHURN = args.includes('--churn');
export const LOAD = args.includes('--load');
export const PERF = args.includes('--perf');
/** `--name=N`, or `fallback`. */
export const numArg = (name: string, fallback: number): number => {
  const v = args.find((a) => a.startsWith(`--${name}=`))?.slice(name.length + 3);
  return v !== undefined && /^\d+$/.test(v) ? Number(v) : fallback;
};
export const LOAD_AGENTS = numArg('agents', 64);
export const LOAD_TASKS = numArg('tasks', 200);
export const PORT = Number(args.find((a) => /^\d+$/.test(a)) ?? process.env['PREVIEW_PORT'] ?? 4791);
export const HOST = '127.0.0.1';
