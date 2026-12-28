//! The schema and its migrations.

use crate::{Sql, StoreError};
use rusqlite::{Connection, TransactionBehavior};

/// The schema version this build writes: `PRAGMA user_version` after migrating.
pub const SCHEMA_VERSION: u32 = 24;

/// Entry `i` migrates from version `i` to `i + 1`. Never edit a shipped entry; append one.
const MIGRATIONS: [&str; SCHEMA_VERSION as usize] =
    [V1, V2, V3, V4, V5, V6, V7, V8, V9, V10, V11, V12, V13, V14, V15, V16, V17, V18, V19, V20, V21, V22, V23, V24];

const V1: &str = r"
CREATE TABLE meta (
    key   TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
) WITHOUT ROWID;

-- Enrollment tokens, usable up to max_uses times. Only a hash of the secret is kept.
CREATE TABLE enroll_tokens (
    id          TEXT PRIMARY KEY NOT NULL,
    secret_hash TEXT NOT NULL,
    label       TEXT NOT NULL DEFAULT '',
    created_at  INTEGER NOT NULL,
    expires_at  INTEGER NOT NULL,
    max_uses    INTEGER NOT NULL,
    uses        INTEGER NOT NULL DEFAULT 0,
    revoked     INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE workers (
    id               TEXT PRIMARY KEY NOT NULL,
    seq              INTEGER NOT NULL UNIQUE,
    name             TEXT NOT NULL,
    cert_fingerprint TEXT NOT NULL UNIQUE,
    token_id         TEXT NOT NULL,
    enrolled_at      INTEGER NOT NULL,
    last_seen_at     INTEGER,
    state            TEXT NOT NULL DEFAULT 'offline',
    address          TEXT,
    capabilities     TEXT NOT NULL DEFAULT '{}',
    load             TEXT NOT NULL DEFAULT '{}',
    -- A revoked worker's certificate is refused from then on.
    revoked          INTEGER NOT NULL DEFAULT 0
);

-- Tool calls sent to workers. The id is chosen here and is the idempotency key on the worker.
CREATE TABLE execs (
    id           TEXT PRIMARY KEY NOT NULL,
    worker_id    TEXT NOT NULL REFERENCES workers (id),
    tool         TEXT NOT NULL,
    input        TEXT NOT NULL,
    cwd          TEXT,
    timeout_secs INTEGER NOT NULL,
    state        TEXT NOT NULL,
    requested_by TEXT NOT NULL DEFAULT '',
    created_at   INTEGER NOT NULL,
    sent_at      INTEGER,
    done_at      INTEGER,
    duration_ms  INTEGER,
    output       TEXT
);
CREATE INDEX execs_open_by_worker ON execs (worker_id, created_at) WHERE state IN ('queued', 'sent');
CREATE INDEX execs_by_created ON execs (created_at);

-- What happened, for the panel's attention list and activity feeds.
CREATE TABLE events (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    at      INTEGER NOT NULL,
    level   TEXT NOT NULL,
    kind    TEXT NOT NULL,
    subject TEXT NOT NULL DEFAULT '',
    title   TEXT NOT NULL,
    detail  TEXT NOT NULL DEFAULT '',
    link    TEXT NOT NULL DEFAULT ''
);
CREATE INDEX events_by_at ON events (at);

-- A run: one stretch of work on a project, through its phases.
CREATE TABLE runs (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    project    TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    ended_at   INTEGER,
    phase      TEXT NOT NULL DEFAULT 'discover',
    paused     INTEGER NOT NULL DEFAULT 0
);

-- Logical agents, many more than API slots. The scheduler fills it.
CREATE TABLE agents (
    id         TEXT PRIMARY KEY NOT NULL,
    run_id     INTEGER NOT NULL REFERENCES runs (id),
    cluster    TEXT NOT NULL,
    role       TEXT NOT NULL,
    state      TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    data       TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX agents_by_run ON agents (run_id, cluster, state);

-- The task graph. The plan master fills it.
CREATE TABLE tasks (
    id         TEXT PRIMARY KEY NOT NULL,
    run_id     INTEGER NOT NULL REFERENCES runs (id),
    cluster    TEXT NOT NULL,
    title      TEXT NOT NULL,
    state      TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    data       TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX tasks_by_run ON tasks (run_id, state);

-- The project's done-test results over a run (the panel's tests-passing chart).
CREATE TABLE test_samples (
    run_id  INTEGER NOT NULL REFERENCES runs (id),
    at      INTEGER NOT NULL,
    passing INTEGER NOT NULL,
    defined INTEGER NOT NULL
);
CREATE INDEX test_samples_by_run ON test_samples (run_id, at);

-- Overseer reviews.
CREATE TABLE reviews (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id  INTEGER NOT NULL REFERENCES runs (id),
    at      INTEGER NOT NULL,
    summary TEXT NOT NULL
);
CREATE INDEX reviews_by_run ON reviews (run_id, at);

-- Panel sign-ins. Only a hash of the session cookie is kept.
CREATE TABLE panel_sessions (
    id_hash    TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    method     TEXT NOT NULL
) WITHOUT ROWID;
";

/// Agents' sessions and messages, bad turns, the task graph, the merge gate,
/// shared notes and provider usage.
const V2: &str = r"
-- An agent belongs to the run that last took it; its session counter never goes back, so
-- exec ids (agent.session.seq.n) are never reused.
ALTER TABLE agents ADD COLUMN worker_id TEXT;
ALTER TABLE agents ADD COLUMN task_id TEXT;
ALTER TABLE agents ADD COLUMN doing TEXT NOT NULL DEFAULT '';
ALTER TABLE agents ADD COLUMN turns INTEGER NOT NULL DEFAULT 0;
ALTER TABLE agents ADD COLUMN session INTEGER NOT NULL DEFAULT 0;
ALTER TABLE agents ADD COLUMN paused_reason TEXT NOT NULL DEFAULT '';

-- One stretch of an agent's work: a task, a plan, a review. Its messages follow.
CREATE TABLE agent_sessions (
    agent_id       TEXT NOT NULL,
    session        INTEGER NOT NULL,
    kind           TEXT NOT NULL,
    task_id        TEXT,
    started_at     INTEGER NOT NULL,
    ended_at       INTEGER,
    ended          TEXT NOT NULL DEFAULT '',
    checkpoint_seq INTEGER NOT NULL DEFAULT 0,
    checkpoint     TEXT,
    compactions    INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (agent_id, session)
) WITHOUT ROWID;

-- Every message of a session, stored before the agent goes on. Seq 0 is the task packet.
CREATE TABLE agent_messages (
    agent_id TEXT NOT NULL,
    session  INTEGER NOT NULL,
    seq      INTEGER NOT NULL,
    at       INTEGER NOT NULL,
    message  TEXT NOT NULL,
    model    TEXT,
    PRIMARY KEY (agent_id, session, seq)
) WITHOUT ROWID;

-- Answers thrown away and redone, and how each run of them ended.
CREATE TABLE bad_turns (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    at         INTEGER NOT NULL,
    agent_id   TEXT NOT NULL,
    kind       TEXT NOT NULL,
    detail     TEXT NOT NULL DEFAULT '',
    resolution TEXT NOT NULL
);
CREATE INDEX bad_turns_by_agent ON bad_turns (agent_id, at);
CREATE INDEX bad_turns_by_at ON bad_turns (at);

ALTER TABLE tasks ADD COLUMN seq INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tasks ADD COLUMN kind TEXT NOT NULL DEFAULT 'build';
ALTER TABLE tasks ADD COLUMN priority TEXT NOT NULL DEFAULT 'normal';
ALTER TABLE tasks ADD COLUMN owner TEXT;
CREATE INDEX tasks_by_owner ON tasks (owner);

CREATE TABLE task_deps (
    task_id    TEXT NOT NULL,
    depends_on TEXT NOT NULL,
    PRIMARY KEY (task_id, depends_on)
) WITHOUT ROWID;
CREATE INDEX task_deps_reverse ON task_deps (depends_on);

-- The merge gate: one row per attempt to merge a task.
CREATE TABLE gate (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id     INTEGER NOT NULL REFERENCES runs (id),
    task_id    TEXT NOT NULL,
    entered_at INTEGER NOT NULL,
    started_at INTEGER,
    done_at    INTEGER,
    state      TEXT NOT NULL,
    checks     TEXT NOT NULL DEFAULT '[]',
    reason     TEXT NOT NULL DEFAULT '',
    commit_sha TEXT
);
CREATE INDEX gate_by_run ON gate (run_id, state, id);

-- Shared memory: short notes agents leave for each other, searched for task packets.
CREATE TABLE notes (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id   INTEGER NOT NULL REFERENCES runs (id),
    at       INTEGER NOT NULL,
    agent_id TEXT NOT NULL,
    task_id  TEXT,
    title    TEXT NOT NULL,
    body     TEXT NOT NULL
);
CREATE VIRTUAL TABLE notes_fts USING fts5 (title, body, content = 'notes', content_rowid = 'id');
CREATE TRIGGER notes_ai AFTER INSERT ON notes BEGIN
    INSERT INTO notes_fts (rowid, title, body) VALUES (new.id, new.title, new.body);
END;
CREATE TRIGGER notes_ad AFTER DELETE ON notes BEGIN
    INSERT INTO notes_fts (notes_fts, rowid, title, body) VALUES ('delete', old.id, old.title, old.body);
END;

-- Tokens per provider, model and UTC day: for budgets and the Providers page.
CREATE TABLE usage_daily (
    day      TEXT NOT NULL,
    provider TEXT NOT NULL,
    model    TEXT NOT NULL,
    requests INTEGER NOT NULL DEFAULT 0,
    input    INTEGER NOT NULL DEFAULT 0,
    output   INTEGER NOT NULL DEFAULT 0,
    cached   INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day, provider, model)
) WITHOUT ROWID;
";

/// The owner's drain, kept apart from the connection state so a reconnect does not lose it.
const V3: &str = r"
ALTER TABLE workers ADD COLUMN draining INTEGER NOT NULL DEFAULT 0;
UPDATE workers SET draining = 1 WHERE state IN ('draining', 'drained');
";

/// Agent sandboxes: the sandbox each exec runs in, and the requests agents' network profiles
/// refused.
const V4: &str = r"
-- The agent's sandbox (JSON), sent with the exec every time it goes out; NULL: as the worker.
ALTER TABLE execs ADD COLUMN sandbox TEXT;

-- One row per sandboxed call whose requests the agent's network profile refused.
CREATE TABLE egress_blocks (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id   INTEGER NOT NULL REFERENCES runs (id),
    at       INTEGER NOT NULL,
    agent_id TEXT NOT NULL,
    exec_id  TEXT NOT NULL UNIQUE,
    profile  TEXT NOT NULL,
    allowed  INTEGER NOT NULL,
    blocked  INTEGER NOT NULL,
    hosts    TEXT NOT NULL DEFAULT '[]'
);
CREATE INDEX egress_blocks_by_run ON egress_blocks (run_id, at);
";

/// Usage per role: who spent the tokens `usage_daily` counts. Each request is added to both, so
/// a day's rows here add up to its rows there. What was counted before this version is moved
/// over as `unattributed`, so that holds for the days before too.
const V5: &str = r"
CREATE TABLE usage_by_role (
    day      TEXT NOT NULL,
    provider TEXT NOT NULL,
    model    TEXT NOT NULL,
    role     TEXT NOT NULL,
    requests INTEGER NOT NULL DEFAULT 0,
    input    INTEGER NOT NULL DEFAULT 0,
    output   INTEGER NOT NULL DEFAULT 0,
    cached   INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day, provider, model, role)
) WITHOUT ROWID;
INSERT INTO usage_by_role (day, provider, model, role, requests, input, output, cached)
    SELECT day, provider, model, 'unattributed', requests, input, output, cached FROM usage_daily;
";

/// Certificate renewal: a renewed certificate is accepted beside the current one until the
/// worker connects with it, which makes it the current one and refuses the old.
const V6: &str = r"
ALTER TABLE workers ADD COLUMN next_fingerprint TEXT;
ALTER TABLE workers ADD COLUMN renewed_at INTEGER;
CREATE UNIQUE INDEX workers_by_next_fingerprint ON workers (next_fingerprint) WHERE next_fingerprint IS NOT NULL;
";

