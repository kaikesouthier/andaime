//! The first ten steps of the schema. A step that was released never changes.

pub(super) const V1: &str = r"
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
pub(super) const V2: &str = r"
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
pub(super) const V3: &str = r"
ALTER TABLE workers ADD COLUMN draining INTEGER NOT NULL DEFAULT 0;
UPDATE workers SET draining = 1 WHERE state IN ('draining', 'drained');
";

/// Agent sandboxes: the sandbox each exec runs in, and the requests agents' network profiles
/// refused.
pub(super) const V4: &str = r"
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
pub(super) const V5: &str = r"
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
pub(super) const V6: &str = r"
ALTER TABLE workers ADD COLUMN next_fingerprint TEXT;
ALTER TABLE workers ADD COLUMN renewed_at INTEGER;
CREATE UNIQUE INDEX workers_by_next_fingerprint ON workers (next_fingerprint) WHERE next_fingerprint IS NOT NULL;
";

/// A run's end. It touches only `runs`, so it does not depend on any step after V4.
pub(super) const V7: &str = r"
-- Set once, when the run is done: its done-test passed on main with no task open, or the
-- overseer finished a run that has no done-test. A done run stays its project's current run.
ALTER TABLE runs ADD COLUMN done_at INTEGER;
ALTER TABLE runs ADD COLUMN done_commit TEXT;
ALTER TABLE runs ADD COLUMN done_summary TEXT;
";

/// The owner's desk: cards that put what needs the owner in a few words, and the questions the
/// overseer asks the owner. A new table, so it depends on no step after V2.
pub(super) const V8: &str = r"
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
pub(super) const V9: &str = r"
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
pub(super) const V10: &str = r#"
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

#[cfg(test)]
#[path = "early_tests.rs"]
mod tests;
