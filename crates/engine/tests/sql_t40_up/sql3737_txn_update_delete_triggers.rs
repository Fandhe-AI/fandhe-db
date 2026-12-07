//! DDL を積んだ Tx の `UPDATE`・`DELETE` がトリガ（行・文・外部キーの波及先）を発火させることの結合テスト
//! （Issue #3737。SQL-80・TABLE-45 のポインタ。設計記録: `docs/design/explicit-transaction.md` の
//! 「#3737 の実装記録」）。
//!
//! 方式は「DDL を同じ Tx に積んだ世界」と「同じ DDL を自動コミットで確定させた世界の、DDL なしの Tx」を同じ文列で
//! 動かし、文の結果・コマンドタグ・SQLSTATE・文言・監査表の行・対象表の行を比べる（オラクル一致）。発火件数などの
//! 絶対値も固定する。簡易クエリと拡張クエリ（Parse → Bind → Execute）の両経路で動かす。
//! `engine` の `execute_sql_in_txn`・`execute_prepared_in_txn`（明示 Tx の production 入口）を使う。
//! `dropped` の INSERT は #3770、`TRUNCATE` 起点は #3738 で受理した。DDL 済みの Tx のトリガの事前拒否は無い（関数は #3983 で撤去）。
//! 残る拒否は `sql80_txn_table_ddl.rs` が固定する。

use std::sync::Arc;

use engine::core::{EngineCore, PreparedSql};
use engine::interrupt::{InterruptReason, InterruptScope};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

pub(crate) fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

pub(crate) fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

pub(crate) fn ddl_session_for(tenant: &str) -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    // 拡張クエリの Parse が名前を解決するテナントを束縛する（wire の接続と同じ）。
    assert!(s.bind_resolution_tenant(tenant));
    s
}

pub(crate) fn ddl_session() -> SessionState {
    ddl_session_for("alice")
}

pub(crate) fn auto(core: &EngineCore, tenant: &str, session: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), session, sql)
        .unwrap_or_else(|e| panic!("{tenant}: {sql}: {e:?}"));
}

pub(crate) fn auto_rows(core: &EngineCore, tenant: &str, sql: &str) -> String {
    match core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql) {
        Ok(SqlOutcome::Query(r)) => format!("{:?}", r.rows),
        Ok(other) => panic!("{sql}: expected Query, got {other:?}"),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

pub(crate) fn tx<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut last = None;
    for part in sql.split(" ;; ") {
        let r = core.execute_sql_in_txn(&ctx(tenant), session, txn, part);
        let failed = r.is_err();
        last = Some(r);
        if failed {
            break;
        }
    }
    last.expect("non-empty sql")
}

pub(crate) fn tx_ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx(core, tenant, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

/// Parse → Bind → Execute（拡張クエリ。wire と同じ順）。
pub(crate) fn ext<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    let prepared: Arc<PreparedSql> =
        Arc::new(core.parse_sql_prepared_with_declared_in_txn(session, txn, sql, &[])?);
    let refreshed = core.refresh_prepared_in_txn(session, txn, &prepared)?;
    let parsed = core.bind_refreshed_in_txn(session, txn, &refreshed, &[])?;
    core.describe_parsed_in_txn(session, txn, &parsed)?;
    core.execute_prepared_in_txn(&ctx(tenant), session, txn, &refreshed, &parsed)
}

