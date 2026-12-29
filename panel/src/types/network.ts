// The Network page.

// As the controller sends them (`GET /api/network`, `/api/improve`, `/api/settings`, the playbook
// texts, and the live `network`, `improve` and `settings` messages).

/** direct: any host, logged. allowlist: only its hosts. offline: loopback only. */
export type ProfileKind = 'direct' | 'allowlist' | 'offline';

export interface NetworkProfile {
  /** "builders-allowlist": a-z, 0-9 and "-", at most 32. */
  readonly name: string;
  readonly kind: ProfileKind;
  /** One line, or empty. */
  readonly description: string;
  /** Allowlist only, else empty: "registry.npmjs.org", "*.crates.io", "github.com:22". */
  readonly hosts: readonly string[];
  /** Ids of the clusters that use it. */
  readonly clusters: readonly string[];
  /** Agents of those clusters. */
  readonly agents: number;
  /** Requests refused in the last hour; `null` while profiles are not enforced. */
  readonly blocked_hour: number | null;
}

export interface NetworkCluster {
  /** "store" */
  readonly id: string;
  /** "Storefront" */
  readonly name: string;
  readonly agents: number;
  /** A profile's name. */
  readonly profile: string;
}

export interface BlockedRequest {
  /** Unique and stable. */
  readonly id: string;
  readonly at: number;
  /** "builder-17" */
  readonly agent: string;
  readonly profile: string;
  /** "api.stripe.com" */
  readonly host: string;
  readonly port: number;
}

export interface NetworkPage {
  /** Whether the egress proxy enforces the profiles: sandboxes are on. Otherwise they are only shown. */
  readonly enforced: boolean;
  /** Every profile, and every name a cluster uses. */
  readonly profiles: readonly NetworkProfile[];
  /** In andaime.toml's order. */
  readonly clusters: readonly NetworkCluster[];
  /** The last hour, newest first, at most 500. */
  readonly blocked: readonly BlockedRequest[];
  /** What no profile lets through: "private and LAN ranges", … */
  readonly always_blocked: readonly string[];
}
