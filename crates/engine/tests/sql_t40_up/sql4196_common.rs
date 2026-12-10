//! 作り直した名前への参照（暗黙 Tx・COPY・EXPLAIN・`search_path`・portal）の検証で共有する部品（SQL-80 のポインタ、
//! Issue #4196）。比較対象の世界は、同じ DDL を autocommit で先に確定させ、DDL を積まない Tx で同じ文を流す世界。

use std::sync::Arc;

use engine::core::{EngineCore, ParsedSql, PreparedSql};
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;

use crate::sql3737_common::{brief, copy_in, probe_auto};
use crate::sql3737_txn_update_delete_triggers::{
    auto, ctx, ddl_session, ddl_session_for, new_core, tx,
};
use crate::temp_db::CleanupGuard;

/// 作り直しの 1 種類。`probe` は作り直した後の状態、`old_probe` は旧定義のままのときの状態を読む。
pub(crate) struct Kind {
    pub(crate) name: &'static str,
    pub(crate) setup: &'static [&'static str],
    pub(crate) ddl: &'static [&'static str],
    pub(crate) probe: &'static str,
    pub(crate) old_probe: &'static str,
}

pub(crate) const TABLE: Kind = Kind {
    name: "table",
    setup: &[
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
        "INSERT INTO t (id, v) VALUES (1, 10)",
    ],
    ddl: &[
        "DROP TABLE t",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, w TEXT DEFAULT 'd', CHECK (id > 0), UNIQUE (w))",
    ],
    probe: "SELECT id, w FROM t ORDER BY id",
    old_probe: "SELECT id, v FROM t ORDER BY id",
};

pub(crate) const VIEW: Kind = Kind {
    name: "view",
    setup: &[
        "CREATE TABLE b (id INTEGER PRIMARY KEY, x INTEGER)",
        "INSERT INTO b (id, x) VALUES (1, 5)",
        "CREATE VIEW vw AS SELECT id FROM b",
    ],
    ddl: &["DROP VIEW vw", "CREATE VIEW vw AS SELECT x FROM b"],
    probe: "SELECT x FROM vw ORDER BY x",
    old_probe: "SELECT id FROM vw ORDER BY id",
};

pub(crate) const SEQ: Kind = Kind {
    name: "sequence",
    setup: &[
        "CREATE TABLE p (id INTEGER PRIMARY KEY, n BIGINT)",
        "CREATE SEQUENCE sq START 5",
    ],
    ddl: &["DROP SEQUENCE sq", "CREATE SEQUENCE sq START 100"],
    probe: "SELECT id, n FROM p ORDER BY id",
    old_probe: "SELECT id, n FROM p ORDER BY id",
};

pub(crate) const INDEX: Kind = Kind {
    name: "index",
    setup: &[
        "CREATE TABLE b (id INTEGER PRIMARY KEY, x INTEGER)",
        "INSERT INTO b (id, x) VALUES (1, 5)",
        "CREATE VIEW vw AS SELECT id FROM b",
    ],
    ddl: &["DROP VIEW vw", "CREATE INDEX vw ON b (x)"],
    probe: "SELECT id, x FROM b ORDER BY id",
    old_probe: "SELECT id FROM vw ORDER BY id",
};

/// 入口。暗黙 Tx は複数文メッセージ、明示 Tx は `BEGIN` ... `COMMIT`。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Entry {
    Explicit,
    Implicit,
}

/// `setup`（と `committed` なら `ddl`）を autocommit で流した世界。`others` なら bob・carol にも同じ名前の
/// オブジェクト・同じキーの行・同じ名前の SCHEMA `s` を持たせる（作り直しはしない）。
pub(crate) fn world(
    label: &str,
    kind: &Kind,
    committed: bool,
    others: bool,
) -> (EngineCore, CleanupGuard) {
    let (core, guard) = new_core(label);
    let mut s = ddl_session();
    for q in kind.setup {
        auto(&core, "alice", &mut s, q);
    }
    if others {
        // 表・ビュー・SEQUENCE の定義は共有で、行は主体ごとに閉じる。SCHEMA `s` は主体ごと。
        for tenant in OTHERS {
            let mut o = ddl_session_for(tenant);
            for q in [
                "CREATE SCHEMA s",
                "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
                "INSERT INTO s.t (id, body) VALUES (1, 'x')",
            ] {
                auto(&core, tenant, &mut o, q);
            }
            for q in kind
                .setup
                .iter()
                .filter(|q| q.starts_with("INSERT INTO ") && !q.contains("s.t"))
            {
                auto(&core, tenant, &mut o, q);
            }
        }
    }
    if committed {
        for q in kind.ddl {
            auto(&core, "alice", &mut s, q);
        }
    }
    (core, guard)
}