pub(crate) fn show(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(o) => format!("{o:?}"),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

pub(crate) fn probe_rows<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> (usize, String) {
    match tx_ok(core, "alice", session, txn, sql) {
        SqlOutcome::Query(r) => (r.rows.len(), format!("{:?}", r.rows)),
        other => panic!("{sql}: expected Query, got {other:?}"),
    }
}

/// 文列の観測（文ごとの結果の表示・Tx 内の probe の行数と内容・ROLLBACK の後の確定済みの状態）。
#[derive(Debug, PartialEq)]
pub(crate) struct Observed {
    pub(crate) stmts: Vec<String>,
    pub(crate) probes: Vec<(usize, String)>,
    pub(crate) after_rollback: Vec<String>,
}

pub(crate) const PROBES: [&str; 3] = [
    "SELECT tg, op, o, n FROM audit ORDER BY tg, op, o, n",
    "SELECT id, v, w FROM s.t ORDER BY id",
    "SELECT id FROM s.chi ORDER BY id",
];

pub(crate) const SETUP: [&str; 12] = [
    "CREATE SCHEMA s",
    "CREATE TABLE audit (tg TEXT, op TEXT, o INTEGER, n INTEGER)",
    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, v INTEGER, w INTEGER)",
    "CREATE TABLE s.par (id BIGINT PRIMARY KEY)",
    "CREATE TABLE s.chi (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.par ON DELETE CASCADE ON UPDATE CASCADE)",
    "INSERT INTO s.t (id, v, w) VALUES (1, 1, 10) USING OPERATION_ID 'sd-1'",
    "INSERT INTO s.t (id, v, w) VALUES (2, 2, 20) USING OPERATION_ID 'sd-2'",
    "INSERT INTO s.t (id, v, w) VALUES (3, 3, 30) USING OPERATION_ID 'sd-3'",
    "INSERT INTO s.par (id) VALUES (1) USING OPERATION_ID 'sd-p1'",
    "INSERT INTO s.chi (id, pid) VALUES (1, 1) USING OPERATION_ID 'sd-c1'",
    "CREATE FUNCTION rec() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF TG_OP = 'DELETE' THEN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, OLD.v, NULL); RETURN OLD; ELSE INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, OLD.v, NEW.v); RETURN NEW; END IF; END $$",
    "CREATE FUNCTION recs() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, NULL, NULL); RETURN NULL; END $$",
];

pub(crate) const PUBLIC_DDL: [&str; 2] = [
    "ALTER TABLE audit ADD COLUMN z INTEGER",
    "CREATE TABLE pubx (k INTEGER)",
];

/// 世界を組んで文列を流す。`ddl_in_tx` が真なら DDL を Tx に積み、偽なら先に確定させてから Tx を開く。
pub(crate) fn observe(
    label: &str,
    ddl_in_tx: bool,
    extended: bool,
    extra_setup: &[&str],
    stmts: &[&str],
) -> Observed {
    let (core, _g) = new_core(&format!("sql3737-{label}-{ddl_in_tx}-{extended}"));
    let mut session = ddl_session();
    for q in SETUP.iter().chain(extra_setup.iter()) {
        auto(&core, "alice", &mut session, q);
    }
    if !ddl_in_tx {
        for q in PUBLIC_DDL {
            auto(&core, "alice", &mut session, q);
        }
    }
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    if ddl_in_tx {
        for q in PUBLIC_DDL {
            tx_ok(&core, "alice", &mut session, &mut txn, q);
        }
    }
    let mut results = Vec::new();
    let mut failed = false;
    for sql in stmts {
        let r = if extended {
            ext(&core, "alice", &mut session, &mut txn, sql)
        } else {
            tx(&core, "alice", &mut session, &mut txn, sql)
        };
        results.push(show(&r));
        if r.is_err() {
            failed = true;
            assert_eq!(
                txn.status(),
                TransactionStatus::Failed,
                "{label} ext={extended} tx={ddl_in_tx}: {sql}: {results:?}"
            );
            break;
        }
    }
    let probes = if failed {
        Vec::new()
    } else {
        PROBES
            .iter()
            .map(|q| probe_rows(&core, &mut session, &mut txn, q))
            .collect()
    };
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    let after_rollback = PROBES
        .iter()
        .map(|q| auto_rows(&core, "alice", q))
        .collect();
    Observed {
        stmts: results,
        probes,
        after_rollback,
    }
}

