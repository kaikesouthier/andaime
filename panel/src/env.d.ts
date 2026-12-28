// Tests import the HTML pages as text (Vite's `?raw`), to check the real markup.
declare module '*.html?raw' {
  const html: string;
  export default html;
}

// Tests read the demo's JSON as text, to check it against the schema as the panel would.
declare module '*.json?raw' {
  const json: string;
  export default json;
}

declare module '*.jsonl?raw' {
  const text: string;
  export default text;
}