/// A run's end. It touches only `runs`, so it does not depend on any step after V4.
const V7: &str = r"
-- Set once, when the run is done: its done-test passed on main with no task open, or the
-- overseer finished a run that has no done-test. A done run stays its project's current run.
ALTER TABLE runs ADD COLUMN done_at INTEGER;
ALTER TABLE runs ADD COLUMN done_commit TEXT;
ALTER TABLE runs ADD COLUMN done_summary TEXT;
";

/// The owner's desk: cards that put what needs the owner in a few words, and the questions the
/// overseer asks the owner. A new table, so it depends on no step after V2.
const V8: &str = r"
CREATE TABLE desk_cards (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id      INTEGER NOT NULL REFERENCES runs (id),
    -- 'decision' or 'status'
    kind        TEXT NOT NULL,
    -- One of the owner's matters: spend, scope, approval, security, infrastructure.
    matter      TEXT NOT NULL,
    -- 'overseer' (its ask_owner) or 'desk'
    source      TEXT NOT NULL,
    -- The question, or the status headline.
    title       TEXT NOT NULL,
    line        TEXT NOT NULL DEFAULT '',
    -- JSON array: the options and what each does.
    options     TEXT NOT NULL DEFAULT '[]',
    details     TEXT NOT NULL DEFAULT '',
    waiting     TEXT NOT NULL DEFAULT '',
    -- JSON arrays: the event ids folded under it, the questions (card ids) merged into it.
    covers      TEXT NOT NULL DEFAULT '[]',
    asks        TEXT NOT NULL DEFAULT '[]',
    -- 'open', 'answered', 'closed' or 'merged'
    state       TEXT NOT NULL DEFAULT 'open',
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    answer      TEXT,
    answered_at INTEGER,
    closed_why  TEXT NOT NULL DEFAULT ''
);
CREATE INDEX desk_cards_by_state ON desk_cards (run_id, state);
-- The desk's rules read the owner's kinds of notable events apart from the rest.
CREATE INDEX events_notable_by_kind ON events (kind, id) WHERE level <> 'info';
";

/// Indices for the panel's hot reads and the controller's periodic sweeps. Each one serves a
/// query in `andaime-store`; `IF NOT EXISTS` keeps applying the step harmless on a store that
/// already has one.
const V9: &str = r"
-- The task graph's queries: its order, its number, and a task's dependencies.
CREATE INDEX IF NOT EXISTS tasks_by_run_seq ON tasks (run_id, seq);
CREATE INDEX IF NOT EXISTS tasks_by_seq ON tasks (seq);

-- Agents listed for a run, placed on a worker, and their sessions' lookups.
CREATE INDEX IF NOT EXISTS agents_by_run_id ON agents (run_id, id);
CREATE INDEX IF NOT EXISTS agents_by_worker ON agents (run_id, worker_id, id);
CREATE INDEX IF NOT EXISTS agent_sessions_by_started ON agent_sessions (agent_id, started_at);

-- Events: counts of one kind over time, one subject's history, and the notable feed in id order.
CREATE INDEX IF NOT EXISTS events_by_kind_at ON events (kind, at, level);
CREATE INDEX IF NOT EXISTS events_by_subject ON events (subject, id);
CREATE INDEX IF NOT EXISTS events_notable_by_id ON events (id) WHERE level <> 'info';

-- Execs: the day's done calls per caller, and finished rows the pruner can drop.
CREATE INDEX IF NOT EXISTS execs_by_state_created ON execs (state, created_at, requested_by, done_at);
CREATE INDEX IF NOT EXISTS execs_finished_by_done ON execs (done_at) WHERE done_at IS NOT NULL;

-- The gate: a task's latest entry, the run's listing, and its finished counts.
CREATE INDEX IF NOT EXISTS gate_by_task ON gate (task_id, id);
CREATE INDEX IF NOT EXISTS gate_by_run_id ON gate (run_id, id);
CREATE INDEX IF NOT EXISTS gate_by_run_done ON gate (run_id, done_at, state);

-- The desk's latest cards and the questions merged into one card.
CREATE INDEX IF NOT EXISTS desk_cards_by_run_id ON desk_cards (run_id, id);
CREATE INDEX IF NOT EXISTS desk_cards_merged ON desk_cards (closed_why, id) WHERE state = 'merged';

-- Notes listed for a run, runs found by project, and egress rows the pruner ages out.
CREATE INDEX IF NOT EXISTS notes_by_run ON notes (run_id, id);
CREATE INDEX IF NOT EXISTS runs_by_project ON runs (project, id);
CREATE INDEX IF NOT EXISTS egress_blocks_by_at ON egress_blocks (at);
";

/// Multi-project registry, named users, project memberships, invitations, the append-only audit
/// log, user-aware sessions, and desk-card attribution.
///
/// Existing `runs.project` values are registered as projects, the built-in `owner` admin is
/// seeded, and existing `panel_sessions` rows become sessions of that owner (keeping their
/// cookies valid). Existing rows are not destroyed or rewritten beyond the additive columns.
const V10: &str = r#"
CREATE TABLE projects (
    id          TEXT PRIMARY KEY NOT NULL,
    name        TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    config      TEXT NOT NULL DEFAULT '{}',
    state       TEXT NOT NULL DEFAULT 'active',
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    archived_at INTEGER
);
CREATE INDEX projects_by_state ON projects (state, id);

