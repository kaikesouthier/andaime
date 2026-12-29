// The Fleet page: the workers, their tokens and their updates.

// As the controller sends them: `GET /api/workers`, `GET /api/tokens`, `GET /api/providers`, and the
// live `fleet` and `providers` messages.

export type WorkerState = 'online' | 'offline' | 'draining' | 'drained';
/** How a worker is separated from the machine it runs on: a host, a virtual machine, a container. */
export type Isolation = 'host' | 'vm' | 'container';

export interface SandboxCaps {
  /** Docker answers and the sandbox image is present. */
  readonly ready: boolean;
  readonly image: string;
  /** Docker's version; empty when Docker did not answer. */
  readonly docker: string;
  /** Why sandboxes do not work; absent when they do. */
  readonly problem?: string;
}

/** What a worker reported about itself when it connected. */
export interface Capabilities {
  /** "linux" */
  readonly os: string;
  /** "x86_64" */
  readonly arch: string;
  readonly hostname: string;
  readonly cpus: number;
  readonly memory_mb: number;
  /** Free space where the worker keeps its workspace. */
  readonly disk_free_mb: number;
  readonly isolation: Isolation;
  readonly tools: readonly string[];
  /** Owner-given labels, such as "gpu". */
  readonly labels: readonly string[];
  /** Tool calls it runs at once. */
  readonly slots: number;
  /** Absent in the rows of workers older than sandboxes. */
  readonly sandbox?: SandboxCaps;
  /** Absent from workers older than updates over their connection. */
  readonly build?: BuildInfo;
}

/** Which build a worker runs. */
export interface BuildInfo {
  /** "0.1.0" */
  readonly version: string;
  readonly commit: string;
  /** Unix seconds of the build; 0 when it was built without a number. */
  readonly build: number;
  /** "x86_64-unknown-linux-gnu" */
  readonly target: string;
  /** Its machine can install a signed release the controller sends. */
  readonly updates: boolean;
}

/** A worker's last heartbeat; empty until its first one. */
export interface Load {
  /** Tool calls running now. */
  readonly running?: number;
  readonly load_avg_1m?: number;
  readonly memory_used_mb?: number;
}

export interface WorkerRow {
  /** "w-02" */
  readonly id: string;
  /** The name it enrolled with. */
  readonly name: string;
  readonly cert_fingerprint: string;
  readonly token_id: string;
  readonly enrolled_at: number;
  readonly last_seen_at: number | null;
  /** As the controller last saw it. */
  readonly state: WorkerState;
  /** Where it last connected from. */
  readonly address: string | null;
  readonly capabilities: Capabilities;
  readonly load: Load;
  readonly revoked: boolean;
  /** The owner's drain, kept across reconnects. */
  readonly draining: boolean;
}

/** A connected worker: its capabilities and load are the freshest. */
export interface LiveWorker {
  readonly id: string;
  readonly name: string;
  readonly address: string;
  readonly connected_secs: number;
  readonly last_heartbeat_secs: number;
  readonly draining: boolean;
  readonly capabilities: Capabilities;
  readonly load: Load;
}

export interface WorkersResponse {
  /** In enrollment order, revoked ones included. */
  readonly enrolled: readonly WorkerRow[];
  /** Sorted by id. */
  readonly live: readonly LiveWorker[];
}

export interface TokenRow {
  readonly id: string;
  /** Empty when none was given. */
  readonly label: string;
  readonly created_at: number;
  readonly expires_at: number;
  readonly max_uses: number;
  readonly uses: number;
  readonly revoked: boolean;
}

/** A signed release the controller holds for its workers. */
export interface ReleaseRow {
  readonly version: string;
  readonly commit: string;
  /** Unix seconds of the build. */
  readonly build: number;
  readonly target: string;
  readonly sha256: string;
  readonly size: number;
}

export type RolloutState = 'running' | 'stopping' | 'done' | 'stopped' | 'failed';
export type WorkerUpdateState = 'waiting' | 'updating' | 'done' | 'failed' | 'skipped';

/** One release on its way to some workers: to one first, then to several at a time. */
export interface Rollout {
  readonly id: string;
  readonly state: RolloutState;
  readonly version: string;
  readonly commit: string;
  readonly build: number;
  readonly sha256: string;
  readonly started_at: number;
  readonly ended_at: number | null;
  /** In the order of their ids; `text` says what happens now or how it ended. */
  readonly workers: readonly { readonly id: string; readonly state: WorkerUpdateState; readonly text: string }[];
}

/** `GET /api/updates`. */
export interface UpdatesResponse {
  /** The controller has the owner's public key; without it it stores no release. */
  readonly key: boolean;
  /** Newest first. */
  readonly releases: readonly ReleaseRow[];
  /** The latest one, under way or ended. */
  readonly rollout: Rollout | null;
}

/** What the Fleet page shows: the `fleet` live message, and `panel/demo/fleet.json`. */
export interface FleetData {
  readonly workers: WorkersResponse;
  readonly tokens: readonly TokenRow[];
  readonly updates: UpdatesResponse;
}
