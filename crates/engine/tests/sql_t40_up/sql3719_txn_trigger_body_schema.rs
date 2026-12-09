//! DDL を積んだ明示トランザクションで発火する INSERT トリガの本体が、同じ Tx の DDL 済みの表の形を読むこと
//! （SQL-80 のポインタ、Issue #3719。設計記録: `docs/design/explicit-transaction.md`「#3719 の実装記録」）。
//!
//! 本体の `%TYPE`・`%ROWTYPE` の解決と `42702` 検査が確定済みカタログを読むと、同じ Tx で足した列・作った表・
//! 落とした列と食い違う。各ケースは「同じ DDL を先に autocommit で済ませ、DDL を積んでいない Tx で同じ文を
//! 流した結果」と「DDL を同じ Tx に積んで流した結果」を比べ、一致することを固定する（表駆動）。
//! 入口は簡易 `INSERT`・`COPY FROM STDIN`・拡張クエリの Execute。他テナントの表は不在と区別のない応答で拒否する（P0）。
//! 表駆動の期待値は「両世界の一致」に加えて絶対値（成功の件数か SQLSTATE）も持ち、両世界が同じ理由で失敗しても検出する。
//! ほかに、`ROLLBACK`・`ROLLBACK TO` で DDL を巻き戻した後の本体の読み取り、3 テナントの越境、`DO`・ルーチンの
//! 読み取り元の不変、トリガの発火位置、トリガの無い表への `COPY` の回帰を固定する。
//! `sql3550_txn_explain_copy.rs` と同じ流儀（実 `Storage` ＋ `CpuScalarProvider`）。

use std::sync::Arc;

use engine::core::{CopyPlan, EngineCore, PreparedSql};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

/// 解決テナントを束縛したセッション（wire-server の接続と同じ。`sql3551` の `session_for` と同じ形）。
fn bound_session(tenant: &str) -> SessionState {
    let mut session = ddl_session();
    assert!(session.bind_resolution_tenant(tenant));
    session
}

fn setup(core: &EngineCore, tenant: &str, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn tx_as<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), session, txn, sql)
}

/// 観測結果。成功は `s.tt` の件数、失敗は SQLSTATE。
type Observed = Result<usize, &'static str>;

fn count_tt(core: &EngineCore) -> usize {
    match core.execute_sql_in_session(
        &ctx("alice"),
        &mut SessionState::default(),
        "SELECT id FROM s.tt",
    ) {
        Ok(SqlOutcome::Query(r)) => r.rows.len(),
        other => panic!("count: {other:?}"),
    }
}

/// `COPY s.tt FROM STDIN` を開始→投入→確定する。
fn copy_in<'e>(
    core: &'e EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    data: &[u8],
) -> Result<u64, SqlSurfaceError> {
    copy_stmt_as(
        core,
        "alice",
        session,
        txn,
        "COPY s.tt (id, body) FROM STDIN",
        data,
    )
}

/// 任意の `COPY ... FROM STDIN` 文を `tenant` の権限で開始→投入→確定する。
fn copy_stmt_as<'e>(
    core: &'e EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    stmt: &str,
    data: &[u8],
) -> Result<u64, SqlSurfaceError> {
    let policy = ctx(tenant);
    let plan = core.begin_copy_in_txn(&policy, session, txn, stmt)?;
    let CopyPlan::From(mut cs) = plan else {
        panic!("expected COPY FROM STDIN plan");
    };
    cs.feed(data)?;
    let batch = cs.finish()?;
    core.commit_copy_in_txn_in_session(&policy, session, txn, batch)
        .map(|o| o.rows_affected)
}

#[derive(Clone, Copy, Debug)]
enum Entry {
    Insert,
    Copy,
    /// 拡張クエリ（Parse → Bind → Execute）の Execute。
    Ext,
}

const BASE_STMT: &str = "INSERT INTO s.tt (id, body) VALUES (1, 'x')";
const BASE_TRIGGER: &str =
    "CREATE TRIGGER tt BEFORE INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()";

/// トリガの置き方。`pre` は本体関数（`trg`）より前に流す固定の準備、`triggers` は本体関数の後に作るトリガ、
/// `stmt` は発火させる文（`COPY` が使えるときだけ `copy` が真）。
#[derive(Clone, Copy)]
struct Layout {
    pre: &'static [&'static str],
    triggers: &'static [&'static str],
    stmt: &'static str,
    copy: bool,
}

const BASE: Layout = Layout {
    pre: &[],
    triggers: &[BASE_TRIGGER],
    stmt: BASE_STMT,
    copy: true,
};

fn text(v: &str) -> Option<Vec<u8>> {
    Some(v.as_bytes().to_vec())
}

/// 拡張クエリで 1 文を Parse → Bind → Execute する（`sql3551` と同じ呼び出し順）。
fn ext_as<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
    values: &[Option<Vec<u8>>],
) -> Result<SqlOutcome, SqlSurfaceError> {
    let prepared =
        Arc::new(core.parse_sql_prepared_with_declared_in_txn(session, txn, sql, &[])?);
    let refreshed: Arc<PreparedSql> = core.refresh_prepared_in_txn(session, txn, &prepared)?;
    let parsed = core.bind_refreshed_in_txn(session, txn, &refreshed, values)?;
    core.describe_parsed_in_txn(session, txn, &parsed)?;
    core.execute_prepared_in_txn(&ctx(tenant), session, txn, &refreshed, &parsed)
}

/// `layout` の表・関数・トリガを備えた core を作る。`body` はトリガ関数 `trg` の本体。
fn build(label: &str, layout: &Layout, body: &str) -> (EngineCore, CleanupGuard) {
    let (core, guard) = new_core(label);
    setup(
        &core,
        "alice",
        "CREATE TABLE p (id BIGINT PRIMARY KEY, a TEXT)",
    );
    setup(&core, "alice", "CREATE SCHEMA s");
    setup(
        &core,
        "alice",
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
    );
    for sql in layout.pre {
        setup(&core, "alice", sql);
    }
    setup(
        &core,
        "alice",
        &format!("CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $${body}$$"),
    );
    for sql in layout.triggers {
        setup(&core, "alice", sql);
    }
    (core, guard)
}

