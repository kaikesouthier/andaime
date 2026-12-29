// The Settings page.

/** One check of the merge gate, as `[[project.checks]]`. */
export interface GateCheck {
  readonly name: string;
  readonly command: string;
  readonly timeout_secs: number;
}

export interface RunView {
  readonly project: string;
  readonly goal: string;
  /** `null`: none. */
  readonly done_test: string | null;
  readonly checks: readonly GateCheck[];
}

/** One paid provider's day (`Spend` in the controller). */
export interface BudgetDay {
  readonly provider: string;
  /** "YYYY-MM-DD", UTC. */
  readonly day: string;
  /** Spent today. */
  readonly dollars: number;
  readonly target: number;
  readonly cap: number;
  /** The account balance at the last check, if the provider reports one. */
  readonly balance: number | null;
  readonly state: 'normal' | 'warn' | 'capped';
}

export type RoleName = 'overseer' | 'desk' | 'master' | 'watchdog' | 'worker';

export interface RoleModel {
  readonly provider: string;
  readonly model: string;
}

export interface RoleModels {
  readonly role: RoleName;
  /** `null`: not configured. */
  readonly main: RoleModel | null;
  readonly fallback: RoleModel | null;
  readonly rescue: RoleModel | null;
}

/** The `web_search` backends as Settings shows them: hosts and variable names, never keys. */
export interface SearchView {
  /** The host of the owner's service that is asked first; empty when there is none. */
  readonly first_host: string;
  /** The variable that holds its key, when one is named. */
  readonly first_api_key_env: string | null;
  /** Whether that variable is set. */
  readonly first_api_key_set: boolean;
  /** The SearXNG server or gateway's host; empty when none is configured. */
  readonly searxng_host: string;
  /** The variable that holds the gateway's API key, when one is named. */
  readonly searxng_api_key_env: string | null;
  /** Whether that variable is set. */
  readonly searxng_api_key_set: boolean;
  /** Whether the Brave Search API key is set. */
  readonly brave_configured: boolean;
}

/** An enrollment token as `GET /api/tokens` lists it (`TokenRow` in the store). */
export interface EnrollTokenRow {
  readonly id: string;
  readonly label: string;
  readonly created_at: number;
  readonly expires_at: number;
  readonly max_uses: number;
  readonly uses: number;
  readonly revoked: boolean;
}

/** `POST /api/tokens`. */
export interface NewEnrollToken {
  readonly label: string;
  readonly uses: number;
  readonly ttl_hours: number;
}

/** What `POST /api/tokens` answers: the token, shown once, and its row. */
export interface CreatedEnrollToken {
  readonly token: string;
  readonly row: EnrollTokenRow;
}

export interface WebProxyInfo {
  readonly configured: boolean;
  readonly host: string | null;
  readonly port: number | null;
  readonly env: string | null;
  readonly session_ttl_secs: number;
}

export interface SettingsPage {
  readonly run: RunView;
  /** Every `[budget.<provider>]`; empty when none is set. */
  readonly budget: readonly BudgetDay[];
  /** Always the four, in `RoleName`'s order. */
  readonly roles: readonly RoleModels[];
  readonly search: SearchView;
  /** The web tools' proxy, without credentials. */
  readonly web_proxy: WebProxyInfo;
  /** As `GET /api/tokens`: newest first, all of them. */
  readonly tokens: readonly EnrollTokenRow[];
}
