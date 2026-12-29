//! The scripts that run in the page.

/// Installed before any page script runs. CDP-dispatched mouse events report `screenX` and
/// `screenY` as 0, because there is no real screen behind them; a page checking the pointer's
/// screen position (Cloudflare's check among them) sees that. The offset is fixed per call.
pub(super) const INIT_JS: &str = r#"(() => {
  const dx = 137, dy = 91;
  const cache = new WeakMap();
  const of = (e) => {
    let v = cache.get(e);
    if (!v) { v = { x: e.clientX + dx, y: e.clientY + dy }; cache.set(e, v); }
    return v;
  };
  for (const [prop, pick] of [["screenX", "x"], ["screenY", "y"]]) {
    const d = Object.getOwnPropertyDescriptor(MouseEvent.prototype, prop);
    if (!d || !d.get) continue;
    Object.defineProperty(MouseEvent.prototype, prop, {
      get: new Proxy(d.get, {
        apply(target, self) {
          const v = of(self)[pick];
          return typeof v === "number" ? v : Reflect.apply(target, self, []);
        },
      }),
      configurable: true,
      enumerable: d.enumerable,
    });
  }
})();"#;

/// Finds the element, keeps links from opening new windows, scrolls it into view and returns
/// its centre: `null` if nothing matches, `{hidden: true}` if it takes no room.
pub(super) const CLICK_JS: &str = r"(sel) => {
  const el = document.querySelector(sel);
  if (!el) return null;
  for (const t of document.querySelectorAll('a[target], form[target]')) t.removeAttribute('target');
  el.scrollIntoView({block: 'center', inline: 'center'});
  const r = el.getBoundingClientRect();
  if (r.width === 0 && r.height === 0) return {hidden: true};
  return {x: r.left + r.width / 2, y: r.top + r.height / 2};
}";

/// Focuses a text field: `ok`, `none` (no match), `login` (a credential field, a field named
/// like a user name / email / login / account, or a field of a form or root with a password) or
/// `other` (not a text field). It looks into shadow roots too.
pub(super) const FIELD_JS: &str = r"(sel) => {
  const find = (root, s) => {
    const hit = root.querySelector(s);
    if (hit) return hit;
    for (const el of root.querySelectorAll('*')) {
      if (el.shadowRoot) {
        const inner = find(el.shadowRoot, s);
        if (inner) return inner;
      }
    }
    return null;
  };
  const el = find(document, sel);
  if (!el) return 'none';
  const low = (v) => (v || '').toLowerCase().trim();
  const attr = (n) => low(el.getAttribute(n));
  const type = attr('type');
  const auto = attr('autocomplete');
  const credential = /(^|[^a-z0-9])(user(name)?|email|e-mail|login|account)([^a-z0-9]|$)/;
  if (type === 'password' || type === 'email' ||
      /(current-password|new-password|one-time-code|username|cc-)/.test(auto) ||
      credential.test(auto)) return 'login';
  // A plain input named or labelled like a login field is refused even without a password
  // field on the same form (two-step logins: the email/username step comes first).
  const meta = [attr('name'), attr('id'), attr('aria-label')].join(' ');
  if (credential.test(meta)) return 'login';
  let form = el.form || (el.closest ? el.closest('form') : null);
  if (!form) {
    const fid = el.getAttribute('form');
    const doc = el.ownerDocument || document;
    if (fid) form = doc.getElementById(fid);
  }
  if (form && form.querySelector('input[type=password]')) return 'login';
  const root = el.getRootNode ? el.getRootNode() : document;
  if (!form && root && root.querySelector && root.querySelector('input[type=password]')) return 'login';
  const field = el.isContentEditable || el.tagName === 'TEXTAREA' ||
    (el.tagName === 'INPUT' && ['', 'text', 'search', 'url', 'tel', 'number'].includes(type));
  if (!field) return 'other';
  el.scrollIntoView({block: 'center'});
  el.focus();
  return 'ok';
}";

/// Focuses a field reached by a snapshot ref (the node is `this`). Same credential refusal as
/// [`FIELD_JS`]: `ok`, `login` or `other`.
pub(super) const REF_FIELD_JS: &str = r"function() {
  const el = this;
  const low = (v) => (v || '').toLowerCase().trim();
  const attr = (n) => low(el.getAttribute(n));
  const type = attr('type');
  const auto = attr('autocomplete');
  const credential = /(^|[^a-z0-9])(user(name)?|email|e-mail|login|account)([^a-z0-9]|$)/;
  if (type === 'password' || type === 'email' ||
      /(current-password|new-password|one-time-code|username|cc-)/.test(auto) ||
      credential.test(auto)) return 'login';
  const meta = [attr('name'), attr('id'), attr('aria-label')].join(' ');
  if (credential.test(meta)) return 'login';
  let form = el.form || (el.closest ? el.closest('form') : null);
  if (!form) {
    const fid = el.getAttribute('form');
    const doc = el.ownerDocument || document;
    if (fid) form = doc.getElementById(fid);
  }
  if (form && form.querySelector('input[type=password]')) return 'login';
  const root = el.getRootNode ? el.getRootNode() : document;
  if (!form && root && root.querySelector && root.querySelector('input[type=password]')) return 'login';
  const field = el.isContentEditable || el.tagName === 'TEXTAREA' ||
    (el.tagName === 'INPUT' && ['', 'text', 'search', 'url', 'tel', 'number'].includes(type));
  if (!field) return 'other';
  el.scrollIntoView({block: 'center'});
  el.focus();
  return 'ok';
}";