/// 1 ケースを 2 つの世界で流す。`in_tx` が真なら DDL を発火と同じ Tx に積む。偽なら先に autocommit で済ませる。
/// `bound` が真なら Tx のセッションに解決テナントを束縛する（wire-server の接続と同じ）。
fn run_layout(
    label: &str,
    layout: &Layout,
    ddl: &[&str],
    body: &str,
    entry: Entry,
    in_tx: bool,
    bound: bool,
) -> Observed {
    let (core, _guard) = build(label, layout, body);
    if !in_tx {
        for d in ddl {
            setup(&core, "alice", d);
        }
    }
    let mut session = if bound {
        bound_session("alice")
    } else {
        ddl_session()
    };
    let mut txn = core.new_session_transaction();
    tx_as(&core, "alice", &mut session, &mut txn, "BEGIN").expect("begin");
    if in_tx {
        for d in ddl {
            tx_as(&core, "alice", &mut session, &mut txn, d)
                .unwrap_or_else(|e| panic!("{d}: {e:?}"));
        }
    }
    let fired = match entry {
        Entry::Insert => tx_as(&core, "alice", &mut session, &mut txn, layout.stmt).map(|_| ()),
        Entry::Copy => copy_in(&core, &mut session, &mut txn, b"1\tx\n").map(|_| ()),
        Entry::Ext if layout.stmt == BASE_STMT => ext_as(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "INSERT INTO s.tt (id, body) VALUES ($1, $2)",
            &[text("1"), text("x")],
        )
        .map(|_| ()),
        Entry::Ext => ext_as(&core, "alice", &mut session, &mut txn, layout.stmt, &[]).map(|_| ()),
    };
    match fired {
        Ok(()) => {
            tx_as(&core, "alice", &mut session, &mut txn, "COMMIT").expect("commit");
            Ok(count_tt(&core))
        }
        Err(e) => {
            let _ = tx_as(&core, "alice", &mut session, &mut txn, "ROLLBACK");
            Err(e.wire_code())
        }
    }
}

struct Case {
    name: &'static str,
    ddl: &'static [&'static str],
    body: &'static str,
    /// PostgreSQL の挙動から決めた絶対値（成功は `s.tt` の件数、失敗は SQLSTATE）。
    expected: Observed,
}

const CASES: &[Case] = &[
    Case {
        name: "add_column_typed",
        ddl: &["ALTER TABLE p ADD COLUMN c INTEGER"],
        body: "DECLARE v p.c%TYPE; BEGIN RETURN NEW; END",
        expected: Ok(1),
    },
    Case {
        name: "drop_column_typed",
        ddl: &["ALTER TABLE p DROP COLUMN a"],
        body: "DECLARE v p.a%TYPE; BEGIN RETURN NEW; END",
        expected: Err("42703"),
    },
    Case {
        name: "alter_type_typed",
        ddl: &["ALTER TABLE p ALTER COLUMN a TYPE INTEGER USING NULL"],
        body: "DECLARE v p.a%TYPE; BEGIN v := 1; RETURN NEW; END",
        expected: Ok(1),
    },
    Case {
        name: "add_column_rowtype",
        ddl: &["ALTER TABLE p ADD COLUMN c INTEGER"],
        body: "DECLARE r p%ROWTYPE; BEGIN r.c := 1; RETURN NEW; END",
        expected: Ok(1),
    },
    Case {
        name: "created_table_typed",
        ddl: &["CREATE TABLE q (x INTEGER)"],
        body: "DECLARE v q.x%TYPE; BEGIN RETURN NEW; END",
        expected: Ok(1),
    },
    Case {
        name: "created_schema_table_typed",
        ddl: &["CREATE TABLE s.q2 (x INTEGER)"],
        body: "DECLARE v s.q2.x%TYPE; BEGIN RETURN NEW; END",
        expected: Ok(1),
    },
    Case {
        name: "add_column_clashes_with_variable",
        ddl: &["ALTER TABLE p ADD COLUMN c INTEGER"],
        body: "DECLARE c INTEGER := 1; BEGIN PERFORM 1 FROM p WHERE c = 1; RETURN NEW; END",
        expected: Err("42702"),
    },
    Case {
        name: "body_inserts_into_created_table",
        ddl: &["CREATE TABLE q (x INTEGER)"],
        body: "BEGIN INSERT INTO q (x) VALUES (1); RETURN NEW; END",
        expected: Ok(1),
    },
    Case {
        name: "body_reads_added_column",
        ddl: &["ALTER TABLE p ADD COLUMN c INTEGER"],
        body: "BEGIN PERFORM 1 FROM p WHERE c IS NULL; RETURN NEW; END",
        expected: Ok(1),
    },
    Case {
        name: "body_reads_dropped_column",
        ddl: &["ALTER TABLE p DROP COLUMN a"],
        body: "BEGIN PERFORM 1 FROM p WHERE a IS NULL; RETURN NEW; END",
        expected: Err("42703"),
    },
    Case {
        name: "drop_column_unclashes_variable",
        ddl: &["ALTER TABLE p DROP COLUMN a"],
        body: "DECLARE a TEXT := 'x'; BEGIN PERFORM 1 FROM p WHERE a = 'x'; RETURN NEW; END",
        expected: Ok(1),
    },
];