pub(crate) fn trigger(name: &str, when: &str, target: &str, level: &str, func: &str) -> String {
    format!("CREATE TRIGGER {name} {when} ON {target} FOR EACH {level} EXECUTE FUNCTION {func}()")
}

/// 発火の位置（BEFORE・AFTER × ROW・STATEMENT × UPDATE・DELETE）・`WHEN`・`UPDATE OF`・NEW の書き換え・
/// `RETURNING`・外部キーの波及先が、オラクルと一致し、発火件数（監査表の行数）が絶対値で固定される。
// 0A000 は「拒否が消えたこと」の否定検査にだけ現れる（拒否の固定ではない）。
// intentional: docs/design/rejection-pin-annotation.md
#[test]
fn firing_matrix_matches_the_committed_ddl_oracle() {
    // (ラベル, トリガ DDL, 文列, 期待する監査表の行数)
    let cases: Vec<(&str, Vec<String>, Vec<&str>, usize)> = vec![
        (
            "before-after-row-update",
            vec![
                trigger("a_before", "BEFORE UPDATE", "s.t", "ROW", "rec"),
                trigger("b_after", "AFTER UPDATE", "s.t", "ROW", "rec"),
            ],
            vec!["UPDATE s.t SET v = v + 10 WHERE id <= 2"],
            4,
        ),
        (
            "row-and-statement-delete",
            vec![
                trigger("a_before", "BEFORE DELETE", "s.t", "ROW", "rec"),
                trigger("b_stmt", "AFTER DELETE", "s.t", "STATEMENT", "recs"),
            ],
            vec!["DELETE FROM s.t WHERE id >= 2"],
            3,
        ),
        (
            "single-row-form",
            vec![trigger("a_after", "AFTER UPDATE", "s.t", "ROW", "rec")],
            vec!["UPDATE s.t SET v = 99 WHERE id = 1"],
            1,
        ),
        (
            "statement-trigger-on-zero-rows",
            vec![
                trigger("a_stmt", "BEFORE UPDATE", "s.t", "STATEMENT", "recs"),
                trigger("b_row", "AFTER UPDATE", "s.t", "ROW", "rec"),
            ],
            vec!["UPDATE s.t SET v = 0 WHERE id = 99"],
            1,
        ),
        (
            "update-of-and-when",
            vec![
                "CREATE TRIGGER a_of AFTER UPDATE OF w ON s.t FOR EACH ROW WHEN (NEW.v > 1) EXECUTE FUNCTION rec()"
                    .to_string(),
            ],
            vec!["UPDATE s.t SET w = 9", "UPDATE s.t SET v = 5"],
            2,
        ),
        (
            "new-rewrite-and-returning",
            vec![
                "CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.w := NEW.w + 100; RETURN NEW; END $$"
                    .to_string(),
                trigger("a_bump", "BEFORE UPDATE", "s.t", "ROW", "bump"),
            ],
            vec!["UPDATE s.t SET v = 7 WHERE id = 1 RETURNING id, v, w"],
            0,
        ),
        (
            "fk-cascade-to-child",
            vec![
                trigger("a_child_del", "AFTER DELETE", "s.chi", "ROW", "recchild"),
                "CREATE FUNCTION recchild() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, NULL, NULL); RETURN OLD; END $$"
                    .to_string(),
            ],
            vec!["DELETE FROM s.par WHERE id = 1"],
            1,
        ),
    ];
    for (label, mut ddls, stmts, audit_rows) in cases {
        // 関数の DDL をトリガの DDL より前へ並べる（`CREATE FUNCTION` を含む行を先頭へ）。
        ddls.sort_by_key(|d| !d.starts_with("CREATE FUNCTION"));
        let extra: Vec<&str> = ddls.iter().map(String::as_str).collect();
        let want = observe(label, false, false, &extra, &stmts);
        for extended in [false, true] {
            let got = observe(label, true, extended, &extra, &stmts);
            assert_eq!(got, want, "{label} extended={extended}");
            assert!(
                got.stmts.iter().all(|s| !s.starts_with("0A000")),
                "{label}: {:?}",
                got.stmts
            );
            assert_eq!(got.probes[0].0, audit_rows, "{label}: {:?}", got.probes[0]);
            // ROLLBACK の後は何も残らない。
            assert_eq!(got.after_rollback[0], "[]", "{label}");
        }
    }
}

