//! The shapes of the pages, as `panel/src/schema.ts` has them.

use crate::schema::{S, arr, null, obj, opt};

fn model_ref() -> S {
    null(obj(&[("provider", S::Str), ("model", S::Str)]))
}

pub(super) fn token_row() -> S {
    obj(&[
        ("id", S::Str),
        ("label", S::Str),
        ("created_at", S::Num),
        ("expires_at", S::Num),
        ("max_uses", S::Num),
        ("uses", S::Num),
        ("revoked", S::Bool),
    ])
}

fn capabilities() -> S {
    obj(&[
        ("os", S::Str),
        ("arch", S::Str),
        ("hostname", S::Str),
        ("cpus", S::Num),
        ("memory_mb", S::Num),
        ("disk_free_mb", S::Num),
        ("isolation", S::OneOf(&["host", "vm", "container"])),
        ("tools", arr(S::Str)),
        ("labels", arr(S::Str)),
        ("slots", S::Num),
        ("sandbox", opt(obj(&[("ready", S::Bool), ("image", S::Str), ("docker", S::Str), ("problem", opt(S::Str))]))),
        (
            "build",
            opt(obj(&[
                ("version", S::Str),
                ("commit", S::Str),
                ("build", S::Num),
                ("target", S::Str),
                ("updates", S::Bool),
            ])),
        ),
    ])
}

fn load() -> S {
    obj(&[("running", opt(S::Num)), ("load_avg_1m", opt(S::Num)), ("memory_used_mb", opt(S::Num))])
}

pub(super) fn workers_schema() -> S {
    obj(&[
        (
            "enrolled",
            arr(obj(&[
                ("id", S::Str),
                ("name", S::Str),
                ("cert_fingerprint", S::Str),
                ("token_id", S::Str),
                ("enrolled_at", S::Num),
                ("last_seen_at", null(S::Num)),
                ("state", S::OneOf(&["online", "offline", "draining", "drained"])),
                ("address", null(S::Str)),
                ("capabilities", capabilities()),
                ("load", load()),
                ("revoked", S::Bool),
                ("draining", S::Bool),
            ])),
        ),
        (
            "live",
            arr(obj(&[
                ("id", S::Str),
                ("name", S::Str),
                ("address", S::Str),
                ("connected_secs", S::Num),
                ("last_heartbeat_secs", S::Num),
                ("draining", S::Bool),
                ("capabilities", capabilities()),
                ("load", load()),
            ])),
        ),
    ])
}

pub(super) fn fleet_schema() -> S {
    obj(&[("workers", workers_schema()), ("tokens", arr(token_row())), ("updates", updates_schema())])
}

fn updates_schema() -> S {
    let release = obj(&[
        ("version", S::Str),
        ("commit", S::Str),
        ("build", S::Num),
        ("target", S::Str),
        ("sha256", S::Str),
        ("size", S::Num),
    ]);
    let worker = obj(&[
        ("id", S::Str),
        ("state", S::OneOf(&["waiting", "updating", "done", "failed", "skipped"])),
        ("text", S::Str),
    ]);
    let rollout = obj(&[
        ("id", S::Str),
        ("state", S::OneOf(&["running", "stopping", "done", "stopped", "failed"])),
        ("version", S::Str),
        ("commit", S::Str),
        ("build", S::Num),
        ("sha256", S::Str),
        ("started_at", S::Num),
        ("ended_at", null(S::Num)),
        ("workers", arr(worker)),
    ]);
    obj(&[("key", S::Bool), ("releases", arr(release)), ("rollout", null(rollout))])
}