#[test]
fn trigger_body_reads_ddl_of_the_same_tx_like_autocommit_ddl() {
    for (i, case) in CASES.iter().enumerate() {
        for (j, entry) in [Entry::Insert, Entry::Copy, Entry::Ext]
            .into_iter()
            .enumerate()
        {
            for bound in [false, true] {
                // 拡張クエリの Execute は解決テナントを束縛した接続でだけ使う（未束縛は両世界とも `3F000`）。
                if matches!(entry, Entry::Ext) && !bound {
                    continue;
                }
                // SCHEMA 配下に表を作った Tx の拡張クエリは、トリガと無関係に既存の拒否（0A000）が先に働く。
                if matches!(entry, Entry::Ext) && case.name == "created_schema_table_typed" {
                    continue;
                }
                let label = format!("sql3719-{i}-{j}-{}", u8::from(bound));
                let expected = run_layout(&label, &BASE, case.ddl, case.body, entry, false, bound);
                let actual = run_layout(
                    &format!("{label}-tx"),
                    &BASE,
                    case.ddl,
                    case.body,
                    entry,
                    true,
                    bound,
                );
                assert_eq!(actual, expected, "{} ({entry:?}, bound={bound})", case.name);
                assert_eq!(
                    actual, case.expected,
                    "{} ({entry:?}, bound={bound}): absolute value",
                    case.name
                );
            }
        }
    }
}

/// 発火位置ごとの配置。本体関数 `trg` を引く位置が AFTER ROW・文トリガ・`WHEN` 付き・
/// `INSERT ... SELECT`・`ON CONFLICT DO UPDATE` でも、autocommit 先行の世界と一致する。
const POSITIONS: &[(&str, Layout)] = &[
    (
        "after_row",
        Layout {
            pre: &[],
            triggers: &["CREATE TRIGGER tt AFTER INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()"],
            stmt: BASE_STMT,
            copy: true,
        },
    ),
    (
        "before_statement",
        Layout {
            pre: &[],
            triggers: &[
                "CREATE TRIGGER tt BEFORE INSERT ON s.tt FOR EACH STATEMENT EXECUTE FUNCTION trg()",
            ],
            stmt: BASE_STMT,
            copy: true,
        },
    ),
    (
        "after_statement",
        Layout {
            pre: &[],
            triggers: &[
                "CREATE TRIGGER tt AFTER INSERT ON s.tt FOR EACH STATEMENT EXECUTE FUNCTION trg()",
            ],
            stmt: BASE_STMT,
            copy: true,
        },
    ),
    (
        "when",
        Layout {
            pre: &[],
            triggers: &[
                "CREATE TRIGGER tt BEFORE INSERT ON s.tt FOR EACH ROW WHEN (NEW.id = 1) EXECUTE FUNCTION trg()",
            ],
            stmt: BASE_STMT,
            copy: true,
        },
    ),
    (
        "insert_select",
        Layout {
            pre: &[],
            triggers: &[BASE_TRIGGER],
            stmt: "INSERT INTO s.tt (id, body) SELECT 1, 'x'",
            copy: false,
        },
    ),
    (
        "on_conflict_do_update_without_conflict",
        Layout {
            pre: &[],
            triggers: &[BASE_TRIGGER],
            stmt: "INSERT INTO s.tt (id, body) VALUES (1, 'x') ON CONFLICT (id) DO UPDATE SET body = 'y'",
            copy: false,
        },
    ),
    (
        "on_conflict_do_update_with_conflict",
        Layout {
            pre: &["INSERT INTO s.tt (id, body) VALUES (1, 'old')"],
            triggers: &[BASE_TRIGGER],
            stmt: "INSERT INTO s.tt (id, body) VALUES (1, 'x') ON CONFLICT (id) DO UPDATE SET body = 'y'",
            copy: false,
        },
    ),
];

#[test]
fn trigger_positions_read_ddl_of_the_same_tx_like_autocommit_ddl() {
    // 代表ケース: 列の追加・表の作成（成功）、変数との衝突（42702）。
    let reps: Vec<&Case> = CASES
        .iter()
        .filter(|c| {
            matches!(
                c.name,
                "add_column_typed" | "created_table_typed" | "add_column_clashes_with_variable"
            )
        })
        .collect();
    assert_eq!(reps.len(), 3);
    for (pi, (pname, layout)) in POSITIONS.iter().enumerate() {
        for (ci, case) in reps.iter().enumerate() {
            // 文トリガの本体には NEW が無いため、戻り値を NULL にする（行トリガでは NULL だと行が捨てられる）。
            let body = if pname.ends_with("_statement") {
                case.body.replace("RETURN NEW", "RETURN NULL")
            } else {
                case.body.to_string()
            };
            let entries: &[Entry] = if layout.copy {
                &[Entry::Insert, Entry::Copy, Entry::Ext]
            } else {
                &[Entry::Insert, Entry::Ext]
            };
            for (ei, entry) in entries.iter().enumerate() {
                let label = format!("sql3719-pos-{pi}-{ci}-{ei}");
                let expected = run_layout(&label, layout, case.ddl, &body, *entry, false, true);
                let actual = run_layout(
                    &format!("{label}-tx"),
                    layout,
                    case.ddl,
                    &body,
                    *entry,
                    true,
                    true,
                );
                assert_eq!(actual, expected, "{pname}/{} ({entry:?})", case.name);
                // `ON CONFLICT DO UPDATE`（衝突あり）は 1 行のまま、それ以外は成功なら 1 行。
                assert_eq!(
                    actual, case.expected,
                    "{pname}/{} ({entry:?}): absolute value",
                    case.name
                );
            }
        }
    }
}