/// 本体が読む表の DDL（同じ Tx で足した列・作った表）と、本体が消えた表を読む形（両世界とも同じ SQLSTATE）。
// 0A000 は「拒否が消えたこと」の否定検査にだけ現れる（拒否の固定ではない）。
// intentional: docs/design/rejection-pin-annotation.md
#[test]
fn trigger_body_reads_tables_changed_in_the_same_txn() {
    let extra = [
        "CREATE FUNCTION rd() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n, z) VALUES (TG_NAME, TG_OP, NULL, 1, 7); RETURN NEW; END $$",
        "CREATE TRIGGER a_rd AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION rd()",
    ];
    let stmts = ["UPDATE s.t SET v = 0 WHERE id = 1"];
    let want = observe("body-col", false, false, &extra, &stmts);
    let got = observe("body-col", true, false, &extra, &stmts);
    assert_eq!(got, want);
    assert!(!got.stmts[0].starts_with("0A000"), "{:?}", got.stmts);
    assert_eq!(got.probes[0].0, 1);
}

/// 本体の制約違反（`23505`）は `Failed` で部分適用を残さず、`ROLLBACK TO` で復帰できる。巻き戻しの後は発火の効果が
/// 消え、COMMIT の後にだけ別セッション（autocommit）から発火の効果が見える。
#[test]
fn failures_and_savepoints_leave_no_partial_effects() {
    let (core, _g) = new_core("sql3737-rollback");
    let mut session = ddl_session();
    for q in SETUP {
        auto(&core, "alice", &mut session, q);
    }
    for q in [
        "CREATE TABLE uq (k INTEGER PRIMARY KEY)",
        "INSERT INTO uq (k) VALUES (1) USING OPERATION_ID 'uq1'",
        "CREATE FUNCTION bad() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO uq (k) VALUES (1); RETURN NEW; END $$",
        &trigger("a_rec", "AFTER UPDATE", "s.t", "ROW", "rec"),
        "CREATE TRIGGER b_bad AFTER UPDATE ON s.t FOR EACH ROW WHEN (NEW.id = 2) EXECUTE FUNCTION bad()",
    ] {
        auto(&core, "alice", &mut session, q);
    }
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut session, &mut txn, PUBLIC_DDL[0]);
    tx_ok(&core, "alice", &mut session, &mut txn, "SAVEPOINT sp");
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "UPDATE s.t SET v = 50 WHERE id = 1",
    );
    assert_eq!(probe_rows(&core, &mut session, &mut txn, PROBES[0]).0, 1);
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK TO sp");
    assert_eq!(probe_rows(&core, &mut session, &mut txn, PROBES[0]).0, 0);
    // 本体の制約違反: a_rec が先に発火した後で b_bad が失敗しても、a_rec の書き込みと対象行の更新は残らない。
    let before = probe_rows(&core, &mut session, &mut txn, PROBES[1]);
    let r = tx(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "UPDATE s.t SET v = 60 WHERE id = 2",
    );
    assert_eq!(r.expect_err("bad").wire_code(), "23505");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK TO sp");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    assert_eq!(probe_rows(&core, &mut session, &mut txn, PROBES[0]).0, 0);
    assert_eq!(probe_rows(&core, &mut session, &mut txn, PROBES[1]), before);
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "UPDATE s.t SET v = 70 WHERE id = 3",
    );
    assert_eq!(auto_rows(&core, "alice", "SELECT tg FROM audit"), "[]");
    tx_ok(&core, "alice", &mut session, &mut txn, "COMMIT");
    let committed = auto_rows(&core, "alice", "SELECT tg, op, o, n FROM audit");
    assert!(
        committed.contains("a_rec") && committed.contains("70"),
        "{committed}"
    );
    assert_eq!(
        auto_rows(&core, "alice", "SELECT tg FROM audit")
            .matches("a_rec")
            .count(),
        1
    );
}