pub(crate) const OTHERS: [&str; 2] = ["bob", "carol"];

/// 他テナントの確定済みの状態（旧定義・作り直し後の定義それぞれの読み取りと `s.t`）。
pub(crate) fn others_snapshot(core: &EngineCore, kind: &Kind) -> Vec<String> {
    OTHERS
        .iter()
        .flat_map(|t| {
            [
                kind.old_probe,
                kind.probe,
                "SELECT id, body FROM s.t ORDER BY id",
            ]
            .map(|q| format!("{t}: {}", probe_auto(core, t, q)))
        })
        .collect()
}

/// 拡張クエリの Parse（txn 対応。wire と同じ呼び出し順）。
pub(crate) fn parse<'a>(
    core: &'a EngineCore,
    session: &SessionState,
    txn: &SessionTransaction<'a>,
    sql: &str,
) -> Result<Arc<PreparedSql>, SqlSurfaceError> {
    core.parse_sql_prepared_with_declared_in_txn(session, txn, sql, &[])
        .map(Arc::new)
}

/// portal に相当する `(準備済み文, 束縛済みの文)`。
pub(crate) type Portal = (Arc<PreparedSql>, ParsedSql);

/// Bind（`refresh_prepared_in_txn` → `bind_refreshed_in_txn` → `describe_parsed_in_txn`）。
pub(crate) fn bind<'a>(
    core: &'a EngineCore,
    session: &SessionState,
    txn: &SessionTransaction<'a>,
    prepared: &Arc<PreparedSql>,
    values: &[Option<Vec<u8>>],
) -> Result<Portal, SqlSurfaceError> {
    let refreshed = core.refresh_prepared_in_txn(session, txn, prepared)?;
    let parsed = core.bind_refreshed_in_txn(session, txn, &refreshed, values)?;
    core.describe_parsed_in_txn(session, txn, &parsed)?;
    Ok((refreshed, parsed))
}

pub(crate) fn execute<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    portal: &Portal,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_prepared_in_txn(&ctx("alice"), session, txn, &portal.0, &portal.1)
}

/// 1 文の簡約表示と失敗かどうか。`COPY` で始まる文は `\n` 以降が入力（`copy_in`）。
fn step<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    q: &str,
) -> (String, bool) {
    if q.starts_with("COPY") {
        let shown = copy_in(core, "alice", session, txn, q);
        let failed = !shown.starts_with("COPY ");
        return (shown, failed);
    }
    let r = tx(core, "alice", session, txn, q);
    (mask_timing(brief(&r)), r.is_err())
}

/// `EXPLAIN ANALYZE` の経過時間（`..._time_ms: <数値>`）は実行ごとに変わるので数値を伏せる。
fn mask_timing(s: String) -> String {
    let mut out = String::new();
    let mut rest = s.as_str();
    while let Some(i) = rest.find("_time_ms: ") {
        let end = i + "_time_ms: ".len();
        out.push_str(&rest[..end]);
        out.push('#');
        rest = rest[end..].trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
    }
    out.push_str(rest);
    out
}