/// 他テナントの SCHEMA の表を `%TYPE` で指しても、不在の表と同じ SQLSTATE・文言（同じ Tx で作った表があっても）。
#[test]
fn other_tenant_schema_table_is_indistinguishable_from_missing() {
    let (core, _guard) = new_core("sql3719-tenant");
    setup(&core, "alice", "CREATE SCHEMA s");
    setup(
        &core,
        "alice",
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
    );
    setup(&core, "bob", "CREATE SCHEMA hidden");
    setup(&core, "bob", "CREATE TABLE hidden.secret (x INTEGER)");
    let mut seen = Vec::new();
    for target in ["hidden.secret.x", "hidden.nothere.x", "nothere.nothere.x"] {
        let body = format!("DECLARE v {target}%TYPE; BEGIN RETURN NEW; END");
        let _ = core.execute_sql_in_session(
            &ctx("alice"),
            &mut ddl_session(),
            "DROP TRIGGER tt ON s.tt",
        );
        setup(
            &core,
            "alice",
            &format!(
                "CREATE OR REPLACE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $${body}$$"
            ),
        );
        setup(
            &core,
            "alice",
            "CREATE TRIGGER tt BEFORE INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
        );
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_as(&core, "alice", &mut session, &mut txn, "BEGIN").expect("begin");
        tx_as(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "CREATE TABLE mine (x INTEGER)",
        )
        .expect("ddl");
        let err = tx_as(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "INSERT INTO s.tt (id, body) VALUES (1, 'x')",
        )
        .expect_err(target);
        seen.push((err.wire_code(), format!("{err}")));
        let _ = tx_as(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    }
    assert!(seen.iter().all(|s| *s == seen[0]), "{seen:?}");
    assert!(!seen[0].1.contains("secret"), "{seen:?}");
}

/// 簡易クエリで `tenant` の 1 文を autocommit で流し、SQLSTATE か成功を返す。
fn auto_code(core: &EngineCore, tenant: &str, sql: &str) -> Result<(), &'static str> {
    core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql)
        .map(|_| ())
        .map_err(|e| e.wire_code())
}

/// 表の行数（確定済みの内容を autocommit で数える）。
fn rows_of(core: &EngineCore, table: &str) -> usize {
    match core.execute_sql_in_session(
        &ctx("alice"),
        &mut SessionState::default(),
        &format!("SELECT id FROM {table}"),
    ) {
        Ok(SqlOutcome::Query(r)) => r.rows.len(),
        other => panic!("count {table}: {other:?}"),
    }
}

/// Tx 内の `INSERT INTO <table> (id, body) VALUES (<id>, 'x')` の成否（SQLSTATE）。
fn insert_row<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    table: &str,
    id: i64,
) -> Result<(), &'static str> {
    tx_as(
        core,
        "alice",
        session,
        txn,
        &format!("INSERT INTO {table} (id, body) VALUES ({id}, 'x')"),
    )
    .map(|_| ())
    .map_err(|e| e.wire_code())
}

fn must<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    tx_as(core, "alice", session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// `COPY s.tt` を autocommit 相当（DDL の無い Tx）で 1 行流した結果。
fn auto_copy(core: &EngineCore, id: i64) -> Result<(), &'static str> {
    let mut session = bound_session("alice");
    let mut txn = core.new_session_transaction();
    must(core, &mut session, &mut txn, "BEGIN");
    let r = copy_in(
        core,
        &mut session,
        &mut txn,
        format!("{id}\tx\n").as_bytes(),
    )
    .map(|_| ())
    .map_err(|e| e.wire_code());
    must(
        core,
        &mut session,
        &mut txn,
        if r.is_ok() { "COMMIT" } else { "ROLLBACK" },
    );
    r
}

const BODY_C: &str = "DECLARE v p.c%TYPE; BEGIN RETURN NEW; END";

/// `ROLLBACK` で DDL ごと巻き戻した後は、トリガ本体が DDL 前の形を読む（COMMIT なら DDL 後の形）。
#[test]
fn rolled_back_ddl_is_not_seen_by_the_body_of_a_later_autocommit_statement() {
    for entry in [Entry::Insert, Entry::Copy] {
        for commit in [false, true] {
            let (core, _g) = build("sql3719-rollback", &BASE, BODY_C);
            let fire = |core: &EngineCore, id: i64| match entry {
                Entry::Copy => auto_copy(core, id),
                _ => auto_code(
                    core,
                    "alice",
                    &format!("INSERT INTO s.tt (id, body) VALUES ({id}, 'x')"),
                ),
            };
            // DDL 前: `p.c` が無いので本体が 42703。
            assert_eq!(fire(&core, 100), Err("42703"), "{entry:?} before ddl");
            let mut session = bound_session("alice");
            let mut txn = core.new_session_transaction();
            must(&core, &mut session, &mut txn, "BEGIN");
            must(
                &core,
                &mut session,
                &mut txn,
                "ALTER TABLE p ADD COLUMN c INTEGER",
            );
            // 同じ Tx では DDL 後の形を読んで発火が成功する。
            match entry {
                Entry::Copy => {
                    copy_in(&core, &mut session, &mut txn, b"1\tx\n").expect("copy in tx");
                }
                _ => insert_row(&core, &mut session, &mut txn, "s.tt", 1).expect("insert in tx"),
            }
            must(
                &core,
                &mut session,
                &mut txn,
                if commit { "COMMIT" } else { "ROLLBACK" },
            );
            if commit {
                assert_eq!(fire(&core, 2), Ok(()), "{entry:?} after commit");
                assert_eq!(rows_of(&core, "s.tt"), 2, "{entry:?}");
            } else {
                assert_eq!(fire(&core, 2), Err("42703"), "{entry:?} after rollback");
                assert_eq!(rows_of(&core, "s.tt"), 0, "{entry:?}");
            }
        }
    }
}