/// 他テナントの定義・行の有無で alice の応答が変わらず、alice の発火が他テナントの行を読み書きしない。
/// COMMIT の前は別テナントから見えない。
#[test]
fn tenant_boundary_holds_for_fired_triggers() {
    let build = |with_others: bool| {
        let (core, g) = new_core(&format!("sql3737-tenant-{with_others}"));
        let mut a = ddl_session();
        for q in SETUP {
            auto(&core, "alice", &mut a, q);
        }
        auto(
            &core,
            "alice",
            &mut a,
            &trigger("a_rec", "AFTER UPDATE", "s.t", "ROW", "rec"),
        );
        if with_others {
            for tenant in ["bob", "carol"] {
                let mut s = ddl_session_for(tenant);
                // `audit`（public の表）は alice が作った共有定義を使う。行はテナントごとに閉じる。
                for q in SETUP
                    .iter()
                    .filter(|q| !q.starts_with("CREATE TABLE audit"))
                {
                    auto(&core, tenant, &mut s, q);
                }
                // 同名の SCHEMA・表・関数・トリガを、別の行・別の本体で持つ。
                auto(
                    &core,
                    tenant,
                    &mut s,
                    &trigger("a_rec", "AFTER UPDATE", "s.t", "ROW", "rec"),
                );
                auto(
                    &core,
                    tenant,
                    &mut s,
                    "INSERT INTO s.t (id, v, w) VALUES (4, 4, 40) USING OPERATION_ID 'o-4'",
                );
            }
        }
        (core, g)
    };
    let mut seen = Vec::new();
    for with_others in [false, true] {
        let (core, _g) = build(with_others);
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut txn, PUBLIC_DDL[0]);
        let r = tx(&core, "alice", &mut s, &mut txn, "UPDATE s.t SET v = v + 1");
        let shown = show(&r);
        assert!(r.is_ok(), "{shown}");
        let alice_audit = probe_rows(&core, &mut s, &mut txn, PROBES[0]);
        assert_eq!(alice_audit.0, 3);
        if with_others {
            // COMMIT の前は他テナントから alice の変更が見えず、他テナントの行・監査表は変わらない。
            assert_eq!(
                auto_rows(&core, "bob", "SELECT v FROM s.t ORDER BY id"),
                auto_rows(&core, "carol", "SELECT v FROM s.t ORDER BY id")
            );
            assert_eq!(auto_rows(&core, "bob", "SELECT tg FROM audit"), "[]");
            assert_eq!(auto_rows(&core, "carol", "SELECT tg FROM audit"), "[]");
        }
        tx_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
        if with_others {
            assert_eq!(auto_rows(&core, "bob", "SELECT tg FROM audit"), "[]");
            assert_eq!(auto_rows(&core, "carol", "SELECT tg FROM audit"), "[]");
            assert_ne!(
                auto_rows(&core, "bob", "SELECT v FROM s.t ORDER BY id"),
                auto_rows(&core, "alice", "SELECT v FROM s.t ORDER BY id")
            );
        }
        seen.push((shown, alice_audit, auto_rows(&core, "alice", PROBES[0])));
    }
    // 他テナントの存在・定義の有無で alice の応答（件数・タグ・監査表の内容）が変わらない。
    assert_eq!(seen[0], seen[1]);
}

