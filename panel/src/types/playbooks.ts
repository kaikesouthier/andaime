// The Playbooks page, and the text of one version.

export interface PlaybookVersion {
  /** "3f2a9c1e": the first 8 hex digits of the text's FNV-1a hash. */
  readonly hash: string;
  /** When the controller first saw it. */
  readonly at: number;
  /** Its size, as the context bars count tokens. */
  readonly tokens: number;
  /** Where it came from: "from andaime.toml", "built in". */
  readonly note: string;
}

export interface PlaybookInfo {
  /** The file's stem, "build-web"; "default" for the built-in one. */
  readonly name: string;
  /** The hash agents get now. */
  readonly live: string;
  /** Names of the clusters that use it. */
  readonly clusters: readonly string[];
  /** Newest first, the live one among them, at most 50. */
  readonly versions: readonly PlaybookVersion[];
}

export interface ImprovePage {
  readonly playbooks: readonly PlaybookInfo[];
}

/** `GET /api/playbooks/{name}/{hash}`: never changes. */
export interface PlaybookText {
  readonly name: string;
  readonly hash: string;
  readonly text: string;
}