/// `ROLLBACK TO` で DDL を巻き戻すと、DDL 前の SAVEPOINT へは DDL 前の形、DDL 後の SAVEPOINT へは DDL 後の形を
/// 本体が読む。戻した後に別の DDL を積み直しても（世代の再利用）、古い内容は見えない。
/// `s.tt` の本体は `p.c%TYPE`、`s.tu` の本体は `p.d%TYPE`（Tx 内で関数を差し替えない）。
#[test]
fn rollback_to_savepoint_restores_the_form_the_body_reads() {
    let layout = Layout {
        pre: &[
            "CREATE TABLE s.tu (id BIGINT PRIMARY KEY, body TEXT)",
            "CREATE FUNCTION trgd() RETURNS trigger LANGUAGE plpgsql AS $$DECLARE v p.d%TYPE; BEGIN RETURN NEW; END$$",
        ],
        triggers: &[
            BASE_TRIGGER,
            "CREATE TRIGGER tu BEFORE INSERT ON s.tu FOR EACH ROW EXECUTE FUNCTION trgd()",
        ],
        stmt: BASE_STMT,
        copy: true,
    };
    // 2 形のうち 1 つ目: SAVEPOINT を DDL の前に置く。
    {
        let (core, _g) = build("sql3719-rbto-before", &layout, BODY_C);
        let mut session = bound_session("alice");
        let mut txn = core.new_session_transaction();
        must(&core, &mut session, &mut txn, "BEGIN");
        must(&core, &mut session, &mut txn, "SAVEPOINT s0");
        must(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE p ADD COLUMN c INTEGER",
        );
        assert_eq!(insert_row(&core, &mut session, &mut txn, "s.tt", 1), Ok(()));
        must(&core, &mut session, &mut txn, "ROLLBACK TO s0");
        // DDL 前の形: c は無い。
        assert_eq!(
            insert_row(&core, &mut session, &mut txn, "s.tt", 2),
            Err("42703")
        );
        must(&core, &mut session, &mut txn, "ROLLBACK TO s0");
        // 別の DDL（列 d）を積み直す。d は見え、巻き戻した c は見えない。
        must(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE p ADD COLUMN d INTEGER",
        );
        assert_eq!(insert_row(&core, &mut session, &mut txn, "s.tu", 1), Ok(()));
        assert_eq!(
            insert_row(&core, &mut session, &mut txn, "s.tt", 3),
            Err("42703")
        );
        must(&core, &mut session, &mut txn, "ROLLBACK TO s0");
        // 巻き戻した後の d も見えない。
        assert_eq!(
            insert_row(&core, &mut session, &mut txn, "s.tu", 4),
            Err("42703")
        );
        must(&core, &mut session, &mut txn, "ROLLBACK TO s0");
        // c を積み直すと c は見え、d は見えない。
        must(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE p ADD COLUMN c INTEGER",
        );
        assert_eq!(insert_row(&core, &mut session, &mut txn, "s.tt", 5), Ok(()));
        must(&core, &mut session, &mut txn, "ROLLBACK TO s0");
        must(&core, &mut session, &mut txn, "ROLLBACK");
        // Tx 全体を捨てた後は DDL 前の形のまま。
        assert_eq!(
            auto_code(
                &core,
                "alice",
                "INSERT INTO s.tt (id, body) VALUES (9, 'x')"
            ),
            Err("42703")
        );
        assert_eq!(rows_of(&core, "s.tt") + rows_of(&core, "s.tu"), 0);
    }
    // 2 形のうち 2 つ目: SAVEPOINT を DDL の後に置く。
    {
        let (core, _g) = build("sql3719-rbto-after", &layout, BODY_C);
        let mut session = bound_session("alice");
        let mut txn = core.new_session_transaction();
        must(&core, &mut session, &mut txn, "BEGIN");
        must(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE p ADD COLUMN c INTEGER",
        );
        assert_eq!(insert_row(&core, &mut session, &mut txn, "s.tt", 8), Ok(()));
        must(&core, &mut session, &mut txn, "SAVEPOINT s1");
        must(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE p ADD COLUMN d INTEGER",
        );
        assert_eq!(insert_row(&core, &mut session, &mut txn, "s.tu", 1), Ok(()));
        assert_eq!(insert_row(&core, &mut session, &mut txn, "s.tt", 2), Ok(()));
        must(&core, &mut session, &mut txn, "ROLLBACK TO s1");
        // DDL 後の SAVEPOINT へ戻すと c は残り、d は消える。
        assert_eq!(
            insert_row(&core, &mut session, &mut txn, "s.tu", 3),
            Err("42703")
        );
        must(&core, &mut session, &mut txn, "ROLLBACK TO s1");
        assert_eq!(insert_row(&core, &mut session, &mut txn, "s.tt", 4), Ok(()));
        // d を積み直す（世代の再利用）。
        must(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE p ADD COLUMN d INTEGER",
        );
        assert_eq!(insert_row(&core, &mut session, &mut txn, "s.tu", 5), Ok(()));
        must(&core, &mut session, &mut txn, "ROLLBACK TO s1");
        assert_eq!(
            insert_row(&core, &mut session, &mut txn, "s.tu", 6),
            Err("42703")
        );
        must(&core, &mut session, &mut txn, "ROLLBACK TO s1");
        must(&core, &mut session, &mut txn, "COMMIT");
        // 確定したのは c の DDL と、s1 より前に入れた s.tt の id 8 だけ（s1 以降の行は巻き戻る）。
        assert_eq!(rows_of(&core, "s.tt"), 1);
        assert_eq!(rows_of(&core, "s.tu"), 0);
        assert_eq!(
            auto_code(
                &core,
                "alice",
                "INSERT INTO s.tt (id, body) VALUES (7, 'x')"
            ),
            Ok(())
        );
        assert_eq!(
            auto_code(
                &core,
                "alice",
                "INSERT INTO s.tu (id, body) VALUES (7, 'x')"
            ),
            Err("42703")
        );
    }
}