pub(super) fn providers_schema() -> S {
    let limiter = obj(&[
        ("provider", S::Str),
        ("in_use", S::Num),
        ("in_use_control", S::Num),
        ("max_concurrency", S::Num),
        ("reserve_for_control", S::Num),
        ("queued_control", S::Num),
        ("queued_bulk", S::Num),
        ("rps", S::Num),
        ("max_rps", S::Num),
        ("tpm_available", S::Num),
        ("max_tpm", S::Num),
        ("paused_ms", S::Num),
        ("requests", S::Num),
        ("rate_limited", S::Num),
        ("tokens_used", S::Num),
        ("bound", null(S::OneOf(&["concurrency", "request_rate", "tokens", "paused"]))),
        ("last_cut", null(obj(&[("from_rps", S::Num), ("to_rps", S::Num), ("secs_ago", S::Num)]))),
    ]);
    let pool = obj(&[
        ("in_use", S::Num),
        ("total", S::Num),
        ("waiting", obj(&[("control", S::Num), ("path", S::Num), ("normal", S::Num), ("improve", S::Num)])),
        ("longest_wait_ms", S::Num),
    ]);
    obj(&[
        (
            "accounts",
            arr(obj(&[
                ("id", S::Str),
                ("providers", arr(S::Str)),
                ("burst", S::Num),
                ("limiter", null(limiter)),
                ("pool", null(pool)),
                (
                    "history",
                    arr(obj(&[("at", S::Num), ("rps", S::Num), ("used_rps", S::Num), ("rate_limited", S::Num)])),
                ),
                (
                    "shares",
                    opt(arr(obj(&[("project", S::Str), ("weight", S::Num), ("in_use", S::Num), ("waiting", S::Num)]))),
                ),
            ])),
        ),
        (
            "providers",
            arr(obj(&[
                ("id", S::Str),
                ("account", S::Str),
                ("host", S::Str),
                ("api_key_env", null(S::Str)),
                ("ready", S::Bool),
                ("lane", S::OneOf(&["control", "bulk"])),
                ("model", S::Str),
                ("fast_model", null(S::Str)),
                ("context_window", S::Num),
                ("max_tokens", S::Num),
                ("breaker", null(obj(&[("provider", S::Str), ("open", S::Bool), ("turns", S::Num), ("bad", S::Num)]))),
            ])),
        ),
        (
            "roles",
            arr(obj(&[
                ("role", S::OneOf(&["overseer", "desk", "master", "watchdog", "worker"])),
                ("main", model_ref()),
                ("fallback", model_ref()),
                ("rescue", model_ref()),
                ("state", S::OneOf(&["ok", "moved", "over_budget", "not_configured"])),
            ])),
        ),
        (
            "spend",
            arr(obj(&[
                ("provider", S::Str),
                ("day", S::Str),
                ("dollars", S::Num),
                ("target", S::Num),
                ("cap", S::Num),
                ("balance", null(S::Num)),
                ("balance_shared", opt(S::Bool)),
                ("balance_floor", opt(S::Num)),
                ("balance_checked_at", null(S::Num)),
                ("state", S::OneOf(&["normal", "warn", "capped"])),
            ])),
        ),
        (
            "bad_turns",
            obj(&[
                ("today", S::Num),
                ("kinds", arr(obj(&[("label", S::Str), ("n", S::Num)]))),
                ("fixed", S::Num),
                ("parked", S::Num),
            ]),
        ),
        ("ladder", obj(&[("max_retries", S::Num), ("filter_streak", S::Num)])),
        (
            "breaker",
            obj(&[("window_secs", S::Num), ("threshold", S::Num), ("min_turns", S::Num), ("probe_every_secs", S::Num)]),
        ),
        (
            "oversight",
            obj(&[
                ("rules", obj(&[("stall_mins", S::Num), ("repeats", S::Num)])),
                ("lenses", arr(S::Str)),
                ("votes_to_pause", S::Num),
                ("review_every_mins", S::Num),
                ("today", obj(&[("flags", S::Num), ("pauses", S::Num)])),
            ]),
        ),
        ("usage_by_role", opt(arr(usage_schema("role")))),
        ("usage_by_project", opt(arr(usage_schema("project")))),
    ])
}

/// `run::usage::RoleUsage` and `ProjectUsage`: optional in the answers that carry them, which the
/// panel does not show yet.
fn usage_schema(whose: &'static str) -> S {
    obj(&[
        (whose, S::Str),
        ("requests", S::Num),
        ("input", S::Num),
        ("cached", S::Num),
        ("output", S::Num),
        ("dollars", null(S::Num)),
    ])
}

pub(super) fn network_schema() -> S {
    obj(&[
        ("enforced", S::Bool),
        (
            "profiles",
            arr(obj(&[
                ("name", S::Str),
                ("kind", S::OneOf(&["direct", "allowlist", "offline"])),
                ("description", S::Str),
                ("hosts", arr(S::Str)),
                ("clusters", arr(S::Str)),
                ("agents", S::Num),
                ("blocked_hour", null(S::Num)),
            ])),
        ),
        ("clusters", arr(obj(&[("id", S::Str), ("name", S::Str), ("agents", S::Num), ("profile", S::Str)]))),
        (
            "blocked",
            arr(obj(&[
                ("id", S::Str),
                ("at", S::Num),
                ("agent", S::Str),
                ("profile", S::Str),
                ("host", S::Str),
                ("port", S::Num),
            ])),
        ),
        ("always_blocked", arr(S::Str)),
    ])
}