/// `EXPLAIN ANALYZE UPDATE`・`DELETE` も発火し、拡張クエリ・簡易クエリの両方でオラクルと一致する。
// 0A000 は「拒否が消えたこと」の否定検査にだけ現れる（拒否の固定ではない）。
// intentional: docs/design/rejection-pin-annotation.md
#[test]
fn explain_analyze_fires_triggers_like_the_oracle() {
    let extra = [
        "CREATE TRIGGER a_rec AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION rec()",
        "CREATE TRIGGER b_rec AFTER DELETE ON s.t FOR EACH ROW EXECUTE FUNCTION rec()",
    ];
    let stmts = [
        "EXPLAIN ANALYZE UPDATE s.t SET v = 9 WHERE id = 1",
        "EXPLAIN ANALYZE DELETE FROM s.t WHERE id = 2",
    ];
    let want = observe("explain", false, false, &extra, &stmts);
    for extended in [false, true] {
        let got = observe("explain", true, extended, &extra, &stmts);
        assert_eq!(got.probes, want.probes, "extended={extended}");
        assert_eq!(got.after_rollback, want.after_rollback);
        assert!(
            got.stmts.iter().all(|s| !s.starts_with("0A000")),
            "{:?}",
            got.stmts
        );
        assert_eq!(got.probes[0].0, 2);
    }
}

/// `InterruptScope` が最初の確認点（文の入口の判定・子表の走査の入口）で発火する場合の `57014`: 部分適用は残らず、`ROLLBACK TO` の
/// 後に同じ文が通って件数が絶対値どおりになる。確認点を 0 から全回数まで掃引した位置ごとの固定は
/// `sql3737_walk_interrupt.rs` が担う。
#[test]
fn cancellation_is_57014_without_partial_effects() {
    for (sql, want) in [
        ("UPDATE s.t SET v = v + 1", "UPDATE 3"),
        ("DELETE FROM s.par WHERE id = 1", "DELETE 1"),
        ("DELETE FROM s.t WHERE id >= 1", "DELETE 3"),
    ] {
        let (core, _g) = new_core("sql3737-cancel");
        let mut s = ddl_session();
        for q in SETUP {
            auto(&core, "alice", &mut s, q);
        }
        for q in [
            "CREATE FUNCTION recchild() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, NULL, NULL); RETURN OLD; END $$",
            &trigger("a_rec", "AFTER UPDATE", "s.t", "ROW", "rec"),
            &trigger("b_rec", "AFTER DELETE", "s.t", "ROW", "rec"),
            &trigger("c_chi", "AFTER DELETE", "s.chi", "ROW", "recchild"),
        ] {
            auto(&core, "alice", &mut s, q);
        }
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut txn, PUBLIC_DDL[0]);
        tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT sp");
        let before: Vec<_> = PROBES
            .iter()
            .map(|q| probe_rows(&core, &mut s, &mut txn, q))
            .collect();
        let r = {
            let _scope = InterruptScope::install(Box::new(|| Some(InterruptReason::UserCancel)));
            tx(&core, "alice", &mut s, &mut txn, sql)
        };
        assert_eq!(r.expect_err(sql).wire_code(), "57014", "{sql}");
        assert_eq!(txn.status(), TransactionStatus::Failed, "{sql}");
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
        let after: Vec<_> = PROBES
            .iter()
            .map(|q| probe_rows(&core, &mut s, &mut txn, q))
            .collect();
        assert_eq!(before, after, "{sql}");
        assert_eq!(
            crate::sql3737_common::brief(&tx(&core, "alice", &mut s, &mut txn, sql)),
            want,
            "{sql}"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    }
}