/// 越境の観測（SQLSTATE と文言。成功は `Ok`）。
type TenantObs = Result<(), (&'static str, String)>;

/// alice のトリガ本体が指す他テナントの表の形。`(名前, search_path, 本体)`。変数名は他テナントの列名と同じにして、
/// `42702` 検査が他テナントの列を読むと衝突が漏れる形にする。本体 SQL の FROM は SCHEMA 修飾名を受理しないため、
/// `search_path` で SCHEMA を指して非修飾名で引く（public の表は全テナント共有のため越境の対象ではない）。
const FOREIGN_SHAPES: &[(&str, Option<&str>, &str)] = &[
    (
        "type_bob",
        None,
        "DECLARE v hidden.secret.x%TYPE; BEGIN RETURN NEW; END",
    ),
    (
        "rowtype_bob",
        None,
        "DECLARE r hidden.secret%ROWTYPE; BEGIN RETURN NEW; END",
    ),
    (
        "from_bob",
        Some("hidden"),
        "DECLARE x INTEGER := 1; BEGIN PERFORM 1 FROM secret WHERE x = 1; RETURN NEW; END",
    ),
    (
        "type_carol",
        None,
        "DECLARE v vault.keep.y%TYPE; BEGIN RETURN NEW; END",
    ),
    (
        "rowtype_carol",
        None,
        "DECLARE r vault.keep%ROWTYPE; BEGIN RETURN NEW; END",
    ),
    (
        "from_carol",
        Some("vault"),
        "DECLARE y INTEGER := 1; BEGIN PERFORM 1 FROM keep WHERE y = 1; RETURN NEW; END",
    ),
    (
        "type_same_name",
        None,
        "DECLARE v s.other.z%TYPE; BEGIN RETURN NEW; END",
    ),
    (
        "rowtype_same_name",
        None,
        "DECLARE r s.other%ROWTYPE; BEGIN RETURN NEW; END",
    ),
    (
        "from_same_name",
        Some("s"),
        "DECLARE z INTEGER := 1; BEGIN PERFORM 1 FROM other WHERE z = 1; RETURN NEW; END",
    ),
];

#[derive(Clone, Copy, PartialEq)]
enum Others {
    /// bob・carol が確定済みの表を持つ（`hidden.secret`・`vault.keep`・bob の `s.other`）。
    Present,
    /// 誰も持たない。
    Absent,
    /// alice が自分で `hidden.secret(x)` を持つ（陽性対照）。
    OwnedByAlice,
}

fn foreign_world(label: &str, others: Others) -> Vec<(String, TenantObs)> {
    let mut seen = Vec::new();
    for (si, (name, search_path, body)) in FOREIGN_SHAPES.iter().enumerate() {
        let (core, _g) = build(&format!("{label}-{si}"), &BASE, body);
        match others {
            Others::Present => {
                setup(&core, "bob", "CREATE SCHEMA hidden");
                setup(
                    &core,
                    "bob",
                    "CREATE TABLE hidden.secret (x INTEGER, id BIGINT)",
                );
                setup(&core, "bob", "CREATE SCHEMA s");
                setup(&core, "bob", "CREATE TABLE s.other (z INTEGER)");
                setup(&core, "carol", "CREATE SCHEMA vault");
                setup(&core, "carol", "CREATE TABLE vault.keep (y INTEGER)");
            }
            Others::OwnedByAlice => {
                setup(&core, "alice", "CREATE SCHEMA hidden");
                setup(
                    &core,
                    "alice",
                    "CREATE TABLE hidden.secret (x INTEGER, id BIGINT)",
                );
            }
            Others::Absent => {}
        }
        for entry in [Entry::Insert, Entry::Copy, Entry::Ext] {
            let mut session = bound_session("alice");
            if let Some(sp) = search_path {
                core.execute_sql_in_session(
                    &ctx("alice"),
                    &mut session,
                    &format!("SET search_path = {sp}, public"),
                )
                .expect("set search_path");
            }
            let mut txn = core.new_session_transaction();
            must(&core, &mut session, &mut txn, "BEGIN");
            // search_path が SCHEMA を指しても作る表は public（SCHEMA 配下の作成は拡張クエリを別の拒否で止める）。
            must(
                &core,
                &mut session,
                &mut txn,
                "CREATE TABLE public.mine (x INTEGER)",
            );
            let fired = match entry {
                Entry::Insert => {
                    tx_as(&core, "alice", &mut session, &mut txn, BASE_STMT).map(|_| ())
                }
                Entry::Copy => copy_in(&core, &mut session, &mut txn, b"1\tx\n").map(|_| ()),
                Entry::Ext => ext_as(
                    &core,
                    "alice",
                    &mut session,
                    &mut txn,
                    "INSERT INTO s.tt (id, body) VALUES ($1, $2)",
                    &[text("1"), text("x")],
                )
                .map(|_| ()),
            };
            let obs = fired.map_err(|e| (e.wire_code(), format!("{e}")));
            let _ = tx_as(&core, "alice", &mut session, &mut txn, "ROLLBACK");
            seen.push((format!("{name}/{entry:?}"), obs));
        }
    }
    seen
}

/// alice のトリガ本体が bob・carol の SCHEMA の表を `%TYPE`・`%ROWTYPE`・本体 SQL の FROM で指しても、
/// 誰も持たない世界と SQLSTATE・文言が同一で、`42702` も漏れない（INSERT・COPY・拡張 Execute の全入口）。
#[test]
fn other_tenants_tables_are_indistinguishable_from_missing_at_every_entry() {
    let present = foreign_world("sql3719-foreign-present", Others::Present);
    let absent = foreign_world("sql3719-foreign-absent", Others::Absent);
    assert_eq!(present, absent);
    for (name, obs) in &present {
        let (code, _) = obs.as_ref().expect_err(name);
        assert_eq!(*code, "42P01", "{name}: must look like a missing table");
    }
    // 陽性対照: alice 自身の同形の表なら `%TYPE`・`%ROWTYPE` は通る（常に拒否する実装を弾く）。
    // 本体 SQL の FROM が `search_path` で自分の SCHEMA の表へ解決されるときは、その列との衝突（42702）を検出する
    // （Issue #3755。詳細は `sql3755_plpgsql_search_path_conflict.rs`）。
    let own = foreign_world("sql3719-foreign-own", Others::OwnedByAlice);
    for (name, obs) in &own {
        if name.starts_with("type_bob") || name.starts_with("rowtype_bob") {
            assert_eq!(obs, &Ok(()), "{name}: own table must resolve");
        }
        if name.starts_with("from_bob") {
            let (code, _) = obs.as_ref().expect_err(name);
            assert_eq!(*code, "42702", "{name}: own schema table clashes");
        }
    }
}

/// alice が Tx で作った表（ROLLBACK・COMMIT のどちらでも）は、bob の別セッションのトリガ本体から見えない。
/// 単一 writer のため alice の Tx 中の bob の書き込みは流さず、Tx の終了後に確かめる（Tx 中は alice 自身にだけ見える）。
/// SCHEMA 配下の表は COMMIT 後も bob に見えない。public の表は全テナント共有の設計のため、ROLLBACK 後の不在だけを見る。
#[test]
fn table_created_in_a_tx_is_invisible_to_other_tenants_bodies() {
    // (表の置き場, 巻き戻し後だけ確かめるか)
    for (home, public_only_rollback) in [("a1.mine", false), ("mine", true)] {
        let mut observed: Vec<Vec<(String, TenantObs)>> = Vec::new();
        for stage in ["never", "rolled_back", "committed"] {
            if public_only_rollback && stage == "committed" {
                continue;
            }
            let (core, _g) = build(
                &format!("sql3719-invisible-{stage}-{}", home.len()),
                &BASE,
                &format!("DECLARE v {home}.x%TYPE; BEGIN RETURN NEW; END"),
            );
            setup(&core, "alice", "CREATE SCHEMA a1");
            if stage != "never" {
                let mut session = bound_session("alice");
                let mut txn = core.new_session_transaction();
                must(&core, &mut session, &mut txn, "BEGIN");
                must(
                    &core,
                    &mut session,
                    &mut txn,
                    &format!("CREATE TABLE {home} (x INTEGER)"),
                );
                // 陽性対照: 作った本人の Tx では、alice のトリガ本体から見える。
                assert_eq!(
                    insert_row(&core, &mut session, &mut txn, "s.tt", 1),
                    Ok(()),
                    "owner sees its own uncommitted table"
                );
                must(
                    &core,
                    &mut session,
                    &mut txn,
                    if stage == "committed" {
                        "COMMIT"
                    } else {
                        "ROLLBACK"
                    },
                );
            }
            // bob: 同じ名前を指す本体（`%TYPE` と、search_path 経由の FROM）を持つ表。
            setup(&core, "bob", "CREATE SCHEMA bs");
            setup(
                &core,
                "bob",
                "CREATE TABLE bs.bf (id BIGINT PRIMARY KEY, body TEXT)",
            );
            setup(
                &core,
                "bob",
                "CREATE TABLE bs.bt (id BIGINT PRIMARY KEY, body TEXT)",
            );
            let from_target = home.rsplit('.').next().expect("name");
            setup(
                &core,
                "bob",
                &format!("CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS $$DECLARE x INTEGER := 1; BEGIN PERFORM 1 FROM {from_target} WHERE x = 1; RETURN NEW; END$$"),
            );
            setup(
                &core,
                "bob",
                &format!("CREATE FUNCTION tt2() RETURNS trigger LANGUAGE plpgsql AS $$DECLARE v {home}.x%TYPE; BEGIN RETURN NEW; END$$"),
            );
            setup(
                &core,
                "bob",
                "CREATE TRIGGER tf BEFORE INSERT ON bs.bf FOR EACH ROW EXECUTE FUNCTION tf()",
            );
            setup(
                &core,
                "bob",
                "CREATE TRIGGER tt2 BEFORE INSERT ON bs.bt FOR EACH ROW EXECUTE FUNCTION tt2()",
            );
            let mut seen = Vec::new();
            for table in ["bs.bf", "bs.bt"] {
                // bob の接続（bob の search_path は alice の SCHEMA を指す）。
                let bob_session = || {
                    let mut s = bound_session("bob");
                    if home.starts_with("a1.") {
                        core.execute_sql_in_session(
                            &ctx("bob"),
                            &mut s,
                            "SET search_path = a1, public",
                        )
                        .expect("set search_path");
                    }
                    s
                };
                let r = core
                    .execute_sql_in_session(
                        &ctx("bob"),
                        &mut bob_session(),
                        &format!("INSERT INTO {table} (id, body) VALUES (1, 'x')"),
                    )
                    .map(|_| ())
                    .map_err(|e| (e.wire_code(), format!("{e}")));
                seen.push((format!("{table}/auto"), r));
                // bob 自身の DDL を積んだ Tx（本機能の経路）の簡易 INSERT・COPY・拡張 Execute
                for entry in [Entry::Insert, Entry::Copy, Entry::Ext] {
                    let mut session = bob_session();
                    let mut txn = core.new_session_transaction();
                    tx_as(&core, "bob", &mut session, &mut txn, "BEGIN").expect("begin");
                    tx_as(
                        &core,
                        "bob",
                        &mut session,
                        &mut txn,
                        "CREATE TABLE bz (k INTEGER)",
                    )
                    .expect("ddl");
                    let fired = match entry {
                        Entry::Insert => tx_as(
                            &core,
                            "bob",
                            &mut session,
                            &mut txn,
                            &format!("INSERT INTO {table} (id, body) VALUES (1, 'x')"),
                        )
                        .map(|_| ()),
                        Entry::Copy => copy_stmt_as(
                            &core,
                            "bob",
                            &mut session,
                            &mut txn,
                            &format!("COPY {table} (id, body) FROM STDIN"),
                            b"1\tx\n",
                        )
                        .map(|_| ()),
                        Entry::Ext => ext_as(
                            &core,
                            "bob",
                            &mut session,
                            &mut txn,
                            &format!("INSERT INTO {table} (id, body) VALUES ($1, $2)"),
                            &[text("1"), text("x")],
                        )
                        .map(|_| ()),
                    };
                    let _ = tx_as(&core, "bob", &mut session, &mut txn, "ROLLBACK");
                    seen.push((
                        format!("{table}/{entry:?}"),
                        fired.map_err(|e| (e.wire_code(), format!("{e}"))),
                    ));
                }
            }
            observed.push(seen);
        }
        for seen in &observed {
            for (name, obs) in seen {
                assert!(
                    obs.is_err(),
                    "{home} {name}: alice's table must not be visible"
                );
            }
        }
        for (i, seen) in observed.iter().enumerate().skip(1) {
            assert_eq!(&observed[0], seen, "{home}: stage {i} vs never created");
        }
    }
}

/// `DO`・ルーチンの本体の読み取り元は変えない。DDL を積んだ Tx の `DO`・ルーチン呼び出しは従来どおり
/// `0A000` で拒否する（トリガ本体だけが同じ Tx の DDL を読む）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn do_block_and_routine_after_ddl_stay_rejected() {
    for (i, sql) in [
        "DO $$ DECLARE v p.c%TYPE; BEGIN NULL; END $$",
        "DO $$ DECLARE v p.a%TYPE; BEGIN NULL; END $$",
        "SELECT f(1)",
    ]
    .into_iter()
    .enumerate()
    {
        let (core, _g) = build(
            &format!("sql3719-do-rejected-{i}"),
            &BASE,
            "BEGIN RETURN NEW; END",
        );
        let mut session = bound_session("alice");
        // ルーチン（セッション内の関数）は呼び出すセッションで定義する。
        core.execute_sql_in_session(
            &ctx("alice"),
            &mut session,
            "CREATE FUNCTION f(x BIGINT) RETURNS BIGINT LANGUAGE plpgsql AS $$DECLARE v p.a%TYPE; BEGIN RETURN x; END$$",
        )
        .expect("create f");
        let mut txn = core.new_session_transaction();
        must(&core, &mut session, &mut txn, "BEGIN");
        must(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE p ADD COLUMN c INTEGER",
        );
        let err = tx_as(&core, "alice", &mut session, &mut txn, sql).expect_err(sql);
        assert_eq!(err.wire_code(), "0A000", "{sql}");
        let _ = tx_as(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    }
}

/// 対照: DDL を積んでいない Tx の `DO`・ルーチン呼び出しは、確定済みカタログの `%TYPE` を従来どおり解決する。
#[test]
fn do_block_and_routine_without_ddl_read_the_committed_catalog() {
    let (core, _g) = build("sql3719-do-control", &BASE, "BEGIN RETURN NEW; END");
    setup(&core, "alice", "ALTER TABLE p ADD COLUMN c INTEGER");
    let mut session = bound_session("alice");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE FUNCTION f(x BIGINT) RETURNS BIGINT LANGUAGE plpgsql AS $$DECLARE v p.c%TYPE; BEGIN RETURN x; END$$",
    )
    .expect("create f");
    let mut txn = core.new_session_transaction();
    must(&core, &mut session, &mut txn, "BEGIN");
    must(
        &core,
        &mut session,
        &mut txn,
        "DO $$ DECLARE v p.c%TYPE; BEGIN NULL; END $$",
    );
    must(&core, &mut session, &mut txn, "SELECT f(1)");
    // 確定済みに無い列は DDL の無い Tx でも不在のまま。
    let err = tx_as(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "DO $$ DECLARE v p.nothere%TYPE; BEGIN NULL; END $$",
    )
    .expect_err("missing column");
    assert_eq!(err.wire_code(), "42703");
    let _ = tx_as(&core, "alice", &mut session, &mut txn, "ROLLBACK");
}

