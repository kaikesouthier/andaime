// What the scripts of `look` share. They run in a world of their own in the page: the same
// document, but none of the page's own changes to JavaScript's built-ins.
() => {
  const doc = document;
  const root = doc.documentElement;

  /** Every element, those of open shadow trees included, up to a bound. */
  const everything = () => {
    const found = [];
    const walk = (tree) => {
      for (const el of tree.querySelectorAll("*")) {
        if (found.length >= 30000) return;
        found.push(el);
        if (el.shadowRoot) walk(el.shadowRoot);
      }
    };
    walk(doc);
    return found;
  };

  /** The element around `el`, out of shadow trees too. */
  const up = (el) => {
    if (el.assignedSlot) return el.assignedSlot;
    if (el.parentElement) return el.parentElement;
    const tree = el.getRootNode();
    return tree instanceof ShadowRoot ? tree.host : null;
  };

  /** `el` and what is around it, nearest first. */
  function* chain(el) {
    for (let at = el; at; at = up(at)) yield at;
  }

  const styles = new WeakMap();
  const style = (el) => {
    let s = styles.get(el);
    if (!s) styles.set(el, (s = getComputedStyle(el)));
    return s;
  };

  const short = (text, max = 40) => {
    const t = (text || "").replace(/\s+/g, " ").trim();
    return t.length > max ? t.slice(0, max - 1).trimEnd() + "…" : t;
  };

  /** The box of `el` on the page, whatever is scrolled now. */
  const box = (el) => {
    const r = el.getBoundingClientRect();
    return new DOMRect(r.left + scrollX, r.top + scrollY, r.width, r.height);
  };

  // Hidden by itself: the usual ways to hide text from sight but not from screen readers, a box
  // that clips everything, or a place off the page.
  const hiddenAlone = (el) => {
    const s = style(el);
    if (s.clip !== "auto" && s.position === "absolute") return true;
    if (/^inset\((50|100)%/.test(s.clipPath)) return true;
    const r = box(el);
    const clips = s.overflowX !== "visible" || s.overflowY !== "visible";
    if (clips && (r.width <= 1 || r.height <= 1)) return true;
    if (s.position === "static") return false;
    // What is fixed outside the window (a closed drawer) cannot be scrolled to.
    const v = el.getBoundingClientRect();
    if (s.position === "fixed" && (v.left >= root.clientWidth || v.top >= innerHeight)) return true;
    return r.right <= 0 || r.bottom <= 0;
  };
  const hiddenBy = new WeakMap();
  const hidden = (el) => {
    let h = hiddenBy.get(el);
    if (h === undefined) {
      const around = up(el);
      h = hiddenAlone(el) || (around ? hidden(around) : false);
      hiddenBy.set(el, h);
    }
    return h;
  };

  /** Whether an ancestor that clips shows nothing of `r`, a box of `el` on the page. */
  const clipped = (el, r) => {
    for (const at of chain(up(el))) {
      if (at === doc.body || at === root) return false;
      const s = style(at);
      const b = box(at);
      if (/hidden|clip/.test(s.overflowX) && (r.right <= b.left || r.left >= b.right)) return true;
      if (/hidden|clip/.test(s.overflowY) && (r.bottom <= b.top || r.top >= b.bottom)) return true;
      if (s.position === "fixed") return false;
    }
    return false;
  };

  /** Whether a person can see `el`, perhaps after scrolling. */
  const seen = (el) => {
    if (!el.checkVisibility({ opacityProperty: true, visibilityProperty: true, contentVisibilityAuto: true })) {
      return false;
    }
    const r = box(el);
    return r.width > 0 && r.height > 0 && !hidden(el) && !clipped(el, r);
  };

  /** What holds `el` in place while the page scrolls, such as a bar at the top, or `null`. */
  const pin = (el) => {
    for (const at of chain(el)) if (/fixed|sticky/.test(style(at).position)) return at;
    return null;
  };
  const pinned = (el) => pin(el) !== null;

  const UNREAD = new Set(["SCRIPT", "STYLE", "NOSCRIPT", "TEMPLATE", "TITLE", "OPTION", "TEXTAREA", "IFRAME"]);
  /** The page's visible pieces of text: the text node, its element, its words and its boxes. */
  const texts = () => {
    const found = [];
    const range = doc.createRange();
    for (const el of everything()) {
      if (UNREAD.has(el.tagName) || el.ownerSVGElement || el.tagName === "svg") continue;
      let looked;
      for (const node of el.childNodes) {
        if (node.nodeType !== Node.TEXT_NODE || !node.data.trim()) continue;
        looked ??= seen(el);
        if (!looked || found.length >= 5000) break;
        range.selectNodeContents(node);
        const boxes = [...range.getClientRects()]
          .filter((r) => r.width > 0.5 && r.height > 0.5)
          .map((r) => new DOMRect(r.left + scrollX, r.top + scrollY, r.width, r.height))
          .filter((r) => !clipped(el, r));
        if (boxes.length) found.push({ node, el, words: node.data.replace(/\s+/g, " ").trim(), boxes });
      }
    }
    return found;
  };

  const part = (el) => {
    const tag = el.tagName.toLowerCase();
    if (el.id && !/\d{3,}|[:.]/.test(el.id)) return `${tag}#${CSS.escape(el.id)}`;
    const classes = [...el.classList].filter((c) => c.length <= 30).slice(0, 2);
    return tag + classes.map((c) => `.${CSS.escape(c)}`).join("");
  };
  /** A short CSS path that finds `el`, or comes as near as a few steps can. */
  const path = (el) => {
    const tree = el.getRootNode();
    const only = (s) => {
      try {
        return tree.querySelectorAll(s).length === 1;
      } catch {
        return false;
      }
    };
    let steps = "";
    let at = el;
    for (let depth = 0; at && depth < 4; depth++, at = at.parentElement) {
      let step = part(at);
      const join = (s) => (steps ? `${s} > ${steps}` : s);
      if (only(join(step))) return join(step);
      const same = at.parentElement ? [...at.parentElement.children].filter((c) => c.tagName === at.tagName) : [];
      if (same.length > 1) step = `${at.tagName.toLowerCase()}:nth-of-type(${same.indexOf(at) + 1})`;
      steps = join(step);
      if (only(steps)) return steps;
    }
    return steps;
  };
  /** How a finding names `el`: its path, and the words a person sees on it. */
  const name = (el) => {
    const drawn = el.ownerSVGElement ? el.textContent : "";
    const words = short(el.innerText || drawn || el.value || el.getAttribute("aria-label") || el.alt || el.placeholder);
    return words ? `\`${path(el)}\` "${words}"` : `\`${path(el)}\``;
  };

  const sleep = (ms) => new Promise((done) => setTimeout(done, ms));
  /** Two frames later, or soon after when the page draws none. */
  const drawn = () => Promise.race([new Promise((d) => requestAnimationFrame(() => requestAnimationFrame(d))), sleep(250)]);
  /** When every animation that ends has ended, or after `max` milliseconds. */
  const still = (max) => {
    const ending = doc.getAnimations().filter((a) => {
      const t = a.effect?.getComputedTiming();
      return a.playState === "running" && t && Number.isFinite(t.endTime);
    });
    return Promise.race([Promise.allSettled(ending.map((a) => a.finished)), sleep(max)]);
  };
  const LOADING = '[aria-busy="true"], [role="progressbar"]:not([aria-valuenow]), progress:not([value]), ' +
    '[class*="skeleton" i], [class*="shimmer" i], [class*="spinner" i], .loading, .is-loading, .loader, .animate-spin';
  /**
   * What tells a visitor that the page is not ready, down to `bottom` px of the window, if anything does.
   * A button that is at work says so of itself, not of the page.
   */
  const loading = (bottom = Infinity) => [...doc.querySelectorAll(LOADING)].find((el) => {
    if (el.closest('button, a, [role="button"], [role="link"]')) return false;
    const r = el.getBoundingClientRect();
    return r.width > 4 && r.height > 4 && r.top < bottom && r.bottom > 0 &&
      el.checkVisibility({ opacityProperty: true, visibilityProperty: true });
  });
  const scrollTo = (top) => (doc.scrollingElement || root).scrollTo({ top, left: 0, behavior: "instant" });

  return {
    doc, root, everything, up, chain, style, short, box, seen, pin, pinned, texts, path, name,
    sleep, drawn, still, loading, scrollTo,
  };
}
