// What a schema is, and the check of a value against one.

export type Schema =
  | 'string'
  | 'number'
  | 'boolean'
  | { readonly nullable: Schema }
  | { readonly optional: Schema }
  | { readonly array: Schema }
  | { readonly map: Schema }
  | { readonly tuple: readonly Schema[] }
  | { readonly oneOf: readonly string[] }
  | { readonly anyOf: readonly Schema[] }
  | { readonly object: Readonly<Record<string, Schema>> };

type OptionalKeys<O> = { [K in keyof O]: O[K] extends { readonly optional: Schema } ? K : never }[keyof O];

/** Flattens an intersection of object types into one object type. */
type Flatten<T> = { [K in keyof T]: T[K] };

/** The TypeScript type a schema accepts. */
export type Infer<S> = S extends 'string'
  ? string
  : S extends 'number'
    ? number
    : S extends 'boolean'
      ? boolean
      : S extends { readonly nullable: infer I }
        ? Infer<I> | null
        : S extends { readonly optional: infer I }
          ? Infer<I>
          : S extends { readonly array: infer I }
            ? readonly Infer<I>[]
            : S extends { readonly map: infer I }
            ? Readonly<Record<string, Infer<I>>>
            : S extends { readonly tuple: readonly [infer A, infer B] }
              ? readonly [Infer<A>, Infer<B>]
              : S extends { readonly oneOf: readonly (infer L)[] }
                ? L
                : S extends { readonly anyOf: readonly (infer A)[] }
                  ? Infer<A>
                  : S extends { readonly object: infer O }
                    ? Flatten<
                        { readonly [K in Exclude<keyof O, OptionalKeys<O>>]: Infer<O[K]> } & {
                          readonly [K in OptionalKeys<O>]?: Infer<O[K]>;
                        }
                      >
                    : never;

export class ProtocolError extends Error {
  override name = 'ProtocolError';
  /** The type of the live message that could not be read, if it was one and said it. */
  readonly messageType: string | null;

  constructor(message: string, messageType: string | null = null) {
    super(message);
    this.messageType = messageType;
  }
}

export function isRecord(v: unknown): v is Readonly<Record<string, unknown>> {
  return typeof v === 'object' && v !== null && !Array.isArray(v);
}

function describe(v: unknown): string {
  if (v === null) return 'null';
  if (Array.isArray(v)) return 'an array';
  return typeof v;
}

/** Throws a `ProtocolError` naming the first value that does not match. */
export function check(v: unknown, s: Schema, path = '$'): void {
  const fail = (want: string): never => {
    throw new ProtocolError(`${path}: expected ${want}, got ${describe(v)}`);
  };
  if (s === 'number') {
    if (typeof v !== 'number' || !Number.isFinite(v)) fail('a finite number');
    return;
  }
  if (s === 'string' || s === 'boolean') {
    if (typeof v !== s) fail(`a ${s}`);
    return;
  }
  if ('nullable' in s) {
    if (v !== null) check(v, s.nullable, path);
    return;
  }
  if ('optional' in s) {
    if (v !== undefined) check(v, s.optional, path);
    return;
  }
  if ('array' in s) {
    if (!Array.isArray(v)) return fail('an array');
    v.forEach((item, i) => {
      check(item, s.array, `${path}[${i}]`);
    });
    return;
  }
  if ('map' in s) {
    if (!isRecord(v)) return fail('an object');
    for (const [key, item] of Object.entries(v)) check(item, s.map, `${path}.${key}`);
    return;
  }
  if ('tuple' in s) {
    if (!Array.isArray(v) || v.length !== s.tuple.length) return fail(`an array of ${s.tuple.length}`);
    s.tuple.forEach((item, i) => {
      check(v[i], item, `${path}[${i}]`);
    });
    return;
  }
  if ('oneOf' in s) {
    if (typeof v !== 'string' || !s.oneOf.includes(v)) fail(`one of ${s.oneOf.join(', ')}`);
    return;
  }
  if ('anyOf' in s) {
    const ok = s.anyOf.some((alt) => {
      try {
        check(v, alt, path);
        return true;
      } catch {
        return false;
      }
    });
    if (!ok) fail(s.anyOf.map((alt) => (typeof alt === 'string' ? alt : 'value')).join(' or '));
    return;
  }
  if (!isRecord(v)) return fail('an object');
  for (const [key, sub] of Object.entries(s.object)) check(v[key], sub, `${path}.${key}`);
}

export const num = 'number';
export const str = 'string';
export const bool = 'boolean';
export const when = { anyOf: [num, str] } as const;

/**
 * An object schema's fields with more fields added. A call marked pure, not a spread: the bundler
 * keeps a top-level spread as a possible side effect, which put these schemas in the login bundle.
 */
export function withFields<const A extends Readonly<Record<string, Schema>>, const B extends Readonly<Record<string, Schema>>>(
  a: A,
  b: B,
): A & B {
  return { ...a, ...b };
}

/** Checks `v` against `schema`, throwing a `ProtocolError` naming the first mismatch. */
export function parse<S extends Schema>(v: unknown, schema: S): Infer<S> {
  check(v, schema);
  return v as Infer<S>;
}