/// 回帰: DDL を積んだ Tx のトリガの無い表への `COPY`（DEFAULT 列・CHECK・生成列）は、autocommit 先行の世界と同じ
/// 結果になる（`COPY` 確定に張る重ね見の影響が出ない）。同じ core の別表にはトリガがある。
#[test]
fn copy_into_table_without_triggers_after_ddl_matches_autocommit() {
    let mut worlds = Vec::new();
    for in_tx in [false, true] {
        let (core, _g) = build(
            &format!("sql3719-copy-plain-{in_tx}"),
            &BASE,
            "BEGIN RETURN NEW; END",
        );
        setup(
            &core,
            "alice",
            "CREATE TABLE w (id BIGINT PRIMARY KEY, a INTEGER DEFAULT 5, b TEXT CHECK (b <> 'bad'), g BIGINT GENERATED ALWAYS AS (id + 1) STORED)",
        );
        let ddl = [
            "CREATE TABLE z (k INTEGER)",
            "ALTER TABLE p ADD COLUMN c INTEGER",
        ];
        if !in_tx {
            for d in ddl {
                setup(&core, "alice", d);
            }
        }
        let mut session = bound_session("alice");
        let mut txn = core.new_session_transaction();
        must(&core, &mut session, &mut txn, "BEGIN");
        if in_tx {
            for d in ddl {
                must(&core, &mut session, &mut txn, d);
            }
        }
        let ok = copy_stmt_as(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "COPY w (id, b) FROM STDIN",
            b"1\tok\n2\t\\N\n",
        )
        .map_err(|e| e.wire_code());
        // CHECK 違反は Tx を失敗にする。
        let bad = copy_stmt_as(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "COPY w (id, b) FROM STDIN",
            b"3\tbad\n",
        )
        .map_err(|e| e.wire_code());
        let _ = tx_as(&core, "alice", &mut session, &mut txn, "ROLLBACK");
        // ROLLBACK 後は 1 行目の COPY も消える。成功の COPY を確定する別 Tx で行を確かめる。
        let mut txn = core.new_session_transaction();
        must(&core, &mut session, &mut txn, "BEGIN");
        if in_tx {
            for d in ddl {
                must(&core, &mut session, &mut txn, d);
            }
        }
        let ok2 = copy_stmt_as(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "COPY w (id, b) FROM STDIN",
            b"1\tok\n2\t\\N\n",
        )
        .map_err(|e| e.wire_code());
        must(&core, &mut session, &mut txn, "COMMIT");
        let count = |sql: &str| match core.execute_sql_in_session(
            &ctx("alice"),
            &mut SessionState::default(),
            sql,
        ) {
            Ok(SqlOutcome::Query(r)) => r.rows.len(),
            other => panic!("{sql}: {other:?}"),
        };
        worlds.push((
            ok,
            bad,
            ok2,
            count("SELECT id FROM w"),
            count("SELECT id FROM w WHERE a = 5"),
            count("SELECT id FROM w WHERE g = id + 1"),
        ));
    }
    assert_eq!(worlds[0], worlds[1]);
    assert_eq!(worlds[1], (Ok(2), Err("23514"), Ok(2), 2, 2, 2));
}