/// `ddl`（全部成功する前提）に続けて `stmts` を `entry` で流し、`stmts` の簡約表示と終端（`COMMIT`・`ABORT`）を返す。
/// 最初の失敗で止め、明示 Tx は `ROLLBACK`、暗黙 Tx は破棄してセッションを受信前へ戻す。
pub(crate) fn run(
    core: &EngineCore,
    entry: Entry,
    search_path: Option<&str>,
    ddl: &[&str],
    stmts: &[&str],
) -> Vec<String> {
    let mut session = ddl_session();
    if let Some(sp) = search_path {
        core.execute_sql_in_session(
            &ctx("alice"),
            &mut session,
            &format!("SET search_path = {sp}"),
        )
        .expect("set search_path");
    }
    let before = session.clone();
    let mut txn = core.new_session_transaction();
    let all: Vec<&str> = ddl
        .iter()
        .chain(stmts.iter())
        .filter(|q| !q.starts_with("COPY"))
        .copied()
        .collect();
    match entry {
        Entry::Explicit => {
            tx(core, "alice", &mut session, &mut txn, "BEGIN").expect("begin");
        }
        Entry::Implicit => core
            .begin_implicit_transaction_for(&mut txn, &session, &all)
            .expect("begin implicit"),
    }
    for q in ddl {
        if let Err(e) = tx(core, "alice", &mut session, &mut txn, q) {
            panic!("{q}: {e:?}");
        }
    }
    let mut out = Vec::new();
    for q in stmts {
        let (shown, failed) = step(core, &mut session, &mut txn, q);
        out.push(shown);
        if failed {
            match entry {
                Entry::Explicit => {
                    let _ = tx(core, "alice", &mut session, &mut txn, "ROLLBACK");
                }
                Entry::Implicit => {
                    txn.abort_implicit();
                    session = before;
                }
            }
            let _ = &session;
            out.push("ABORT".to_string());
            return out;
        }
    }
    let end = match entry {
        Entry::Explicit => match tx(core, "alice", &mut session, &mut txn, "COMMIT") {
            Ok(_) => "COMMIT".to_string(),
            Err(e) => format!("{}: {e}", e.wire_code()),
        },
        Entry::Implicit => match txn.commit_implicit(&mut session) {
            Ok(()) => "COMMIT".to_string(),
            Err(e) => {
                txn.abort_implicit();
                format!("{}: {e}", e.wire_code())
            }
        },
    };
    out.push(end);
    out
}

/// 確定済みの状態（autocommit の読み取り）。
pub(crate) fn state(core: &EngineCore, sql: &str) -> String {
    probe_auto(core, "alice", sql)
}

/// 3 つの世界（比較対象・明示 Tx に積む・暗黙 Tx に積む）で `stmts` を流し、簡約表示と確定後の状態の一致を確かめて返す。
pub(crate) fn observe_all(
    kind: &Kind,
    search_path: Option<&str>,
    stmts: &[&str],
) -> (Vec<String>, String) {
    observe(kind, search_path, stmts, false)
}

/// [`observe_all`] の `others` 指定つき。`others` なら他テナントの状態が流す前後で変わらないことも確かめる。
pub(crate) fn observe(
    kind: &Kind,
    search_path: Option<&str>,
    stmts: &[&str],
    others: bool,
) -> (Vec<String>, String) {
    let label = |s: &str| format!("sql4196-{}-{s}", kind.name);
    let (oracle, _g1) = world(&label("o"), kind, true, others);
    let seen = others_snapshot(&oracle, kind);
    let want = run(&oracle, Entry::Explicit, search_path, &[], stmts);
    let want_state = state(&oracle, kind.probe);
    let committed = want.last().map(String::as_str) == Some("COMMIT");
    for entry in [Entry::Explicit, Entry::Implicit] {
        let (core, _g) = world(&label(&format!("{entry:?}")), kind, false, others);
        let before = others_snapshot(&core, kind);
        let got = run(&core, entry, search_path, kind.ddl, stmts);
        assert_eq!(got, want, "{entry:?}: {stmts:?}");
        // 失敗した文では全体が戻る（比較対象の世界は作り直し済みなので、状態は比べない）。
        if committed {
            assert_eq!(
                state(&core, kind.probe),
                want_state,
                "{entry:?} state: {stmts:?}"
            );
        }
        if others {
            // 他テナントの状態は流す前後で変わらない（確定したなら作り直し後の定義を読む）。
            let want_others = if committed { &seen } else { &before };
            assert_eq!(
                &others_snapshot(&core, kind),
                want_others,
                "{entry:?} others"
            );
        }
    }
    let (oracle_implicit, _g2) = world(&label("oi"), kind, true, others);
    let got = run(&oracle_implicit, Entry::Implicit, search_path, &[], stmts);
    assert_eq!(got, want, "oracle implicit: {stmts:?}");
    (want, want_state)
}