pub(super) fn improve_schema() -> S {
    obj(&[(
        "playbooks",
        arr(obj(&[
            ("name", S::Str),
            ("live", S::Str),
            ("clusters", arr(S::Str)),
            ("versions", arr(obj(&[("hash", S::Str), ("at", S::Num), ("tokens", S::Num), ("note", S::Str)]))),
        ])),
    )])
}

pub(super) fn playbook_text_schema() -> S {
    obj(&[("name", S::Str), ("hash", S::Str), ("text", S::Str)])
}

fn went() -> S {
    obj(&[("tasks", S::Num), ("opened", S::Num), ("landed", S::Num), ("sent_back", S::Num), ("last_at", null(S::Num))])
}

fn skill_schema() -> S {
    obj(&[
        ("name", S::Str),
        ("about", S::Str),
        ("own", S::Bool),
        ("comes", S::OneOf(&["pages", "programs", "research", "files", "asked"])),
        ("patterns", arr(S::Str)),
        ("version", S::Str),
        ("parts", arr(S::Str)),
        ("went", went()),
    ])
}

pub(super) fn skills_schema() -> S {
    obj(&[("at", S::Num), ("projects", S::Num), ("skills", arr(skill_schema()))])
}

pub(super) fn skill_detail_schema() -> S {
    obj(&[
        ("skill", skill_schema()),
        ("text", S::Str),
        ("parts", arr(obj(&[("name", S::Str), ("text", S::Str)]))),
        ("versions", arr(obj(&[("version", S::Str), ("went", went())]))),
        (
            "recent",
            arr(obj(&[
                ("project", S::Str),
                ("id", S::Str),
                ("title", S::Str),
                ("state", S::Str),
                ("at", S::Num),
                ("opened", S::Bool),
                ("sent_back", S::Bool),
            ])),
        ),
    ])
}

pub(super) fn settings_schema() -> S {
    obj(&[
        (
            "run",
            obj(&[
                ("project", S::Str),
                ("goal", S::Str),
                ("done_test", null(S::Str)),
                ("checks", arr(obj(&[("name", S::Str), ("command", S::Str), ("timeout_secs", S::Num)]))),
            ]),
        ),
        (
            "budget",
            arr(obj(&[
                ("provider", S::Str),
                ("day", S::Str),
                ("dollars", S::Num),
                ("target", S::Num),
                ("cap", S::Num),
                ("balance", null(S::Num)),
                ("balance_shared", opt(S::Bool)),
                ("balance_floor", opt(S::Num)),
                ("state", S::OneOf(&["normal", "warn", "capped"])),
            ])),
        ),
        (
            "roles",
            arr(obj(&[
                ("role", S::OneOf(&["overseer", "desk", "master", "watchdog", "worker"])),
                ("main", model_ref()),
                ("fallback", model_ref()),
                ("rescue", model_ref()),
            ])),
        ),
        (
            "search",
            obj(&[
                ("first_host", S::Str),
                ("first_api_key_env", null(S::Str)),
                ("first_api_key_set", S::Bool),
                ("searxng_host", S::Str),
                ("searxng_api_key_env", null(S::Str)),
                ("searxng_api_key_set", S::Bool),
                ("brave_configured", S::Bool),
            ]),
        ),
        ("tokens", arr(token_row())),
    ])
}

/// `Overview.mesh` (the Cortex mesh's `MESH_SCHEMA`).
pub(super) fn mesh_schema() -> S {
    let handoff = obj(&[
        ("seq", S::Num),
        ("kind", S::OneOf(&["dispatch", "tool", "result", "finish", "escalate", "review"])),
        ("agent", null(S::Str)),
        ("master", null(S::Num)),
        ("worker", null(S::Str)),
        ("at", S::Num),
    ]);
    obj(&[
        (
            "agents",
            arr(obj(&[
                ("id", S::Str),
                ("cluster_id", S::Str),
                ("state", S::OneOf(&["thinking", "tool", "queued", "paused", "idle", "stopped"])),
                ("worker", null(S::Str)),
                ("task", null(S::Str)),
                ("reason", opt(S::Str)),
            ])),
        ),
        ("workers", arr(S::Str)),
        ("handoffs", opt(arr(handoff))),
    ])
}