/// 本体が読む表を同じ Tx で DROP した後は、古い定義で通さず、DDL を確定させた世界と同じ SQLSTATE で失敗する。
#[test]
fn body_reading_a_dropped_table_matches_the_committed_drop() {
    let extra = [
        "CREATE TABLE gone (k INTEGER)",
        "CREATE FUNCTION rg() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE c BIGINT; BEGIN SELECT COUNT(*) INTO c FROM gone; RETURN NEW; END $$",
        "CREATE TRIGGER a_rg BEFORE UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION rg()",
    ];
    let stmts = ["DROP TABLE gone", "UPDATE s.t SET v = 0 WHERE id = 1"];
    // DDL を Tx に積む世界は PUBLIC_DDL の後に `DROP TABLE gone` を流す。オラクルは先に確定させる。
    let (core, _g) = new_core("sql3737-drop-tx");
    let (oracle, _go) = new_core("sql3737-drop-oracle");
    let mut got = Vec::new();
    for (c, in_tx) in [(&core, true), (&oracle, false)] {
        let mut s = ddl_session();
        for q in SETUP.iter().chain(extra.iter()) {
            auto(c, "alice", &mut s, q);
        }
        let mut txn = c.new_session_transaction();
        if !in_tx {
            auto(c, "alice", &mut s, stmts[0]);
        }
        tx_ok(c, "alice", &mut s, &mut txn, "BEGIN");
        if in_tx {
            tx_ok(c, "alice", &mut s, &mut txn, stmts[0]);
        }
        let r = tx(c, "alice", &mut s, &mut txn, stmts[1]);
        got.push(show(&r));
        assert!(r.is_err());
        tx_ok(c, "alice", &mut s, &mut txn, "ROLLBACK");
        assert!(
            auto_rows(c, "alice", "SELECT v FROM s.t WHERE id = 1").contains("SignedInteger(1)")
        );
    }
    assert_eq!(got[0], got[1]);
    assert!(got[0].starts_with("42P01"), "{}", got[0]);
}

/// NOT NULL 列への `SET c = NULL` を BEFORE ROW トリガが補正する形（NOT NULL 検査の延期。束縛と同じ読み取り元〔write txn〕を読む
/// `defer_not_null_scope_for_update`。Issue #4019）は、DDL を同じ Tx に積んでも確定させた世界と同じ結果になる。補正するトリガが
/// 無い・補正しない列では `23502` のまま。
// 0A000 は「拒否が消えたこと」の否定検査にだけ現れる（拒否の固定ではない）。
// intentional: docs/design/rejection-pin-annotation.md
#[test]
fn not_null_deferral_follows_before_row_triggers_after_ddl() {
    let fix = [
        "CREATE TABLE s.nn (id BIGINT PRIMARY KEY, x INTEGER NOT NULL, y INTEGER NOT NULL)",
        "INSERT INTO s.nn (id, x, y) VALUES (1, 1, 1) USING OPERATION_ID 'nn1'",
        "CREATE FUNCTION fixnn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.x IS NULL THEN NEW.x := 5; END IF; RETURN NEW; END $$",
        "CREATE TRIGGER a_fix BEFORE UPDATE OF x ON s.nn FOR EACH ROW EXECUTE FUNCTION fixnn()",
    ];
    for stmts in [
        ["UPDATE s.nn SET x = NULL WHERE id = 1"],
        ["UPDATE s.nn SET y = NULL WHERE id = 1"],
        ["UPDATE s.nn SET x = NULL WHERE id = 99"],
    ] {
        let want = observe("nn", false, false, &fix, &stmts);
        for extended in [false, true] {
            let got = observe("nn", true, extended, &fix, &stmts);
            assert_eq!(got.stmts, want.stmts, "{stmts:?} extended={extended}");
            assert_eq!(got.after_rollback, want.after_rollback);
        }
    }
    let ok = observe(
        "nn",
        true,
        false,
        &fix,
        &["UPDATE s.nn SET x = NULL WHERE id = 1"],
    );
    assert!(
        !ok.stmts[0].contains("23502") && !ok.stmts[0].starts_with("0A000"),
        "{:?}",
        ok.stmts
    );
    let bad = observe(
        "nn",
        true,
        false,
        &fix,
        &["UPDATE s.nn SET y = NULL WHERE id = 1"],
    );
    assert!(bad.stmts[0].starts_with("23502"), "{:?}", bad.stmts);
}
