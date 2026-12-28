// Small typed DOM helpers. Views build their elements once with `h` and `s`, then patch them with
// the `set*` helpers, which only touch the DOM when a value really changed.

export type AttrValue = string | number | boolean | null | undefined;
export type Attrs = Readonly<Record<string, AttrValue>>;
export type Child = Node | string | number | null | undefined | false | readonly Child[];

const SVG_NS = 'http://www.w3.org/2000/svg';

function append(parent: Node, child: Child): void {
  if (child === null || child === undefined || child === false) return;
  if (typeof child === 'string' || typeof child === 'number') parent.appendChild(document.createTextNode(String(child)));
  else if (child instanceof Node) parent.appendChild(child);
  else for (const c of child) append(parent, c);
}

/** Sets or removes an attribute: `null`, `undefined` and `false` remove it, `true` sets it empty. */
export function setAttr(el: Element, name: string, value: AttrValue): void {
  if (value === null || value === undefined || value === false) {
    if (el.hasAttribute(name)) el.removeAttribute(name);
    return;
  }
  const v = value === true ? '' : String(value);
  if (el.getAttribute(name) !== v) el.setAttribute(name, v);
}

export function setAttrs(el: Element, attrs: Attrs): void {
  for (const [k, v] of Object.entries(attrs)) setAttr(el, k, v);
}

/** Replaces the text of an element (or text node) when it differs, reusing its text node. */
export function setText(node: Node, text: string): void {
  if (node.textContent === text) return;
  const only = node.firstChild;
  if (only instanceof Text && only === node.lastChild) only.data = text;
  else node.textContent = text;
}

export function setHidden(el: HTMLElement | SVGElement, hidden: boolean): void {
  if (el instanceof HTMLElement) {
    if (el.hidden !== hidden) el.hidden = hidden;
  } else {
    setAttr(el, 'display', hidden ? 'none' : null);
  }
}

/** A width in percent, through the CSSOM (the CSP forbids inline style attributes). */
export function setWidthPct(el: HTMLElement, pct: number): void {
  const v = `${pct}%`;
  if (el.style.width !== v) el.style.width = v;
}

/** An HTML element with attributes and children. */
export function h<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  attrs?: Attrs | null,
  ...children: Child[]
): HTMLElementTagNameMap[K] {
  const el = document.createElement(tag);
  if (attrs) setAttrs(el, attrs);
  append(el, children);
  return el;
}

/** An SVG element with attributes and children. */
export function s<K extends keyof SVGElementTagNameMap>(
  tag: K,
  attrs?: Attrs | null,
  ...children: Child[]
): SVGElementTagNameMap[K] {
  const el = document.createElementNS(SVG_NS, tag);
  if (attrs) setAttrs(el, attrs);
  append(el, children);
  return el;
}

/** The element with this id, checked to be of the expected class. */
export function byId<T extends Element>(id: string, type: abstract new (...args: never[]) => T, root: Document = document): T {
  const el = root.getElementById(id);
  if (!(el instanceof type)) throw new Error(`#${id} is missing or is not a ${type.name}`);
  return el;
}

export interface KeyedOptions<T, E extends Element> {
  readonly key: (item: T, index: number) => string;
  readonly create: (item: T, key: string) => E;
  readonly update: (el: E, item: T, index: number) => void;
}

/**
 * Keeps the children of `parent` in step with a list: elements are matched by key, so an item
 * that stays keeps its element (and any running CSS animation); only new items are created,
 * only gone ones are removed, and only misplaced ones are moved. `parent` holds nothing else.
 */
export class KeyedList<T, E extends Element> {
  readonly parent: Element;
  readonly #opts: KeyedOptions<T, E>;
  #els = new Map<string, E>();

  constructor(parent: Element, opts: KeyedOptions<T, E>) {
    this.parent = parent;
    this.#opts = opts;
  }

  get size(): number {
    return this.#els.size;
  }

  get(key: string): E | undefined {
    return this.#els.get(key);
  }

  update(items: readonly T[]): void {
    const next = new Map<string, E>();
    const order: E[] = [];
    items.forEach((item, i) => {
      let key = this.#opts.key(item, i);
      // Equal keys would share an element; number the repeats instead.
      for (let n = 2; next.has(key); n++) key = `${this.#opts.key(item, i)}#${n}`;
      let el = this.#els.get(key);
      el ??= this.#opts.create(item, key);
      this.#opts.update(el, item, i);
      next.set(key, el);
      order.push(el);
    });
    for (const [key, el] of this.#els) if (!next.has(key)) el.remove();
    let cursor = this.parent.firstChild;
    for (const el of order) {
      if (el === cursor) cursor = cursor.nextSibling;
      else this.parent.insertBefore(el, cursor);
    }
    this.#els = next;
  }
}