CREATE TABLE users (
    id            TEXT PRIMARY KEY NOT NULL,
    username      TEXT NOT NULL COLLATE NOCASE UNIQUE,
    display_name  TEXT NOT NULL,
    email         TEXT UNIQUE,
    global_role   TEXT NOT NULL DEFAULT 'member',
    status        TEXT NOT NULL DEFAULT 'active',
    is_system     INTEGER NOT NULL DEFAULT 0,
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    last_login_at INTEGER,
    metadata      TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX users_by_role ON users (global_role, status);

CREATE TABLE user_passwords (
    user_id    TEXT PRIMARY KEY NOT NULL REFERENCES users (id),
    phc        TEXT NOT NULL,
    algorithm  TEXT NOT NULL DEFAULT '',
    params     TEXT NOT NULL DEFAULT '',
    updated_at INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE project_members (
    project_id TEXT NOT NULL,
    user_id    TEXT NOT NULL REFERENCES users (id),
    role       TEXT NOT NULL,
    invited_by TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (project_id, user_id)
) WITHOUT ROWID;
CREATE INDEX project_members_by_user ON project_members (user_id, project_id);

CREATE TABLE invitations (
    id              TEXT PRIMARY KEY NOT NULL,
    token_hash      TEXT NOT NULL UNIQUE,
    project_id      TEXT,
    global_role     TEXT,
    project_role    TEXT,
    email           TEXT,
    target_username TEXT,
    invited_by      TEXT NOT NULL,
    created_at      INTEGER NOT NULL,
    expires_at      INTEGER NOT NULL,
    accepted_at     INTEGER,
    accepted_by     TEXT,
    revoked_at      INTEGER
);
CREATE INDEX invitations_by_project ON invitations (project_id, created_at);

CREATE TABLE audit_log (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    at            INTEGER NOT NULL,
    actor_user_id TEXT,
    actor_kind    TEXT NOT NULL DEFAULT 'system',
    actor_name    TEXT NOT NULL DEFAULT '',
    actor_role    TEXT NOT NULL DEFAULT '',
    actor_via     TEXT NOT NULL DEFAULT '',
    project_id    TEXT,
    action        TEXT NOT NULL,
    target        TEXT NOT NULL DEFAULT '',
    outcome       TEXT NOT NULL DEFAULT 'ok',
    detail        TEXT NOT NULL DEFAULT '',
    request_id    TEXT NOT NULL DEFAULT '',
    peer_ip       TEXT NOT NULL DEFAULT ''
);
CREATE INDEX audit_by_at ON audit_log (at, id);
CREATE INDEX audit_by_project ON audit_log (project_id, id);
CREATE INDEX audit_by_actor ON audit_log (actor_user_id, id);
CREATE INDEX audit_by_action ON audit_log (action, at);

ALTER TABLE panel_sessions ADD COLUMN user_id TEXT NOT NULL DEFAULT 'owner';
ALTER TABLE panel_sessions ADD COLUMN last_seen_at INTEGER NOT NULL DEFAULT 0;
ALTER TABLE panel_sessions ADD COLUMN revoked_at INTEGER;
ALTER TABLE panel_sessions ADD COLUMN auth_level TEXT NOT NULL DEFAULT 'password';
ALTER TABLE panel_sessions ADD COLUMN label TEXT NOT NULL DEFAULT '';
ALTER TABLE panel_sessions ADD COLUMN request_id TEXT;
ALTER TABLE panel_sessions ADD COLUMN user_agent TEXT NOT NULL DEFAULT '';
CREATE INDEX sessions_by_user ON panel_sessions (user_id, expires_at);

ALTER TABLE desk_cards ADD COLUMN answered_by TEXT;
ALTER TABLE desk_cards ADD COLUMN answered_by_name TEXT NOT NULL DEFAULT '';
ALTER TABLE desk_cards ADD COLUMN answered_via TEXT;
ALTER TABLE desk_cards ADD COLUMN answered_role TEXT;

-- The break-glass system admin. Its row is protected in the store and never needs a password.
INSERT OR IGNORE INTO users (id, username, display_name, email, global_role, status, is_system, created_at, updated_at)
VALUES ('owner', 'owner', 'Owner', NULL, 'admin', 'active', 1,
        CAST(strftime('%s', 'now') AS INTEGER) * 1000,
        CAST(strftime('%s', 'now') AS INTEGER) * 1000);

-- Every project that already has runs becomes a registered project.
INSERT OR IGNORE INTO projects (id, name, description, config, state, created_at, updated_at, archived_at)
SELECT DISTINCT project, project, '', '{}', 'active',
       CAST(strftime('%s', 'now') AS INTEGER) * 1000,
       CAST(strftime('%s', 'now') AS INTEGER) * 1000,
       NULL
FROM runs WHERE project <> '';

-- Keep the owner visible as a member of every existing project (global admins also bypass this).
INSERT OR IGNORE INTO project_members (project_id, user_id, role, invited_by, created_at, updated_at)
SELECT id, 'owner', 'owner', 'system',
       CAST(strftime('%s', 'now') AS INTEGER) * 1000,
       CAST(strftime('%s', 'now') AS INTEGER) * 1000
FROM projects;

-- Existing sessions were all owner-token sign-ins. `last_seen_at = 0` means "not tracked yet", so
-- an idle timeout starts from the first touch after upgrade rather than logging the owner out.
UPDATE panel_sessions SET auth_level = 'token';
"#;

const V11: &str = r"
-- Dynamic pool extras. `origin` says who may retire a row: `configured` (the configured
-- floor, control agents and every row from before this version), `extra` (created or
-- re-activated by the dynamic pool) or `owner` (added from the panel). Only `extra` rows are
-- ever retired; rows are never deleted, since sessions, checkpoints and exec ids depend on them.
ALTER TABLE agents ADD COLUMN origin TEXT NOT NULL DEFAULT 'configured';
CREATE INDEX agents_by_run_origin ON agents (run_id, origin, cluster);
";

const V12: &str = r"
-- W4 Phase 1: one durable row per gate attempt. An attempt is immutable in its worker, checkout
-- directory, gate branch, plan fingerprint and environment tag; its candidate (base, task head,
-- merged commit, tree) is written once. Only one attempt of an entry, and one slot of a run, may
-- be active (running, ready or landing) at a time.
CREATE TABLE gate_attempt (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    gate_id        INTEGER NOT NULL REFERENCES gate (id),
    run_id         INTEGER NOT NULL REFERENCES runs (id),
    task_id        TEXT NOT NULL,
    attempt_no     INTEGER NOT NULL,
    slot           INTEGER NOT NULL,
    worker_id      TEXT,
    checkout_dir   TEXT NOT NULL,
    gate_branch    TEXT NOT NULL,
    base_sha       TEXT,
    task_head_sha  TEXT,
    merged_sha     TEXT,
    tree_sha       TEXT,
    plan_fp        TEXT NOT NULL,
    env_tag        TEXT NOT NULL DEFAULT '',
    state          TEXT NOT NULL,
    checks         TEXT NOT NULL DEFAULT '[]',
    task_tests     TEXT,
    sample         TEXT,
    main_test      TEXT,
    audits         INTEGER NOT NULL DEFAULT 0,
    no_verdicts    INTEGER NOT NULL DEFAULT 0,
    failures       INTEGER NOT NULL DEFAULT 0,
    moves          INTEGER NOT NULL DEFAULT 0,
    external_moves INTEGER NOT NULL DEFAULT 0,
    cause          TEXT NOT NULL DEFAULT '',
    reason         TEXT NOT NULL DEFAULT '',
    timings        TEXT NOT NULL DEFAULT '{}',
    dir_clean      INTEGER NOT NULL DEFAULT 0,
    created_at     INTEGER NOT NULL,
    started_at     INTEGER,
    ready_at       INTEGER,
    ended_at       INTEGER
);
CREATE UNIQUE INDEX gate_attempt_by_gate_no ON gate_attempt (gate_id, attempt_no);
CREATE UNIQUE INDEX gate_attempt_one_active ON gate_attempt (gate_id)
    WHERE state IN ('running', 'ready', 'landing');
CREATE UNIQUE INDEX gate_attempt_active_slot ON gate_attempt (run_id, slot)
    WHERE state IN ('running', 'ready', 'landing');
CREATE INDEX gate_attempt_by_run_state ON gate_attempt (run_id, state, id);
CREATE INDEX gate_attempt_by_gate ON gate_attempt (gate_id, id);
CREATE INDEX gate_attempt_cleanup ON gate_attempt (run_id, ended_at)
    WHERE state IN ('merged', 'sent_back', 'held', 'superseded') AND dir_clean = 0;
CREATE INDEX gate_attempt_by_merged ON gate_attempt (run_id, merged_sha)
    WHERE merged_sha IS NOT NULL;
";

const V13: &str = r"
-- W3 Phase 1: verified passing gate checks, keyed by the exact run, project, slot, tree, base,
-- command, timeout and environment identity. Only passes live here; entries expire after 24 h.
CREATE TABLE gate_cache (
    key              TEXT PRIMARY KEY NOT NULL,
    kind             TEXT NOT NULL DEFAULT 'check',
    project          TEXT NOT NULL,
    run_id           INTEGER NOT NULL,
    slot             TEXT NOT NULL DEFAULT '',
    tree_oid         TEXT NOT NULL DEFAULT '',
    base_oid         TEXT NOT NULL DEFAULT '',
    command          TEXT NOT NULL DEFAULT '',
    timeout_secs     INTEGER NOT NULL DEFAULT 0,
    worker_id        TEXT NOT NULL DEFAULT '',
    boot_id          TEXT NOT NULL DEFAULT '',
    os               TEXT NOT NULL DEFAULT '',
    arch             TEXT NOT NULL DEFAULT '',
    shell_env_digest TEXT NOT NULL DEFAULT '',
    toolchain_digest TEXT NOT NULL DEFAULT '',
    tests            TEXT,
    detail           TEXT NOT NULL DEFAULT '',
    result           TEXT NOT NULL DEFAULT '',
    created_at       INTEGER NOT NULL,
    expires_at       INTEGER NOT NULL
);
CREATE INDEX gate_cache_by_expiry ON gate_cache (expires_at);
CREATE INDEX gate_cache_by_run ON gate_cache (project, run_id, kind);
";

const V14: &str = r"
-- W5: helper lookups: children of a parent, open children, and the per-run helper count.
-- Partial on `json_valid(data)` so a legacy/test row with malformed JSON can never break the
-- migration; helper queries include the same predicate so SQLite uses this index.
CREATE INDEX IF NOT EXISTS tasks_by_run_parent
    ON tasks (run_id, json_extract(data, '$.parent'), seq)
    WHERE json_valid(data);
";

const V15: &str = r"
-- W1 PR5: generation-tagged lease claims. One row per claim generation; `active = 1` is the
-- current claim of the task. Additive: no existing table or row is touched.
CREATE TABLE task_claims (
    task_id     TEXT NOT NULL,
    generation  INTEGER NOT NULL,
    run_id      INTEGER NOT NULL REFERENCES runs (id),
    agent_id    TEXT NOT NULL DEFAULT '',
    mode        TEXT NOT NULL,                 -- effective lease mode: 'serial' | 'optimistic'
    hard        TEXT NOT NULL DEFAULT '[]',    -- JSON array of andaime_store::lease::Scope
    writes      TEXT NOT NULL DEFAULT '[]',    -- JSON array of Scope (declared write intent)
    active      INTEGER NOT NULL DEFAULT 0,
    claimed_at  INTEGER NOT NULL,
    released_at INTEGER,
    PRIMARY KEY (task_id, generation)
) WITHOUT ROWID;
CREATE UNIQUE INDEX task_claims_active ON task_claims (task_id) WHERE active = 1;
CREATE INDEX task_claims_by_run ON task_claims (run_id, active);
";

const V16: &str = r"
-- W4 Phase 2: batched landing. A batch chains the individually checked attempts of disjoint
-- tasks sharing one base into a combined tree. A gate row records the commit and tree its own
-- checks/audit/task done-test actually covered (`checks_commit_sha`, `checks_tree_sha`)
-- separately from the commit that landed (`commit_sha`), so a batch landing never implies the
-- per-entry checks covered the combined batch tree. `gate_batch.checks` and its project
-- done-test are bound to the combined `gate_batch.head_sha`/`tree_sha`; each `gate_batch_entry`
-- keeps the member's exact checked commit/tree, task test counts and audit count.
ALTER TABLE gate_attempt ADD COLUMN batch_blocked INTEGER NOT NULL DEFAULT 0;
ALTER TABLE gate ADD COLUMN checks_commit_sha TEXT;
ALTER TABLE gate ADD COLUMN checks_tree_sha TEXT;

CREATE TABLE gate_batch (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id         INTEGER NOT NULL REFERENCES runs (id),
    state          TEXT NOT NULL,            -- constructing, checking, ready, landing, merged, failed, superseded
    base_sha       TEXT NOT NULL,
    head_sha       TEXT,
    tree_sha       TEXT,
    plan_fp        TEXT NOT NULL,
    worker_id      TEXT,
    -- gate-batches/<project>/<batch_id>.<ulid>
    checkout_dir   TEXT NOT NULL,
    -- last recorded step branch, and the previous step branch (`into` for the next step)
    branch         TEXT NOT NULL,
    prev_branch    TEXT NOT NULL DEFAULT '',
    -- 1 while the next step's branch is recorded in `branch` before its merge call has been
    -- recorded (crash-after-push-before-record recovery reuses this exact branch/exec id)
    branch_pending INTEGER NOT NULL DEFAULT 0,
    step           INTEGER NOT NULL DEFAULT 0, -- next step index / number of merged tasks
    checks         TEXT NOT NULL DEFAULT '[]',
    sample         TEXT,
    main_test      TEXT,
    timings        TEXT NOT NULL DEFAULT '{}',
    -- separate tree-binding record: per-entry verdict trees vs the combined batch tree
    binding        TEXT NOT NULL DEFAULT '{}',
    reason         TEXT NOT NULL DEFAULT '',
    created_at     INTEGER NOT NULL,
    started_at     INTEGER,
    ready_at       INTEGER,
    ended_at       INTEGER,
    dir_clean      INTEGER NOT NULL DEFAULT 0
);

CREATE UNIQUE INDEX gate_batch_one_active ON gate_batch (run_id)
    WHERE state IN ('constructing', 'checking', 'ready', 'landing');
CREATE INDEX gate_batch_by_run ON gate_batch (run_id, id);
CREATE INDEX gate_batch_by_head ON gate_batch (run_id, head_sha) WHERE head_sha IS NOT NULL;
CREATE INDEX gate_batch_cleanup ON gate_batch (run_id, ended_at)
    WHERE state IN ('merged', 'failed', 'superseded') AND dir_clean = 0;

CREATE TABLE gate_batch_entry (
    batch_id           INTEGER NOT NULL REFERENCES gate_batch (id),
    gate_id            INTEGER NOT NULL,
    attempt_id         INTEGER NOT NULL REFERENCES gate_attempt (id),
    task_id            TEXT NOT NULL,
    rank               INTEGER NOT NULL,
    base_sha           TEXT NOT NULL,
    task_head_sha      TEXT NOT NULL,
    -- the individual merge commit and tree the member's checks, task done-test and audit covered
    attempt_merged_sha TEXT NOT NULL DEFAULT '',
    attempt_tree_sha   TEXT NOT NULL DEFAULT '',
    task_tests         TEXT,
    audits             INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (batch_id, gate_id)
) WITHOUT ROWID;
CREATE INDEX gate_batch_entry_by_attempt ON gate_batch_entry (attempt_id);
CREATE INDEX gate_batch_entry_by_rank ON gate_batch_entry (batch_id, rank);
";

/// Indexes for what the Overview reads on every build. Only indexes change: no table or row is
/// touched.
const V17: &str = r"
-- A run's task list with each task's state, from the index alone: a task's row holds its whole
-- text, so reading the rows for two short columns costs the table. It keeps the order of
-- tasks_by_run_seq and takes its place.
CREATE INDEX IF NOT EXISTS tasks_by_run_list ON tasks (run_id, seq, id, state, updated_at);
DROP INDEX IF EXISTS tasks_by_run_seq;

-- The same index as before with more columns. Without them SQLite would rather walk the whole of
-- tasks_by_run_list than look up one state here; with them a page of merged tasks, and the merged
-- tasks counted by cluster, come from the index alone.
DROP INDEX IF EXISTS tasks_by_run;
CREATE INDEX tasks_by_run ON tasks (run_id, state, updated_at, seq, id, cluster);

-- How the gate's attempts of the last minutes ended, without reading the run's whole history.
CREATE INDEX IF NOT EXISTS gate_attempt_by_run_ended ON gate_attempt (run_id, ended_at, state, task_id);

-- One caller's last successful call, as one lookup instead of a scan of the day's calls.
CREATE INDEX IF NOT EXISTS execs_last_ok ON execs (requested_by, done_at) WHERE state = 'done';
";

const V18: &str = r"
-- What a project's finished product must do, in a customer's words. It belongs to the project, not
-- to a run. Whether it works is read from proof_runs, never stored here.
CREATE TABLE outcomes (
    project    TEXT NOT NULL,
    id         TEXT NOT NULL,
    rank       INTEGER NOT NULL,
    state      TEXT NOT NULL,                 -- 'active' | 'waits' | 'stuck' | 'retired'
    why        TEXT NOT NULL DEFAULT '',
    data       TEXT NOT NULL,                 -- JSON: the sentence, its steps, what it needs
    best       INTEGER NOT NULL DEFAULT 0,    -- the most steps ever true in a row on main
    approach   INTEGER NOT NULL DEFAULT 1,
    mark_at    INTEGER NOT NULL,              -- pieces of work count against the approach from here
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (project, id)
) WITHOUT ROWID;

-- How each outcome is proven and, under the outcome '', how the product is built and started.
-- Versions are only added.
CREATE TABLE proofs (
    project TEXT NOT NULL,
    outcome TEXT NOT NULL,
    version INTEGER NOT NULL,
    body    TEXT NOT NULL,                    -- JSON
    author  TEXT NOT NULL,
    at      INTEGER NOT NULL,
    PRIMARY KEY (project, outcome, version)
);

-- What each run of a proof found: on main, or on a task's branch.
CREATE TABLE proof_runs (
    id         INTEGER PRIMARY KEY,
    project    TEXT NOT NULL,
    outcome    TEXT NOT NULL,
    proof      INTEGER NOT NULL,
    recipe     INTEGER NOT NULL,
    commit_sha TEXT NOT NULL,
    worker     TEXT NOT NULL,
    task       TEXT,
    result     TEXT NOT NULL,                 -- 'green' | 'not_started' | 'could_not_act' | 'wrong' | 'broken'
    green      INTEGER NOT NULL,
    detail     TEXT NOT NULL,
    log        TEXT NOT NULL,
    began      INTEGER NOT NULL,              -- when its commit was checked out
    ms         INTEGER NOT NULL,
    at         INTEGER NOT NULL
);
CREATE INDEX proof_runs_by_outcome ON proof_runs (project, outcome, id);
CREATE INDEX proof_runs_by_task ON proof_runs (task, id) WHERE task IS NOT NULL;

-- The outcome a task works on.
ALTER TABLE tasks ADD COLUMN outcome TEXT;
CREATE INDEX tasks_by_outcome ON tasks (outcome, run_id, seq) WHERE outcome IS NOT NULL;
";

/// Several projects at work at once: whose each event and call is, how a project's agents are
/// named, and which projects the owner wants running.
const V19: &str = r"
-- Whose news an event is. Null: about the whole controller (workers, tokens, updates), or from
-- before this column and not certain.
ALTER TABLE events ADD COLUMN run_id INTEGER REFERENCES runs (id);

-- An old event is news of the run its subject belongs to: a task, a desk card, a batch of the gate,
-- or the project itself, whose run is the one that was open then.
UPDATE events SET run_id = COALESCE(
    (SELECT t.run_id FROM tasks t WHERE t.id = events.subject),
    CASE WHEN subject GLOB 'D-[0-9]*'
         THEN (SELECT d.run_id FROM desk_cards d WHERE d.id = CAST(substr(events.subject, 3) AS INTEGER)) END,
    CASE WHEN subject GLOB 'batch-[0-9]*'
         THEN (SELECT b.run_id FROM gate_batch b WHERE b.id = CAST(substr(events.subject, 7) AS INTEGER)) END,
    (SELECT r.id FROM runs r WHERE r.project = events.subject AND r.started_at <= events.at
     ORDER BY r.id DESC LIMIT 1))
WHERE kind NOT IN ('worker', 'enroll', 'token', 'controller', 'budget', 'balance');

-- The others of a run name an agent, a rule or a matter, and agents went from one project to the
-- next. They are certain only for a time in which a single project worked: from the start of its run
-- to an hour after the last that is known of it. A run with neither a task nor an agent is one that
-- was only looked at.
CREATE TEMP TABLE worked AS
    SELECT id, project, started_at AS since,
           MAX(started_at, COALESCE((SELECT MAX(at) FROM events WHERE run_id = runs.id), 0),
               COALESCE((SELECT MAX(updated_at) FROM tasks WHERE run_id = runs.id), 0),
               COALESCE((SELECT MAX(updated_at) FROM agents WHERE run_id = runs.id), 0)) + 3600000 AS until
    FROM runs WHERE id IN (SELECT run_id FROM tasks) OR id IN (SELECT run_id FROM agents);
UPDATE events SET run_id =
    (SELECT CASE WHEN COUNT(DISTINCT w.project) = 1 THEN MAX(w.id) END FROM worked w
     WHERE events.at BETWEEN w.since AND w.until)
WHERE run_id IS NULL
  AND kind IN ('agent', 'desk', 'exec', 'gate', 'health', 'lease', 'outcome', 'overseer', 'owner', 'plan', 'pool',
               'run', 'task', 'watch');
DROP TABLE worked;

CREATE INDEX events_by_run ON events (run_id, id);
CREATE INDEX events_notable_by_run ON events (run_id, id) WHERE level <> 'info';
CREATE INDEX events_notable_by_run_kind ON events (run_id, kind, id) WHERE level <> 'info';
-- The same index as before, with what a count of one run's events needs besides.
DROP INDEX events_by_kind_at;
CREATE INDEX events_by_kind_at ON events (kind, at, level, run_id);

-- Whose call it is. Null: the owner's or the controller's own, or from before this column.
ALTER TABLE execs ADD COLUMN run_id INTEGER REFERENCES runs (id);
-- The latest calls of one run, however busy the others are.
CREATE INDEX execs_by_run ON execs (run_id, created_at);

-- What goes before the name of each of the project's agents, so two projects can never have one of
-- the same name. Settled when its first run starts and never changed. Empty for the one project
-- whose agents have plain names; null while it is not settled.
ALTER TABLE projects ADD COLUMN agent_prefix TEXT;
CREATE UNIQUE INDEX projects_by_agent_prefix ON projects (agent_prefix) WHERE agent_prefix IS NOT NULL;

-- The owner started it and did not stop it: a controller that starts again starts it again.
ALTER TABLE projects ADD COLUMN wanted INTEGER NOT NULL DEFAULT 0;

-- Who spent the tokens `usage_daily` counts, by project. A request no project made is in no row, and
-- neither is what was counted before this version: nothing says whose that was.
CREATE TABLE usage_by_project (
    day      TEXT NOT NULL,
    provider TEXT NOT NULL,
    model    TEXT NOT NULL,
    project  TEXT NOT NULL,
    requests INTEGER NOT NULL DEFAULT 0,
    input    INTEGER NOT NULL DEFAULT 0,
    output   INTEGER NOT NULL DEFAULT 0,
    cached   INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day, provider, model, project)
) WITHOUT ROWID;
-- But for the last day counted, which a build in between kept as one value, without the models.
INSERT OR IGNORE INTO usage_by_project (day, provider, model, project, requests, input, output, cached)
    SELECT kept.day, r.value ->> 'provider', '', r.value ->> 'project', r.value ->> 'requests',
           r.value ->> 'input', r.value ->> 'output', r.value ->> 'cached'
    FROM (SELECT value ->> 'day' AS day, value -> 'rows' AS rows FROM meta
          WHERE key = 'usage.projects_today' AND json_valid(value)) AS kept, json_each(kept.rows) AS r;
DELETE FROM meta WHERE key = 'usage.projects_today';
";

/// Batches of the gate stand on one another: each on main, or on the head of another one that is
/// still checked. Two on the same base would each be right and could not both land.
const V20: &str = r"
DROP INDEX gate_batch_one_active;
CREATE UNIQUE INDEX gate_batch_one_on_a_base ON gate_batch (run_id, base_sha)
    WHERE state IN ('constructing', 'checking', 'ready', 'landing');
";

/// Batches of the gate are checked beside one another, all on main as it is. What passed and lost main
/// to another one is carried over to the new main.
const V21: &str = r"
DROP INDEX gate_batch_one_on_a_base;
CREATE INDEX gate_batch_active ON gate_batch (run_id, id)
    WHERE state IN ('constructing', 'checking', 'ready', 'landing');
";

/// What every page and every pass of the prover asks: which proofs were taken away, and the last run
/// of each outcome on main. Both tables are small, so the indexes are there in a moment; without
/// them each answer read all proofs and all runs the project ever had.
const V22: &str = r"
CREATE INDEX proofs_taken_away ON proofs (project, outcome, version) WHERE body = 'null';
-- With `task`, though it is null in every entry: without it SQLite reads the row to see that.
CREATE INDEX proof_runs_on_main ON proof_runs (project, outcome, id, proof, task) WHERE task IS NULL;

-- The notes of some tasks: every agent that starts a task asks for them, and read all of its run's.
CREATE INDEX notes_by_task ON notes (run_id, task_id);

-- The few calls that took pictures. This one is made by reading `execs` once: some seconds, once.
CREATE INDEX execs_looks ON execs (created_at) WHERE tool = 'look';
";

/// The calls that took pictures, by who asked for them. The Overview shows a run's newest, and to
/// find them read the run's last 5,000 calls whole, and 20,000 of the gate's for the pages of main:
/// half a minute when the machine had just read something else. Made as `execs_looks` was, once.
const V23: &str = r"
CREATE INDEX execs_looks_by ON execs (requested_by, created_at, cwd) WHERE tool = 'look' AND state = 'done';
";

/// Projects deleted for good. The row says what is still to clear, and keeps what is never given out
/// again: the names of the project's agents and the numbers of its tasks.
const V24: &str = r"
CREATE TABLE deleted_projects (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    project      TEXT NOT NULL,
    agent_prefix TEXT,                         -- as in `projects`
    last_task    INTEGER NOT NULL,             -- the highest number a task had by then
    runs         TEXT NOT NULL,                -- JSON array: those that still have rows
    workers      TEXT NOT NULL DEFAULT '[]',   -- JSON array: those with nothing of it any more
    deleted_at   INTEGER NOT NULL
);
";

/// Brings the schema to [`SCHEMA_VERSION`] in one transaction.
pub(crate) fn migrate(conn: &mut Connection) -> Result<(), StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).ctx("begin the migration")?;
    let found: u32 = tx.pragma_query_value(None, "user_version", |r| r.get(0)).ctx("read user_version")?;
    if found > SCHEMA_VERSION {
        return Err(StoreError::NewerSchema { found, supported: SCHEMA_VERSION });
    }
    for (to, step) in (1..).zip(MIGRATIONS.iter()).skip(found as usize) {
        tx.execute_batch(step).map_err(|source| StoreError::Migrate { to, source })?;
        tx.pragma_update(None, "user_version", to).ctx("set user_version")?;
        tracing::info!(to, "migrated the store schema");
    }
    tx.commit().ctx("commit the migration")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(c: &Connection) -> u32 {
        c.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap()
    }

    #[test]
    fn migrating_twice_changes_nothing() {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c).unwrap();
        migrate(&mut c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
    }

    #[test]
    fn a_version_1_store_keeps_its_rows_through_version_2() {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch(V1).unwrap();
        c.pragma_update(None, "user_version", 1).unwrap();
        c.execute_batch(
            "INSERT INTO runs (project, started_at) VALUES ('p', 1);
             INSERT INTO agents (id, run_id, cluster, role, state, updated_at) VALUES ('a', 1, 'c', 'builder', 'idle', 1);
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES ('T-001', 1, 'c', 't', 'ready', 1);",
        )
        .unwrap();
        migrate(&mut c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        let (turns, doing): (u32, String) =
            c.query_row("SELECT turns, doing FROM agents WHERE id = 'a'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((turns, doing.as_str()), (0, ""));
        let (kind, priority): (String, String) = c
            .query_row("SELECT kind, priority FROM tasks WHERE id = 'T-001'", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!((kind.as_str(), priority.as_str()), ("build", "normal"));
    }

    #[test]
    fn a_version_3_store_keeps_its_execs_through_version_4() {
        let mut c = Connection::open_in_memory().unwrap();
        for (v, step) in (1..).zip([V1, V2, V3]) {
            c.execute_batch(step).unwrap();
            c.pragma_update(None, "user_version", v).unwrap();
        }
        c.execute_batch(
            "INSERT INTO workers (id, seq, name, cert_fingerprint, token_id, enrolled_at) VALUES ('w-01', 1, 'a', 'fp', 't', 1);
             INSERT INTO execs (id, worker_id, tool, input, timeout_secs, state, created_at)
                 VALUES ('x_1', 'w-01', 'shell', '{}', 5, 'queued', 1);",
        )
        .unwrap();
        migrate(&mut c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        let sandbox: Option<String> =
            c.query_row("SELECT sandbox FROM execs WHERE id = 'x_1'", [], |r| r.get(0)).unwrap();
        assert_eq!(sandbox, None, "an exec from before runs as it was asked: as the worker");
        let n: u32 = c.query_row("SELECT COUNT(*) FROM egress_blocks", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    /// A store at `version`, with a day of usage counted per provider and model.
    fn store_at(version: u32) -> Connection {
        let c = Connection::open_in_memory().unwrap();
        for (v, step) in (1..=version).zip(MIGRATIONS) {
            c.execute_batch(step).unwrap();
            c.pragma_update(None, "user_version", v).unwrap();
        }
        c.execute_batch(
            "INSERT INTO usage_daily (day, provider, model, requests, input, output, cached)
                 VALUES ('2026-12-18', 'deepseek', 'deepseek-flash', 3, 900, 60, 600),
                        ('2026-12-18', 'driftwood', 'qwen', 40, 50000, 4000, 1.0e19);",
        )
        .unwrap();
        c
    }

    /// Version 22 only adds indexes; what each is for uses it, on a store that has its statistics.
    #[test]
    fn a_version_21_store_migrates_to_v22_keeping_rows_and_gaining_indexes() {
        let mut c = store_at(21);
        c.execute_batch(
            "INSERT INTO runs (id, project, phase, started_at) VALUES (1, 'p', 'build', 1);
             WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000)
             INSERT INTO notes (run_id, at, agent_id, task_id, title, body)
             SELECT 1, i, 'b-1', 'T-' || (i % 200), 't', 'b' || i FROM n;",
        )
        .unwrap();
        migrate(&mut c).unwrap();
        crate::db::optimize(&c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        let notes: u32 = c.query_row("SELECT COUNT(*) FROM notes", [], |r| r.get(0)).unwrap();
        assert_eq!(notes, 2000);
        let cases = [
            (
                "SELECT n.id FROM notes n WHERE n.run_id = 1 AND n.task_id IN (SELECT value FROM json_each('[\"T-1\"]'))",
                "INDEX notes_by_task (run_id=? AND task_id=?)",
            ),
            (
                "SELECT 1 FROM notes WHERE run_id = 1 AND agent_id = 'b-1' AND task_id IS 'T-1' AND title = 't' AND body = 'b'",
                "INDEX notes_by_task (run_id=? AND task_id=?)",
            ),
            (
                "SELECT MAX(version) FROM proofs WHERE project = 'p' AND outcome = 'A' AND body = 'null'",
                "COVERING INDEX proofs_taken_away (project=? AND outcome=?)",
            ),
        ];
        for (sql, want) in cases {
            let got = plan(&c, sql);
            assert!(got.contains(want), "{sql}\nexpected {want}, got:\n{got}");
        }
    }

    #[test]
    fn version_3_and_4_stores_keep_their_usage_through_version_5() {
        for from in [3, 4] {
            let mut c = store_at(from);
            migrate(&mut c).unwrap();
            assert_eq!(version(&c), SCHEMA_VERSION);
            let daily: Vec<(String, i64)> = c
                .prepare("SELECT provider, requests FROM usage_daily ORDER BY provider")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(daily, [("deepseek".to_owned(), 3), ("driftwood".to_owned(), 40)], "from {from}");
            // The rows counted before are moved over as they are, damage included, as no one's.
            let moved = c
                .query_row(
                    "SELECT COUNT(*), SUM(requests), SUM(cached) FROM usage_by_role
                     WHERE day = '2026-12-18' AND role = 'unattributed'",
                    [],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, f64>(2)?)),
                )
                .unwrap();
            assert_eq!((moved.0, moved.1), (2, 43), "from {from}");
            assert!(moved.2 >= 1.0e19, "from {from}");
        }
    }

    /// V7 reads and writes only `runs`, so it holds from V4 (before the usage per role) as from
    /// V5 and V6.
    #[test]
    fn version_4_to_6_stores_keep_their_runs_through_version_7_not_done() {
        for from in [4, 5, 6] {
            let mut c = store_at(from);
            c.execute_batch(
                "INSERT INTO runs (project, started_at, phase, paused) VALUES ('linkshort', 7, 'build', 1);
                 INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES ('T-001', 1, 'c', 't', 'merged', 1);",
            )
            .unwrap();
            migrate(&mut c).unwrap();
            assert_eq!(version(&c), SCHEMA_VERSION);
            let run = c
                .query_row(
                    "SELECT project, started_at, phase, paused, ended_at, done_at, done_commit, done_summary FROM runs",
                    [],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, bool>(3)?,
                            r.get::<_, Option<i64>>(4)?,
                            r.get::<_, Option<i64>>(5)?,
                            r.get::<_, Option<String>>(6)?,
                            r.get::<_, Option<String>>(7)?,
                        ))
                    },
                )
                .unwrap();
            assert_eq!(
                run,
                ("linkshort".into(), 7, "build".into(), true, None, None, None, None),
                "from {from}: a run from before is kept, and is not done"
            );
            c.execute("UPDATE runs SET done_at = 9, done_commit = 'abc', done_summary = '2 tests passed'", []).unwrap();
        }
    }

    /// V8 only adds the desk's table: a V7 store keeps its runs and events, and gets an empty desk.
    #[test]
    fn a_version_7_store_gets_an_empty_desk_through_version_8() {
        let mut c = store_at(7);
        c.execute_batch(
            "INSERT INTO runs (project, started_at, phase, done_at) VALUES ('linkshort', 7, 'build', 9);
             INSERT INTO events (at, level, kind, title) VALUES (8, 'warn', 'budget', 'deepseek spend is past its daily target');",
        )
        .unwrap();
        migrate(&mut c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        let (project, done_at): (String, i64) =
            c.query_row("SELECT project, done_at FROM runs", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((project.as_str(), done_at), ("linkshort", 9));
        let events: u32 = c.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0)).unwrap();
        assert_eq!(events, 1);
        let cards: u32 = c.query_row("SELECT COUNT(*) FROM desk_cards", [], |r| r.get(0)).unwrap();
        assert_eq!(cards, 0);
        c.execute(
            "INSERT INTO desk_cards (run_id, kind, matter, source, title, created_at, updated_at)
             VALUES (1, 'decision', 'scope', 'overseer', 'Go past M0?', 10, 10)",
            [],
        )
        .unwrap();
        let (state, options): (String, String) =
            c.query_row("SELECT state, options FROM desk_cards", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((state.as_str(), options.as_str()), ("open", "[]"));
    }

    #[test]
    fn notes_are_searchable() {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c).unwrap();
        c.execute_batch(
            "INSERT INTO runs (project, started_at) VALUES ('p', 1);
             INSERT INTO notes (run_id, at, agent_id, title, body) VALUES (1, 1, 'a', 'Database layout', 'links live in links.json');
             INSERT INTO notes (run_id, at, agent_id, title, body) VALUES (1, 1, 'a', 'Other', 'nothing here');",
        )
        .unwrap();
        let n: u32 =
            c.query_row("SELECT COUNT(*) FROM notes_fts WHERE notes_fts MATCH 'links'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        c.execute("DELETE FROM notes WHERE title = 'Database layout'", []).unwrap();
        let n: u32 =
            c.query_row("SELECT COUNT(*) FROM notes_fts WHERE notes_fts MATCH 'links'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "the index follows deletes");
    }

    #[test]
    fn a_newer_schema_is_refused() {
        let mut c = Connection::open_in_memory().unwrap();
        c.pragma_update(None, "user_version", SCHEMA_VERSION + 1).unwrap();
        let err = migrate(&mut c).unwrap_err();
        assert!(
            matches!(err, StoreError::NewerSchema { found, supported } if found == SCHEMA_VERSION + 1 && supported == SCHEMA_VERSION),
            "{err}"
        );
    }

    fn index_names(c: &Connection) -> Vec<String> {
        c.prepare("SELECT name FROM sqlite_master WHERE type = 'index' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<Vec<String>, _>>()
            .unwrap()
    }

    fn plan(c: &Connection, sql: &str) -> String {
        let mut st = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let rows: Vec<String> = st.query_map([], |r| r.get::<_, String>(3)).unwrap().map(Result::unwrap).collect();
        rows.join("\n")
    }

    /// The V9 indexes still there: V17 put `tasks_by_run_list` in the place of `tasks_by_run_seq`.
    const V9_INDEXES: [&str; 17] = [
        "tasks_by_seq",
        "agents_by_run_id",
        "agents_by_worker",
        "agent_sessions_by_started",
        "events_by_kind_at",
        "events_by_subject",
        "events_notable_by_id",
        "execs_by_state_created",
        "execs_finished_by_done",
        "gate_by_task",
        "gate_by_run_id",
        "gate_by_run_done",
        "desk_cards_by_run_id",
        "desk_cards_merged",
        "notes_by_run",
        "runs_by_project",
        "egress_blocks_by_at",
    ];

    /// A store like a run of some days: `n` tasks, 30 of them open, and the rows that come with
    /// them, with the planner's statistics taken.
    fn with_statistics(n: u32) -> Connection {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c).unwrap();
        c.execute_batch(&format!(
            "INSERT INTO runs (project, started_at) VALUES ('p', 1);
             INSERT INTO workers (id, seq, name, cert_fingerprint, token_id, enrolled_at) VALUES ('w-01', 1, 'n', 'f', 't', 1);
             CREATE TEMP TABLE n AS WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {n})
                 SELECT i FROM n;
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, data, seq)
                 SELECT printf('T-%03d', i), 1, 'c', 't',
                        CASE WHEN i % ({n} / 30) = 0 THEN iif(i % 2, 'running', 'ready') ELSE 'merged' END, i,
                        json_object('brief', hex(zeroblob(1000))), i FROM n;
             INSERT INTO agents (id, run_id, cluster, role, state, updated_at)
                 SELECT printf('builder-%02d', i), 1, 'c', 'builder', 'idle', i FROM n WHERE i <= 70;
             INSERT INTO agent_sessions (agent_id, session, kind, started_at)
                 SELECT printf('builder-%02d', i % 70 + 1), i, 'task', i FROM n;
             INSERT INTO execs (id, worker_id, tool, input, timeout_secs, state, requested_by, created_at, done_at)
                 SELECT 'x' || i || '.' || j, 'w-01', 'read', '{{}}', 1, 'done', printf('builder-%02d', i % 70 + 1), i, i
                 FROM n JOIN (SELECT i AS j FROM n WHERE i <= 5);
             INSERT INTO events (at, level, kind, subject, title)
                 SELECT i, iif(i % 5, 'info', 'warn'), iif(i % 7, 'task', 'watch'), printf('T-%03d', i), 't' FROM n;
             INSERT INTO gate (run_id, task_id, entered_at, state, done_at)
                 SELECT 1, printf('T-%03d', i), i, 'merged', i FROM n;
             INSERT INTO gate_attempt (gate_id, run_id, task_id, attempt_no, slot, checkout_dir, gate_branch, plan_fp, state,
                                       checks, created_at, ended_at)
                 SELECT i, 1, printf('T-%03d', i), 1, 0, 'd', 'b', 'p', iif(i % 3, 'superseded', 'merged'),
                        hex(zeroblob(500)), i, i FROM n;
             INSERT INTO desk_cards (run_id, kind, matter, source, title, state, closed_why, created_at, updated_at)
                 SELECT 1, 'status', 'spend', 'desk', 't', iif(i % 9, 'closed', 'merged'), i, i, i FROM n;
             INSERT INTO notes (run_id, at, agent_id, title, body) SELECT 1, i, 'a', 't', 'b' FROM n;
             INSERT INTO egress_blocks (run_id, at, agent_id, exec_id, profile, allowed, blocked)
                 SELECT 1, i, 'a', 'x' || i, 'p', 1, 1 FROM n;
             DROP TABLE n;"
        ))
        .unwrap();
        crate::db::optimize(&c).unwrap();
        c
    }

    #[test]
    fn a_fresh_store_has_the_lookup_indexes_and_its_queries_use_them() {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c).unwrap();
        let names = index_names(&c);
        for want in V9_INDEXES {
            assert!(names.iter().any(|n| n == want), "missing index {want}: {names:?}");
        }
        let cases = [
            ("SELECT id, state FROM tasks WHERE run_id = 1 ORDER BY seq", "tasks_by_run_list"),
            ("SELECT COALESCE(MAX(seq), 0) + 1 FROM tasks", "tasks_by_seq"),
            ("SELECT id FROM agents WHERE run_id = 1 ORDER BY id", "agents_by_run_id"),
            ("SELECT id FROM agents WHERE run_id = 1 AND worker_id = 'w' ORDER BY id", "agents_by_worker"),
            ("SELECT id FROM events WHERE level <> 'info' ORDER BY id DESC LIMIT 10", "events_notable_by_id"),
            (
                "SELECT level, COUNT(*) FROM events WHERE kind = 'watch' AND at >= 1 GROUP BY level ORDER BY level",
                "events_by_kind_at",
            ),
            ("SELECT id FROM events WHERE subject = 'T-001' ORDER BY id DESC LIMIT 5", "events_by_subject"),
            ("SELECT state, reason FROM gate WHERE task_id = 'T-001' ORDER BY id DESC LIMIT 1", "gate_by_task"),
            ("SELECT id FROM gate WHERE run_id = 1 ORDER BY id DESC LIMIT 5", "gate_by_run_id"),
            (
                "SELECT COALESCE(SUM(state = 'merged'), 0) FROM gate WHERE run_id = 1 AND done_at >= 1",
                "gate_by_run_done",
            ),
            ("SELECT id FROM desk_cards WHERE run_id = 1 ORDER BY id DESC LIMIT 5", "desk_cards_by_run_id"),
            ("SELECT id FROM desk_cards WHERE state = 'merged' AND closed_why = 'x' ORDER BY id", "desk_cards_merged"),
            ("SELECT id FROM notes WHERE run_id = 1 ORDER BY id DESC LIMIT 5", "notes_by_run"),
            (
                "SELECT id FROM runs WHERE project = 'p' AND ended_at IS NULL ORDER BY id DESC LIMIT 1",
                "runs_by_project",
            ),
            ("SELECT id FROM execs WHERE done_at IS NOT NULL AND done_at < 100", "execs_finished_by_done"),
            (
                "SELECT requested_by, MAX(done_at) FROM execs
                 WHERE created_at >= 1 AND state = 'done' AND done_at IS NOT NULL GROUP BY requested_by",
                "execs_by_state_created",
            ),
            ("SELECT MAX(started_at) FROM agent_sessions WHERE agent_id = 'a'", "agent_sessions_by_started"),
            ("SELECT id FROM egress_blocks WHERE at < 100", "egress_blocks_by_at"),
        ];
        let stores = [(c, "a fresh store"), (with_statistics(1_500), "one with statistics")];
        for (sql, want) in cases {
            for (c, which) in &stores {
                let got = plan(c, sql);
                assert!(got.contains(want), "{sql}\nexpected {want} on {which}, got:\n{got}");
            }
        }
    }

    #[test]
    fn a_version_16_store_keeps_its_rows_and_gains_the_overview_indexes_through_v17() {
        let mut c = store_at(16);
        c.execute_batch(
            "INSERT INTO runs (project, started_at) VALUES ('linkshort', 7);
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq)
                 VALUES ('T-001', 1, 'c', 't', 'merged', 1, 1), ('T-002', 1, 'c', 't', 'ready', 2, 2);",
        )
        .unwrap();
        migrate(&mut c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        let names = index_names(&c);
        for want in ["tasks_by_run", "tasks_by_run_list", "gate_attempt_by_run_ended", "execs_last_ok"] {
            assert!(names.iter().any(|n| n == want), "missing index {want}: {names:?}");
        }
        assert!(!names.iter().any(|n| n == "tasks_by_run_seq"), "tasks_by_run_list does its work");
        let mut st = c.prepare("SELECT id FROM tasks WHERE run_id = 1 ORDER BY seq").unwrap();
        let ids: Vec<String> = st.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert_eq!(ids, ["T-001", "T-002"]);
    }

    /// The V17 indexes serve what they are for, and take no query from an index that serves it
    /// better, on a fresh store, a young one and a grown one.
    #[test]
    fn the_overview_indexes_serve_their_queries_and_take_no_other() {
        let mut fresh = Connection::open_in_memory().unwrap();
        migrate(&mut fresh).unwrap();
        let stores = [(fresh, "fresh"), (with_statistics(60), "young"), (with_statistics(3_000), "grown")];
        let cases = [
            (
                "SELECT id, state FROM tasks WHERE run_id = 1 ORDER BY seq",
                "COVERING INDEX tasks_by_run_list (run_id=?)",
            ),
            (
                "SELECT task_id, state, ended_at FROM gate_attempt WHERE run_id = 1 AND ended_at >= 5",
                "COVERING INDEX gate_attempt_by_run_ended (run_id=? AND ended_at>?)",
            ),
            (
                "SELECT MAX(done_at) FROM execs WHERE requested_by = 'builder-01' AND state = 'done'",
                "COVERING INDEX execs_last_ok (requested_by=?)",
            ),
            // One state of a run, or the open ones, never the run's whole list.
            (
                "SELECT data FROM tasks WHERE run_id = 1
                 AND state IN ('waiting', 'ready', 'running', 'gate', 'paused', 'sent_back') ORDER BY +seq",
                "tasks_by_run (run_id=? AND state=?)",
            ),
            (
                "SELECT id FROM tasks WHERE run_id = 1 AND state = 'merged' ORDER BY updated_at DESC, seq DESC LIMIT 9",
                "COVERING INDEX tasks_by_run (run_id=? AND state=?)",
            ),
            (
                "UPDATE tasks SET state = 'ready', updated_at = 9 WHERE run_id = 1 AND state = 'waiting'
                 AND NOT EXISTS (SELECT 1 FROM task_deps d JOIN tasks t ON t.id = d.depends_on
                                 WHERE d.task_id = tasks.id AND t.state <> 'merged')",
                "COVERING INDEX tasks_by_run (run_id=? AND state=?)",
            ),
            // The gate's own queries keep their indexes.
            (
                "SELECT checks FROM gate_attempt WHERE run_id = 1 AND state IN ('running', 'ready', 'landing') ORDER BY id",
                "gate_attempt_by_run_state (run_id=? AND state=?)",
            ),
            (
                "SELECT checks FROM gate_attempt WHERE run_id = 1 AND dir_clean = 0 AND ended_at <= 100
                 AND state IN ('merged', 'sent_back', 'held', 'superseded') ORDER BY ended_at, id LIMIT 8",
                "gate_attempt_cleanup (run_id=? AND ended_at<?)",
            ),
        ];
        for (sql, want) in cases {
            for (c, which) in &stores {
                let got = plan(c, sql);
                assert!(got.contains(want), "{sql}\nexpected {want} on a {which} store, got:\n{got}");
            }
        }
    }

    type DeskCardCols = (String, Option<String>, String, Option<String>, Option<String>);

    const V10_INDEXES: [&str; 9] = [
        "projects_by_state",
        "users_by_role",
        "project_members_by_user",
        "invitations_by_project",
        "audit_by_at",
        "audit_by_project",
        "audit_by_actor",
        "audit_by_action",
        "sessions_by_user",
    ];

    #[test]
    fn a_version_9_store_migrates_to_v10_keeping_rows_and_seeding_the_owner() {
        let mut c = store_at(9);
        c.execute_batch(
            "INSERT INTO runs (project, started_at, phase) VALUES ('linkshort', 7, 'build');
             INSERT INTO events (at, level, kind, title) VALUES (8, 'warn', 'budget', 'kept');
             INSERT INTO panel_sessions (id_hash, created_at, expires_at, method)
                 VALUES ('cookie-hash', 1000, 9999999999999, 'token');
             INSERT INTO desk_cards (run_id, kind, matter, source, title, created_at, updated_at)
                 VALUES (1, 'decision', 'scope', 'overseer', 'still open?', 10, 10);
             INSERT INTO desk_cards (run_id, kind, matter, source, title, state, answer, answered_at,
                                     created_at, updated_at)
                 VALUES (1, 'decision', 'spend', 'desk', 'answered before', 'answered', 'a', 20, 10, 20);",
        )
        .unwrap();
        migrate(&mut c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);

        let name_indexes = index_names(&c);
        for want in V10_INDEXES {
            assert!(name_indexes.iter().any(|n| n == want), "missing index {want}: {name_indexes:?}");
        }

        // Seeded break-glass owner admin, exactly once.
        let owners: u32 = c.query_row("SELECT COUNT(*) FROM users WHERE id = 'owner'", [], |r| r.get(0)).unwrap();
        assert_eq!(owners, 1);
        let owner = c
            .query_row(
                "SELECT username, display_name, email, global_role, status, is_system FROM users WHERE id = 'owner'",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, bool>(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            owner,
            ("owner".into(), "Owner".into(), None, "admin".into(), "active".into(), true),
            "the built-in owner is active admin and system"
        );
        let passwords: u32 = c.query_row("SELECT COUNT(*) FROM user_passwords", [], |r| r.get(0)).unwrap();
        assert_eq!(passwords, 0, "the owner has no password until one is set");

        // Existing runs get their project registered and the owner is a member.
        let project = c
            .query_row("SELECT id, name, state, archived_at FROM projects WHERE id = 'linkshort'", [], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ))
            })
            .unwrap();
        assert_eq!(project, ("linkshort".into(), "linkshort".into(), "active".into(), None));
        let member: (String, String) = c
            .query_row("SELECT user_id, role FROM project_members WHERE project_id = 'linkshort'", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(member, ("owner".into(), "owner".into()));

        // Existing sessions become the owner's token sessions and keep their timestamps.
        let session = c
            .query_row(
                "SELECT user_id, created_at, expires_at, method, auth_level, last_seen_at, revoked_at,
                        label, request_id, user_agent
                 FROM panel_sessions WHERE id_hash = 'cookie-hash'",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, Option<i64>>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, Option<String>>(8)?,
                        r.get::<_, String>(9)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            session,
            (
                "owner".into(),
                1000,
                9999999999999,
                "token".into(),
                "token".into(),
                0,
                None,
                String::new(),
                None,
                String::new()
            ),
            "an old cookie still resolves as an owner token session with no idle clock yet"
        );

        // Old desk cards keep their state and gain empty attribution defaults.
        let cards: Vec<DeskCardCols> = c
            .prepare(
                "SELECT state, answered_by, answered_by_name, answered_role, answered_via
                 FROM desk_cards ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            cards,
            [("open".into(), None, String::new(), None, None), ("answered".into(), None, String::new(), None, None),]
        );

        // Unrelated rows survive untouched.
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM runs WHERE project = 'linkshort'", [], |r| r.get::<_, u32>(0)).unwrap(),
            1
        );
        assert_eq!(c.query_row("SELECT COUNT(*) FROM events", [], |r| r.get::<_, u32>(0)).unwrap(), 1);
    }

    #[test]
    fn a_fresh_store_seeds_exactly_one_owner_and_the_new_tables() {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c).unwrap();
        migrate(&mut c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM users WHERE id = 'owner'", [], |r| r.get::<_, u32>(0)).unwrap(),
            1
        );
        for table in [
            "projects",
            "users",
            "user_passwords",
            "project_members",
            "invitations",
            "audit_log",
            "gate_attempt",
            "gate_cache",
            "task_claims",
            "gate_batch",
            "gate_batch_entry",
        ] {
            let n: u32 = c
                .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1", [table], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(n, 1, "missing table {table}");
        }
        let origin_cols: u32 = c
            .query_row("SELECT COUNT(*) FROM pragma_table_info('agents') WHERE name = 'origin'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(origin_cols, 1, "agents gains the origin column");
        assert!(index_names(&c).iter().any(|n| n == "agents_by_run_origin"), "the origin index is created");
    }

    #[test]
    fn a_version_12_store_migrates_to_v13_keeping_gate_attempts_and_gaining_the_gate_cache() {
        let mut c = store_at(12);
        c.execute_batch(
            "INSERT INTO runs (project, started_at, phase) VALUES ('linkshort', 7, 'build');
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq)
                 VALUES ('T-001', 1, 'c', 't', 'gate', 1, 1);
             INSERT INTO gate (id, run_id, task_id, entered_at, state, checks, reason)
                 VALUES (9, 1, 'T-001', 5, 'checking', '[]', '');
             INSERT INTO gate_attempt
                 (gate_id, run_id, task_id, attempt_no, slot, checkout_dir, gate_branch, plan_fp, state, created_at)
                 VALUES (9, 1, 'T-001', 0, 0, 'gate-attempts/linkshort/9.0.x', 'gate/T-001.9.0.x', 'fp', 'running', 6);",
        )
        .unwrap();
        // A version 12 store has no gate_cache table yet.
        let before: u32 = c
            .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'gate_cache'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(before, 0);
        migrate(&mut c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        let names = index_names(&c);
        for want in ["gate_cache_by_expiry", "gate_cache_by_run"] {
            assert!(names.iter().any(|n| n == want), "missing index {want}: {names:?}");
        }
        let table: u32 = c
            .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'gate_cache'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(table, 1, "the gate cache table exists");
        let entries: u32 = c.query_row("SELECT COUNT(*) FROM gate_cache", [], |r| r.get(0)).unwrap();
        assert_eq!(entries, 0, "the migration caches nothing");
        let attempt: (i64, String, String) = c
            .query_row("SELECT gate_id, task_id, state FROM gate_attempt WHERE gate_id = 9", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(attempt, (9, "T-001".into(), "running".into()), "old attempts stay untouched");
        let row: (i64, String, String) = c
            .query_row("SELECT id, task_id, state FROM gate WHERE id = 9", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(row, (9, "T-001".into(), "checking".into()));
    }

    #[test]
    fn fresh_store_gate_cache_indexes_serve_the_queries() {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c).unwrap();
        let cases = [
            ("SELECT key FROM gate_cache WHERE expires_at <= 100", "gate_cache_by_expiry"),
            (
                "SELECT key FROM gate_cache WHERE project = 'demo' AND run_id = 1 AND kind = 'check'",
                "gate_cache_by_run",
            ),
        ];
        for (sql, want) in cases {
            let got = plan(&c, sql);
            assert!(got.contains(want), "{sql}\nexpected {want}, got:\n{got}");
        }
    }

    #[test]
    fn a_version_10_store_keeps_its_agents_through_version_11() {
        type AgentV11Row = (String, String, i64, Option<String>, String, u32, u32, String, String);
        let mut c = store_at(10);
        c.execute_batch(
            "INSERT INTO runs (project, started_at, phase) VALUES ('linkshort', 7, 'build');
             INSERT INTO agents (id, run_id, cluster, role, state, updated_at, worker_id, task_id, doing, turns,
                                 session, paused_reason, data)
                 VALUES ('builder-01', 1, 'build', 'builder', 'idle', 11, NULL, NULL, 'coding', 4, 2, '', '{\"k\":1}'),
                        ('builder-02', 1, 'build', 'builder', 'paused', 12, 'w-01', NULL, '', 0, 0, 'owner', '{}');",
        )
        .unwrap();
        migrate(&mut c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        assert!(index_names(&c).iter().any(|n| n == "agents_by_run_origin"), "the origin index exists");
        let rows: Vec<AgentV11Row> = c
            .prepare(
                "SELECT id, state, updated_at, worker_id, doing, turns, session, paused_reason, origin
                 FROM agents ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                (
                    "builder-01".into(),
                    "idle".into(),
                    11,
                    None,
                    "coding".into(),
                    4,
                    2,
                    String::new(),
                    "configured".into()
                ),
                (
                    "builder-02".into(),
                    "paused".into(),
                    12,
                    Some("w-01".into()),
                    String::new(),
                    0,
                    0,
                    "owner".into(),
                    "configured".into()
                ),
            ],
            "old columns are unchanged and pre-existing rows become configured"
        );
    }

    #[test]
    fn a_version_11_store_migrates_to_v12_keeping_gate_rows_and_progress() {
        let mut c = store_at(11);
        c.execute_batch(
            "INSERT INTO runs (project, started_at, phase) VALUES ('linkshort', 7, 'build');
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq)
                 VALUES ('T-001', 1, 'c', 't', 'gate', 1, 1);
             INSERT INTO gate (id, run_id, task_id, entered_at, state, checks, reason)
                 VALUES (9, 1, 'T-001', 5, 'checking', '[]', '');
             INSERT INTO meta (key, value) VALUES ('gate_progress.9', '{\"round\":2,\"failures\":1}');",
        )
        .unwrap();
        migrate(&mut c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        let names = index_names(&c);
        for want in [
            "gate_attempt_by_gate_no",
            "gate_attempt_one_active",
            "gate_attempt_active_slot",
            "gate_attempt_by_run_state",
            "gate_attempt_by_gate",
            "gate_attempt_cleanup",
            "gate_attempt_by_merged",
        ] {
            assert!(names.iter().any(|n| n == want), "missing index {want}: {names:?}");
        }
        let row: (i64, String, String) = c
            .query_row("SELECT id, task_id, state FROM gate WHERE id = 9", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(row, (9, "T-001".into(), "checking".into()), "old gate rows stay untouched");
        let progress: String =
            c.query_row("SELECT value FROM meta WHERE key = 'gate_progress.9'", [], |r| r.get(0)).unwrap();
        assert!(progress.contains("\"round\":2"), "legacy progress stays until the first claim: {progress}");
        let attempts: u32 = c.query_row("SELECT COUNT(*) FROM gate_attempt", [], |r| r.get(0)).unwrap();
        assert_eq!(attempts, 0, "the migration rewrites no legacy row into an attempt");
    }

    #[test]
    fn fresh_store_gate_attempt_indexes_serve_the_queries() {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c).unwrap();
        let cases = [
            (
                "SELECT id FROM gate_attempt WHERE run_id = 1 AND state IN ('running', 'ready', 'landing') ORDER BY id",
                "gate_attempt_by_run_state",
            ),
            ("SELECT id FROM gate_attempt WHERE gate_id = 1 ORDER BY id", "gate_attempt_by_gate"),
            (
                "SELECT id FROM gate_attempt WHERE gate_id = 1 AND state IN ('running', 'ready', 'landing')",
                "gate_attempt_one_active",
            ),
            (
                "SELECT id FROM gate_attempt WHERE run_id = 1 AND slot = 0 AND state IN ('running', 'ready', 'landing')",
                "gate_attempt_active_slot",
            ),
            (
                "SELECT id FROM gate_attempt WHERE run_id = 1 AND state IN ('merged', 'sent_back', 'held', 'superseded')
                 AND dir_clean = 0 AND ended_at IS NOT NULL AND ended_at <= 100 ORDER BY ended_at, id LIMIT 8",
                "gate_attempt_cleanup",
            ),
            (
                "SELECT 1 FROM gate_attempt WHERE run_id = 1 AND merged_sha = 'abc' AND state IN ('landing', 'merged') LIMIT 1",
                "gate_attempt_by_merged",
            ),
            (
                "SELECT id FROM gate_attempt WHERE gate_id = 1 ORDER BY attempt_no DESC",
                "gate_attempt_by_gate_no",
            ),
        ];
        for (sql, want) in cases {
            let got = plan(&c, sql);
            assert!(got.contains(want), "{sql}\nexpected {want}, got:\n{got}");
        }
    }

    #[test]
    fn a_version_8_store_keeps_its_rows_and_gains_the_lookup_indexes() {
        let mut c = store_at(8);
        c.execute_batch(
            "INSERT INTO runs (project, started_at, phase, done_at) VALUES ('linkshort', 7, 'build', 9);
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq)
                 VALUES ('T-001', 1, 'c', 't', 'merged', 1, 1);
             INSERT INTO events (at, level, kind, subject, title)
                 VALUES (8, 'warn', 'budget', 'T-001', 'deepseek spend is past its daily target');
             INSERT INTO notes (run_id, at, agent_id, title, body)
                 VALUES (1, 8, 'builder-01', 'Database layout', 'links live in links.json');
             INSERT INTO desk_cards (run_id, kind, matter, source, title, created_at, updated_at)
                 VALUES (1, 'decision', 'scope', 'overseer', 'Go past M0?', 10, 10);",
        )
        .unwrap();
        assert!(index_names(&c).iter().all(|n| !V9_INDEXES.contains(&n.as_str())));
        migrate(&mut c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        let names = index_names(&c);
        for want in V9_INDEXES {
            assert!(names.iter().any(|n| n == want), "missing index {want}: {names:?}");
        }
        assert_eq!(c.query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get::<_, u32>(0)).unwrap(), 1);
        assert_eq!(c.query_row("SELECT COUNT(*) FROM events", [], |r| r.get::<_, u32>(0)).unwrap(), 1);
        assert_eq!(c.query_row("SELECT COUNT(*) FROM notes", [], |r| r.get::<_, u32>(0)).unwrap(), 1);
        assert_eq!(c.query_row("SELECT COUNT(*) FROM desk_cards", [], |r| r.get::<_, u32>(0)).unwrap(), 1);
        assert_eq!(
            c.query_row("SELECT project, done_at FROM runs", [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .unwrap(),
            ("linkshort".into(), 9)
        );
    }

    #[test]
    fn a_version_13_store_keeps_its_rows_and_gains_the_helper_index_through_v14() {
        let mut c = store_at(13);
        c.execute_batch(
            "INSERT INTO runs (project, started_at, phase) VALUES ('linkshort', 7, 'build');
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq, data)
                 VALUES ('T-001', 1, 'c', 'parent', 'running', 1, 1, '{\"description\":\"p\"}'),
                        ('T-002', 1, 'c', 'helper', 'ready', 2, 2, '{\"parent\":\"T-001\"}');",
        )
        .unwrap();
        assert!(index_names(&c).iter().all(|n| n != "tasks_by_run_parent"));
        migrate(&mut c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        assert!(index_names(&c).iter().any(|n| n == "tasks_by_run_parent"));
        assert_eq!(c.query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get::<_, u32>(0)).unwrap(), 2);
        let helper: (String, String) =
            c.query_row("SELECT id, title FROM tasks WHERE id = 'T-002'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(helper, ("T-002".into(), "helper".into()));
    }

    #[test]
    fn a_version_14_store_migrates_to_v15_keeping_rows_and_gaining_task_claims() {
        let mut c = store_at(14);
        c.execute_batch(
            "INSERT INTO runs (project, started_at, phase) VALUES ('linkshort', 7, 'build');
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq, data)
                 VALUES ('T-001', 1, 'c', 'parent', 'running', 1, 1, '{\"description\":\"p\",\"claims\":2}'),
                        ('T-002', 1, 'c', 'ready', 'ready', 2, 2, '{}');
             INSERT INTO gate (id, run_id, task_id, entered_at, state, checks, reason)
                 VALUES (9, 1, 'T-001', 5, 'checking', '[]', '');",
        )
        .unwrap();
        assert!(index_names(&c).iter().all(|n| n != "task_claims_active" && n != "task_claims_by_run"));
        migrate(&mut c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        let names = index_names(&c);
        for want in ["task_claims_active", "task_claims_by_run"] {
            assert!(names.iter().any(|n| n == want), "missing index {want}: {names:?}");
        }
        let claims: u32 = c.query_row("SELECT COUNT(*) FROM task_claims", [], |r| r.get(0)).unwrap();
        assert_eq!(claims, 0, "the migration writes no claim row");
        let tasks: Vec<(String, String, String)> = c
            .prepare("SELECT id, state, data FROM tasks ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!((tasks[0].0.as_str(), tasks[0].1.as_str()), ("T-001", "running"));
        assert!(tasks[0].2.contains("\"claims\":2"), "old task data stays untouched: {}", tasks[0].2);
        let gate: (i64, String, String) = c
            .query_row("SELECT id, task_id, state FROM gate WHERE id = 9", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(gate, (9, "T-001".into(), "checking".into()));

        // The partial unique index admits only one active claim per task, any number inactive.
        c.execute_batch(
            "INSERT INTO task_claims (task_id, generation, run_id, mode, active, claimed_at)
                 VALUES ('T-001', 1, 1, 'serial', 1, 1);
             INSERT INTO task_claims (task_id, generation, run_id, mode, active, claimed_at)
                 VALUES ('T-001', 2, 1, 'serial', 0, 2);",
        )
        .unwrap();
        assert!(
            c.execute(
                "INSERT INTO task_claims (task_id, generation, run_id, mode, active, claimed_at)
                 VALUES ('T-001', 3, 1, 'serial', 1, 3)",
                []
            )
            .is_err(),
            "one active claim per task is enforced in SQL"
        );
        let plan = plan(&c, "SELECT task_id FROM task_claims WHERE run_id = 1 AND active = 1");
        assert!(plan.contains("task_claims_by_run"), "{plan}");
    }

    #[test]
    fn fresh_store_helper_index_serves_the_queries() {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c).unwrap();
        // A malformed legacy row neither breaks the index nor the queries that use it.
        c.execute_batch(
            "INSERT INTO runs (project, started_at) VALUES ('p', 1);
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq, data)
                 VALUES ('T-001', 1, 'c', 'bad', 'ready', 1, 1, 'not-json');",
        )
        .unwrap();
        let cases = [
            (
                "SELECT id, state FROM tasks
                 WHERE run_id = 1 AND json_valid(data) AND json_extract(data, '$.parent') = 'T-001' ORDER BY seq",
                "tasks_by_run_parent",
            ),
            (
                "SELECT id, state FROM tasks
                 WHERE run_id = 1 AND json_valid(data) AND json_extract(data, '$.parent') = 'T-001'
                   AND state NOT IN ('merged', 'replaced') ORDER BY seq",
                "tasks_by_run_parent",
            ),
            (
                "SELECT COUNT(*) FROM tasks
                 WHERE run_id = 1 AND json_valid(data) AND json_extract(data, '$.parent') IS NOT NULL",
                "tasks_by_run_parent",
            ),
        ];
        for (sql, want) in cases {
            let got = plan(&c, sql);
            assert!(got.contains(want), "{sql}\nexpected {want}, got:\n{got}");
        }
    }

    #[test]
    fn a_version_15_store_migrates_to_v16_keeping_attempts_and_gaining_batches() {
        let mut c = store_at(15);
        c.execute_batch(
            "INSERT INTO runs (project, started_at, phase) VALUES ('linkshort', 7, 'build');
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq)
                 VALUES ('T-001', 1, 'c', 't', 'gate', 1, 1);
             INSERT INTO gate (id, run_id, task_id, entered_at, state, checks, reason, commit_sha)
                 VALUES (9, 1, 'T-001', 5, 'checking', '[]', '', NULL);
             INSERT INTO gate_attempt
                 (gate_id, run_id, task_id, attempt_no, slot, checkout_dir, gate_branch, plan_fp, state, created_at)
                 VALUES (9, 1, 'T-001', 0, 0, 'gate-attempts/linkshort/9.0.x', 'gate/T-001.9.0.x', 'fp', 'ready', 6);",
        )
        .unwrap();
        assert!(index_names(&c).iter().all(|n| !n.starts_with("gate_batch")));
        let before: u32 = c
            .query_row("SELECT COUNT(*) FROM pragma_table_info('gate_attempt') WHERE name = 'batch_blocked'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(before, 0, "a v15 store has no batch_blocked column");
        migrate(&mut c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);

        let names = index_names(&c);
        for want in [
            "gate_batch_active",
            "gate_batch_by_run",
            "gate_batch_by_head",
            "gate_batch_cleanup",
            "gate_batch_entry_by_attempt",
            "gate_batch_entry_by_rank",
        ] {
            assert!(names.iter().any(|n| n == want), "missing index {want}: {names:?}");
        }
        let cols: u32 = c
            .query_row("SELECT COUNT(*) FROM pragma_table_info('gate_attempt') WHERE name = 'batch_blocked'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(cols, 1, "gate_attempt gains batch_blocked");
        let gate_cols: u32 = c
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('gate') WHERE name IN ('checks_commit_sha', 'checks_tree_sha')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(gate_cols, 2, "gate rows record the tree their checks covered");

        // Old rows are kept with the safe defaults.
        let attempt: (String, bool) = c
            .query_row("SELECT state, batch_blocked FROM gate_attempt WHERE gate_id = 9", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(attempt, ("ready".into(), false), "old attempts stay untouched and unblocked");
        let gate: (String, Option<String>, Option<String>) = c
            .query_row("SELECT state, checks_commit_sha, checks_tree_sha FROM gate WHERE id = 9", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(gate, ("checking".into(), None, None));
        assert_eq!(c.query_row("SELECT COUNT(*) FROM gate_batch", [], |r| r.get::<_, u32>(0)).unwrap(), 0);

        // Several batches are checked at once on the same main.
        for dir in ["gate-batches/linkshort/1.x", "gate-batches/linkshort/2.x"] {
            c.execute(
                "INSERT INTO gate_batch (run_id, state, base_sha, plan_fp, checkout_dir, branch, created_at)
                 VALUES (1, 'checking', 'base', 'fp', ?1, '', 1)",
                [dir],
            )
            .unwrap();
        }
    }

    #[test]
    fn fresh_store_gate_batch_indexes_serve_the_queries() {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c).unwrap();
        let cases = [
            (
                "SELECT id FROM gate_batch WHERE run_id = 1 AND state IN ('constructing', 'checking', 'ready', 'landing')",
                "gate_batch_active",
            ),
            ("SELECT id FROM gate_batch WHERE run_id = 1 ORDER BY id LIMIT 1", "gate_batch_by_run"),
            ("SELECT id FROM gate_batch WHERE run_id = 1 AND head_sha = 'abc'", "gate_batch_by_head"),
            (
                "SELECT id FROM gate_batch WHERE run_id = 1 AND state IN ('merged', 'failed', 'superseded')
                 AND dir_clean = 0 AND ended_at <= 100 ORDER BY ended_at, id LIMIT 8",
                "gate_batch_cleanup",
            ),
            ("SELECT batch_id FROM gate_batch_entry WHERE attempt_id = 1", "gate_batch_entry_by_attempt"),
            ("SELECT batch_id FROM gate_batch_entry WHERE batch_id = 1 ORDER BY rank", "gate_batch_entry_by_rank"),
        ];
        for (sql, want) in cases {
            let got = plan(&c, sql);
            assert!(got.contains(want), "{sql}\nexpected {want}, got:\n{got}");
        }
    }

    #[test]
    fn the_day_per_project_that_was_one_value_becomes_rows() {
        let days = [
            (
                r#"{"day":"2026-12-23","rows":[{"project":"shop","provider":"p","requests":2,"input":200,"output":20,"cached":120}]}"#,
                1,
            ),
            (r#"{"day":"2026-12-23","rows":[]}"#, 0),
            (r#"{"day":"2026-12-23","rows":[{"project":"shop"}]}"#, 0),
            ("{", 0),
        ];
        for (kept, rows) in days {
            let mut c = store_at(18);
            c.execute("INSERT INTO meta (key, value) VALUES ('usage.projects_today', ?1)", [kept]).unwrap();
            migrate(&mut c).unwrap();
            let count = |sql: &str| c.query_row(sql, [], |r| r.get::<_, u32>(0)).unwrap();
            assert_eq!(count("SELECT COUNT(*) FROM usage_by_project"), rows, "{kept}");
            let whole =
                "SELECT COUNT(*) FROM usage_by_project WHERE day = '2026-12-23' AND provider = 'p' AND model = ''
                         AND project = 'shop' AND (requests, input, output, cached) = (2, 200, 20, 120)";
            assert_eq!(count(whole), rows, "{kept}");
            assert_eq!(count("SELECT COUNT(*) FROM meta WHERE key = 'usage.projects_today'"), 0);
        }
    }

    fn runs_of_events(c: &Connection) -> Vec<(String, Option<i64>)> {
        let mut st = c.prepare("SELECT title, run_id FROM events ORDER BY id").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
    }

    fn event_at(c: &Connection, at: i64, kind: &str, subject: &str, title: &str) {
        c.execute(
            "INSERT INTO events (at, level, kind, subject, title) VALUES (?1, 'warn', ?2, ?3, ?4)",
            rusqlite::params![at, kind, subject, title],
        )
        .unwrap();
    }

    #[test]
    fn a_version_18_store_keeps_everything_and_its_events_find_their_run() {
        let mut c = store_at(18);
        c.execute_batch(
            "INSERT INTO workers (id, seq, name, cert_fingerprint, token_id, enrolled_at)
                 VALUES ('w-01', 1, 'n', 'f', 't', 1);
             INSERT INTO projects (id, name, created_at, updated_at) VALUES ('linkshort', 'L', 1, 1);
             -- `looked` never had work: the inline project of a controller that ran another.
             INSERT INTO runs (project, started_at) VALUES ('linkshort', 10), ('looked', 15), ('linkshort', 20);
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq)
                 VALUES ('T-001', 1, 'c', 't', 'merged', 1, 1), ('T-002', 3, 'c', 't', 'ready', 2, 2);
             INSERT INTO agents (id, run_id, cluster, role, state, updated_at)
                 VALUES ('builder-01', 3, 'c', 'builder', 'idle', 1), ('overseer', 3, 'center', 'overseer', 'idle', 1);
             INSERT INTO desk_cards (id, run_id, kind, matter, source, title, created_at, updated_at)
                 VALUES (4, 1, 'status', 'spend', 'desk', 't', 1, 1);
             INSERT INTO execs (id, worker_id, tool, input, timeout_secs, state, requested_by, created_at)
                 VALUES ('x.1', 'w-01', 'read', '{}', 1, 'done', 'builder-01', 21);",
        )
        .unwrap();
        for (at, kind, subject, title) in [
            (5, "task", "builder-01", "before any run"),
            (12, "task", "T-002", "a task's, whenever it was"),
            (12, "watch", "builder-01", "an agent's, in the run open then"),
            (22, "watch", "builder-01", "an agent's, in the next"),
            (22, "desk", "D-4", "a card's"),
            (22, "run", "linkshort", "the project's"),
            (22, "exec", "w-01", "a call that names its worker"),
            (22, "exec", "builder-01", "an agent's call"),
            (22, "worker", "w-01", "a worker's"),
            (22, "controller", "controller", "the controller's"),
            (22, "something", "else", "of a kind nobody knows"),
        ] {
            event_at(&c, at, kind, subject, title);
        }
        migrate(&mut c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        assert_eq!(
            runs_of_events(&c),
            [
                ("before any run", None),
                ("a task's, whenever it was", Some(3)),
                ("an agent's, in the run open then", Some(1)),
                ("an agent's, in the next", Some(3)),
                ("a card's", Some(1)),
                ("the project's", Some(3)),
                ("a call that names its worker", Some(3)),
                ("an agent's call", Some(3)),
                ("a worker's", None),
                ("the controller's", None),
                ("of a kind nobody knows", None),
            ]
            .map(|(title, run)| (title.to_owned(), run))
        );
        let agents: Vec<String> = c
            .prepare("SELECT id FROM agents ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(agents, ["builder-01", "overseer"]);
        let project: (String, Option<String>, bool) = c
            .query_row("SELECT id, agent_prefix, wanted FROM projects", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap();
        assert_eq!(project, ("linkshort".into(), None, false));
        let exec: (String, Option<i64>) =
            c.query_row("SELECT id, run_id FROM execs", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(exec, ("x.1".into(), None));
    }

    /// Agents went from one project to the next, so what names only an agent is not certain where
    /// two projects worked.
    #[test]
    fn events_of_two_projects_find_their_run_only_where_it_is_certain() {
        let mut c = store_at(18);
        c.execute_batch(
            "INSERT INTO runs (project, started_at) VALUES ('one', 10), ('two', 20);
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq)
                 VALUES ('T-001', 1, 'c', 't', 'merged', 1, 1), ('T-002', 2, 'c', 't', 'ready', 2, 2);",
        )
        .unwrap();
        event_at(&c, 30, "gate", "T-001", "a task's");
        event_at(&c, 30, "watch", "builder-01", "an agent's");
        event_at(&c, 30, "run", "two", "a project's");
        // By then nothing was heard of `two` for days, and `one` works on.
        let later = 3 * 86_400_000;
        event_at(&c, later, "gate", "T-001", "a task's, later");
        event_at(&c, later - 5, "watch", "builder-01", "an agent's, later");
        migrate(&mut c).unwrap();
        assert_eq!(
            runs_of_events(&c),
            [
                ("a task's", Some(1)),
                ("an agent's", None),
                ("a project's", Some(2)),
                ("a task's, later", Some(1)),
                ("an agent's, later", Some(1)),
            ]
            .map(|(title, run)| (title.to_owned(), run))
        );
    }

    /// One run's events and calls are read and counted without going through another's.
    #[test]
    fn a_runs_events_and_calls_come_from_an_index() {
        let mut fresh = Connection::open_in_memory().unwrap();
        migrate(&mut fresh).unwrap();
        let stores = [(fresh, "fresh"), (with_statistics(60), "young"), (with_statistics(3_000), "grown")];
        let cases = [
            (
                "SELECT id FROM events INDEXED BY events_by_run WHERE run_id IS NULL AND TRUE ORDER BY id DESC LIMIT 5",
                "events_by_run (run_id=?)",
            ),
            (
                "SELECT id FROM events INDEXED BY events_notable_by_run WHERE run_id = 1 AND level <> 'info'
                 AND kind <> 'task' ORDER BY id DESC LIMIT 5",
                "events_notable_by_run (run_id=?)",
            ),
            (
                "SELECT level, COUNT(*) FROM events WHERE kind = 'watch' AND at >= 1 AND (run_id = 1 OR run_id IS NULL)
                 GROUP BY level ORDER BY level",
                "COVERING INDEX events_by_kind_at (kind=? AND at>?)",
            ),
            (
                "SELECT COUNT(*) FROM execs WHERE created_at >= 1 AND (run_id = 1 OR run_id IS NULL)",
                "COVERING INDEX execs_by_run (",
            ),
            (
                "SELECT id, output FROM execs INDEXED BY execs_by_created WHERE TRUE AND (run_id = 1 OR run_id IS NULL)
                 ORDER BY created_at DESC, rowid DESC LIMIT 5",
                "USING INDEX execs_by_created",
            ),
        ];
        for (sql, want) in cases {
            for (c, which) in &stores {
                let got = plan(c, sql);
                assert!(got.contains(want), "{sql}\nexpected {want} on a {which} store, got:\n{got}");
                assert!(!got.contains("TEMP B-TREE FOR ORDER BY") || sql.contains("GROUP"), "{sql}\n{got}");
            }
        }
    }
}
