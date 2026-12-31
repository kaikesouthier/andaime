//! The steps of the schema from the eleventh on. A step that was released never changes.

pub(super) const V11: &str = r"
-- Dynamic pool extras. `origin` says who may retire a row: `configured` (the configured
-- floor, control agents and every row from before this version), `extra` (created or
-- re-activated by the dynamic pool) or `owner` (added from the panel). Only `extra` rows are
-- ever retired; rows are never deleted, since sessions, checkpoints and exec ids depend on them.
ALTER TABLE agents ADD COLUMN origin TEXT NOT NULL DEFAULT 'configured';
CREATE INDEX agents_by_run_origin ON agents (run_id, origin, cluster);
";

pub(super) const V12: &str = r"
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

pub(super) const V13: &str = r"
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

pub(super) const V14: &str = r"
-- W5: helper lookups: children of a parent, open children, and the per-run helper count.
-- Partial on `json_valid(data)` so a legacy/test row with malformed JSON can never break the
-- migration; helper queries include the same predicate so SQLite uses this index.
CREATE INDEX IF NOT EXISTS tasks_by_run_parent
    ON tasks (run_id, json_extract(data, '$.parent'), seq)
    WHERE json_valid(data);
";

pub(super) const V15: &str = r"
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

pub(super) const V16: &str = r"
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
pub(super) const V17: &str = r"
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

pub(super) const V18: &str = r"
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
pub(super) const V19: &str = r"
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
pub(super) const V20: &str = r"
DROP INDEX gate_batch_one_active;
CREATE UNIQUE INDEX gate_batch_one_on_a_base ON gate_batch (run_id, base_sha)
    WHERE state IN ('constructing', 'checking', 'ready', 'landing');
";

/// Batches of the gate are checked beside one another, all on main as it is. What passed and lost main
/// to another one is carried over to the new main.
pub(super) const V21: &str = r"
DROP INDEX gate_batch_one_on_a_base;
CREATE INDEX gate_batch_active ON gate_batch (run_id, id)
    WHERE state IN ('constructing', 'checking', 'ready', 'landing');
";

/// What every page and every pass of the prover asks: which proofs were taken away, and the last run
/// of each outcome on main. Both tables are small, so the indexes are there in a moment; without
/// them each answer read all proofs and all runs the project ever had.
pub(super) const V22: &str = r"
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
pub(super) const V23: &str = r"
CREATE INDEX execs_looks_by ON execs (requested_by, created_at, cwd) WHERE tool = 'look' AND state = 'done';
";

/// Projects deleted for good. The row says what is still to clear, and keeps what is never given out
/// again: the names of the project's agents and the numbers of its tasks.
pub(super) const V24: &str = r"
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

/// Tokens per key and billing account of a provider: which key spent what `usage_daily` counts.
/// A provider without explicit keys has an empty key and account; a budget reads those through
/// the provider's account as before.
pub(super) const V25: &str = r"
CREATE TABLE usage_by_key (
    day      TEXT NOT NULL,
    provider TEXT NOT NULL,
    key      TEXT NOT NULL,
    account  TEXT NOT NULL,
    model    TEXT NOT NULL,
    role     TEXT NOT NULL,
    project  TEXT NOT NULL DEFAULT '',
    requests INTEGER NOT NULL DEFAULT 0,
    input    INTEGER NOT NULL DEFAULT 0,
    output   INTEGER NOT NULL DEFAULT 0,
    cached   INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day, provider, key, account, model, role, project)
) WITHOUT ROWID;
CREATE INDEX usage_by_key_by_account ON usage_by_key (day, account, provider, key);
INSERT INTO usage_by_key (day, provider, key, account, model, role, project, requests, input, output, cached)
    SELECT day, provider, '', '', model, 'unattributed', '', requests, input, output, cached FROM usage_daily;
";

#[cfg(test)]
#[path = "later_tests.rs"]
mod tests;