/// Hover target: centre of the first element matching `sel`, or `{hidden: true}`.
pub(super) const HOVER_JS: &str = r"(sel) => {
  const el = document.querySelector(sel);
  if (!el) return null;
  el.scrollIntoView({block: 'center', inline: 'center'});
  const r = el.getBoundingClientRect();
  if (r.width === 0 && r.height === 0) return {hidden: true};
  return {x: r.left + r.width / 2, y: r.top + r.height / 2};
}";

/// Checkbox/switch state and centre for a CSS selector.
pub(super) const CHECK_JS: &str = r"(sel) => {
  const el = document.querySelector(sel);
  if (!el) return null;
  const tag = (el.tagName || '').toUpperCase();
  const type = (el.getAttribute('type') || '').toLowerCase();
  const role = (el.getAttribute('role') || '').toLowerCase();
  const checkable = (tag === 'INPUT' && (type === 'checkbox' || type === 'radio')) ||
    role === 'checkbox' || role === 'switch' || role === 'radio' || el.hasAttribute('aria-checked');
  if (!checkable) return {notcheckable: true};
  if (el.disabled || el.getAttribute('aria-disabled') === 'true') return {disabled: true};
  el.scrollIntoView({block: 'center', inline: 'center'});
  const r = el.getBoundingClientRect();
  if (r.width === 0 && r.height === 0) return {hidden: true};
  const checked = el.checked !== undefined ? !!el.checked : el.getAttribute('aria-checked') === 'true';
  return {x: r.left + r.width / 2, y: r.top + r.height / 2, checked};
}";

/// Checkbox/switch state and centre for a snapshot ref (the node is `this`).
pub(super) const CHECK_REF_JS: &str = r"function() {
  const el = this;
  const tag = (el.tagName || '').toUpperCase();
  const type = (el.getAttribute('type') || '').toLowerCase();
  const role = (el.getAttribute('role') || '').toLowerCase();
  const checkable = (tag === 'INPUT' && (type === 'checkbox' || type === 'radio')) ||
    role === 'checkbox' || role === 'switch' || role === 'radio' || el.hasAttribute('aria-checked');
  if (!checkable) return {notcheckable: true};
  if (el.disabled || el.getAttribute('aria-disabled') === 'true') return {disabled: true};
  el.scrollIntoView({block: 'center', inline: 'center'});
  const r = el.getBoundingClientRect();
  if (r.width === 0 && r.height === 0) return {hidden: true};
  const checked = el.checked !== undefined ? !!el.checked : el.getAttribute('aria-checked') === 'true';
  return {x: r.left + r.width / 2, y: r.top + r.height / 2, checked};
}";

/// Selects an option by value or label for a CSS selector.
pub(super) const SELECT_JS: &str = r"(sel, value, label) => {
  const el = document.querySelector(sel);
  if (!el) return {status: 'none'};
  if (el.tagName !== 'SELECT') return {status: 'notselect'};
  if (el.disabled) return {status: 'disabled'};
  const opts = Array.from(el.options || []);
  let hit = null;
  if (value) hit = opts.find((o) => o.value === value);
  if (!hit && label) hit = opts.find((o) => (o.text || '').trim() === label.trim());
  if (!hit && value) hit = opts.find((o) => (o.text || '').trim() === value.trim());
  if (!hit) return {status: 'nomatch', options: opts.slice(0, 8).map((o) => o.value + '=' + (o.text || '').trim())};
  el.value = hit.value;
  el.dispatchEvent(new Event('input', {bubbles: true}));
  el.dispatchEvent(new Event('change', {bubbles: true}));
  return {status: 'ok', value: hit.value, text: (hit.text || '').trim()};
}";

/// Selects an option by value or label for a snapshot ref (the node is `this`).
pub(super) const SELECT_REF_JS: &str = r"function(value, label) {
  const el = this;
  if (el.tagName !== 'SELECT') return {status: 'notselect'};
  if (el.disabled) return {status: 'disabled'};
  const opts = Array.from(el.options || []);
  let hit = null;
  if (value) hit = opts.find((o) => o.value === value);
  if (!hit && label) hit = opts.find((o) => (o.text || '').trim() === label.trim());
  if (!hit && value) hit = opts.find((o) => (o.text || '').trim() === value.trim());
  if (!hit) return {status: 'nomatch', options: opts.slice(0, 8).map((o) => o.value + '=' + (o.text || '').trim())};
  el.value = hit.value;
  el.dispatchEvent(new Event('input', {bubbles: true}));
  el.dispatchEvent(new Event('change', {bubbles: true}));
  return {status: 'ok', value: hit.value, text: (hit.text || '').trim()};
}";

/// Marks what the reader does not see (computed `display: none`, `visibility: hidden`) and
/// returns the final URL, the title and the document's HTML, cut at `max` characters.
pub(super) const EXTRACT_JS: &str = r"(max) => {
  const root = document.body || document.documentElement;
  let seen = 0;
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT, {
    acceptNode(el) {
      if (++seen > 200000) return NodeFilter.FILTER_REJECT;
      const s = getComputedStyle(el);
      if (s.display === 'none' || s.visibility === 'hidden' || s.visibility === 'collapse') {
        el.setAttribute('data-andaime-hidden', '');
        return NodeFilter.FILTER_REJECT;
      }
      return NodeFilter.FILTER_ACCEPT;
    }
  });
  while (walker.nextNode()) {}
  let html = document.documentElement ? document.documentElement.outerHTML : '';
  const cut = html.length > max;
  if (cut) html = html.slice(0, max);
  return {url: location.href, title: document.title, html, cut};
}";
