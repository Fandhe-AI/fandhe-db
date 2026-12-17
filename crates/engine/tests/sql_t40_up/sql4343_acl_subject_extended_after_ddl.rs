//! ACL の対象（束縛済みで所有者相当でない主体）が DDL 済みの Tx で拡張クエリを流す経路の結合テスト
//! （SQL-80・SQL-40 のポインタ、Issue #4343。親 #3533。設計記録: `docs/design/explicit-transaction.md` の「#4343 の実装記録」）。
//!
//! 所有者（運用者権限つきの束縛ロール `ra`）が同じ `SessionTransaction` へ DDL を積み、ACL の対象 `rb` が後続文を流す
//! （1 接続 1 主体の実接続では起こらない、テスト上の形。`sql3724_*` と同じ手本）。拡張クエリは wire-server と同じ順
//! （`sql3744_owner_equivalent_extended_after_ddl::wire_ext`）で流し、簡易クエリと、同じ DDL を autocommit で先に確定させた
//! 世界の Tx（基準）と、結果・Tx の状態・COMMIT 後の行の絶対値を比べる。越境は alice・bob・carol の 3 テナントで確かめる。

use std::sync::Arc;

use engine::core::EngineCore;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;

use crate::sql3737_common::rows_text;
use crate::sql3737_txn_update_delete_triggers::{
    auto, auto_rows, ctx, ddl_session_for, new_core, tx,
};
use crate::sql3744_owner_equivalent_extended_after_ddl::wire_ext;
use crate::temp_db::CleanupGuard;

const READ: &str = "SELECT id, a FROM t ORDER BY id";

/// 世界。ロール ID は通し番号（alice の `ra`=1・`rb`=2・`grp`=3、bob の `ra`=4・`rb`=5、carol の `ra`=6・`rb`=7）で、
/// `others` の有無でロールの採番を変えない。`others` は bob・carol が同名の表 `t`・SCHEMA `s` を持つ世界。
fn world(label: &str, others: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    for (tenant, roles) in [
        ("alice", &["ra", "rb", "grp"][..]),
        ("bob", &["ra", "rb"][..]),
        ("carol", &["ra", "rb"][..]),
    ] {
        let mut op = ddl_session_for(tenant);
        for r in roles {
            auto(&core, tenant, &mut op, &format!("CREATE ROLE {r}"));
        }
    }
    let mut op = ddl_session_for("alice");
    let mut own = owner();
    for q in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, v INTEGER)",
        "INSERT INTO t (id, a, v) VALUES (1, 10, 100)",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON t TO rb",
        "CREATE TABLE td (n INTEGER)",
        "INSERT INTO td (n) VALUES (7)",
        "CREATE TABLE tg (n INTEGER)",
        "INSERT INTO tg (n) VALUES (8)",
        "GRANT SELECT ON tg TO grp",
        "GRANT grp TO rb",
    ] {
        let who = if q.starts_with("GRANT") {
            &mut own
        } else {
            &mut op
        };
        auto(&core, "alice", who, q);
    }
    if others {
        for tenant in ["bob", "carol"] {
            let mut op = ddl_session_for(tenant);
            for q in [
                "CREATE TABLE @_t (id INTEGER PRIMARY KEY, a INTEGER, v INTEGER)",
                "INSERT INTO @_t (id, a, v) VALUES (1, 99, 99)",
                "CREATE TABLE @_td (n INTEGER)",
                "CREATE SCHEMA s",
            ] {
                auto(&core, tenant, &mut op, &q.replace('@', tenant));
            }
        }
    }
    (core, g)
}

fn owner() -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    s.bind_role_ids(1, 1);
    s.allow_ddl();
    s
}

fn subject() -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    s.bind_role_ids(2, 2);
    s
}

/// 結果の簡約表示（成功は件数・行、失敗は `<SQLSTATE>: <文言>`）に Tx の状態を付ける。
fn show(r: &Result<SqlOutcome, SqlSurfaceError>, t: &SessionTransaction<'_>) -> String {
    let body = match r {
        Ok(SqlOutcome::Query(q)) => format!("ok SELECT {} [{}]", q.rows.len(), rows_text(q)),
        Ok(SqlOutcome::Update(o)) => format!("ok UPDATE {}", o.rows_affected),
        Ok(SqlOutcome::Delete(o)) => format!("ok DELETE {}", o.rows_affected),
        Ok(other) => {
            let d = format!("{other:?}");
            let name: String = d.chars().take_while(|c| c.is_alphanumeric()).collect();
            format!("ok {name}")
        }
        Err(e) => format!("{}: {e}", e.wire_code()),
    };
    format!("{body} [{:?}]", t.status())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Path {
    Simple,
    Ext,
}

/// DDL（`ddl`）を同じ Tx に積む（`in_tx`）か autocommit で先に確定させて（基準）から、主体が `stmt` を `path` で流す。
/// 応答・Tx の状態・COMMIT 後の行（`READ`）を 1 つの文字列にして返す。
fn run(label: &str, others: bool, ddl: &[&str], in_tx: bool, path: Path, stmt: &str) -> String {
    let (core, _g) = world(label, others);
    let mut own = owner();
    let mut sub = subject();
    if !in_tx {
        for d in ddl {
            auto(&core, "alice", &mut own, d);
        }
    }
    let mut t = core.new_session_transaction();
    tx(&core, "alice", &mut own, &mut t, "BEGIN").expect("begin");
    if in_tx {
        for d in ddl {
            tx(&core, "alice", &mut own, &mut t, d).unwrap_or_else(|e| panic!("{d}: {e:?}"));
        }
    }
    let r = match path {
        Path::Simple => tx(&core, "alice", &mut sub, &mut t, stmt),
        Path::Ext => wire_ext(&core, "alice", &mut sub, &mut t, stmt, 1),
    };
    let out = show(&r, &t);
    let committed = if r.is_ok() {
        tx(&core, "alice", &mut own, &mut t, "COMMIT").expect("commit");
        auto_rows(&core, "alice", READ)
    } else {
        let _ = tx(&core, "alice", &mut own, &mut t, "ROLLBACK");
        auto_rows(&core, "alice", READ)
    };
    format!("{out} => {committed}")
}

const STMTS: [&str; 4] = [
    "SELECT id, a FROM t ORDER BY id",
    "INSERT INTO t (id, a, v) VALUES (9, 1, 1) USING OPERATION_ID 'op-4343-ins'",
    "UPDATE t SET a = 2 WHERE id = 1",
    "DELETE FROM t WHERE id = 1",
];

const PLAIN_DDLS: [&[&str]; 3] = [
    &["ALTER TABLE t ADD COLUMN w INTEGER"],
    &["CREATE INDEX t_v ON t (v)"],
    &[
        "ALTER TABLE t ADD COLUMN w INTEGER",
        "CREATE INDEX t_w ON t (w)",
    ],
];

/// 表・索引・列の DDL の後、ACL の対象の拡張クエリは受理され、結果・Tx の状態・COMMIT 後の行が簡易クエリ・基準と一致する。
#[test]
fn acl_subject_extended_after_plain_ddl_matches_simple_and_the_oracle() {
    for (di, ddl) in PLAIN_DDLS.iter().enumerate() {
        for (si, stmt) in STMTS.iter().enumerate() {
            let label = format!("sql4343-plain-{di}-{si}");
            let want = run(&format!("{label}-o"), false, ddl, false, Path::Ext, stmt);
            assert!(want.starts_with("ok "), "{label}: {want}");
            for path in [Path::Ext, Path::Simple] {
                let got = run(&format!("{label}-{path:?}"), false, ddl, true, path, stmt);
                assert_eq!(got, want, "{label} {path:?}");
            }
        }
    }
}

/// 3 テナント: 他テナントが同名の表・SCHEMA を持つ世界と持たない世界で、alice の応答・Tx の状態・COMMIT 後の行が変わらない。
#[test]
fn other_tenants_neither_change_the_response_nor_are_changed() {
    for (si, stmt) in STMTS.iter().enumerate() {
        let ddl: &[&str] = &["ALTER TABLE t ADD COLUMN w INTEGER"];
        for path in [Path::Ext, Path::Simple] {
            let alone = run(&format!("sql4343-ten-a-{si}"), false, ddl, true, path, stmt);
            let shared = run(&format!("sql4343-ten-b-{si}"), true, ddl, true, path, stmt);
            assert_eq!(alone, shared, "{stmt} {path:?}");
        }
    }
    // 未確定の DDL・行は、他テナントと alice の別セッションから見えない。COMMIT の後は alice だけに見える。
    let (core, _g) = world("sql4343-ten-vis", true);
    let mut own = owner();
    let mut sub = subject();
    let mut t = core.new_session_transaction();
    tx(&core, "alice", &mut own, &mut t, "BEGIN").expect("begin");
    tx(
        &core,
        "alice",
        &mut own,
        &mut t,
        "ALTER TABLE t ADD COLUMN w INTEGER",
    )
    .expect("ddl");
    let r = wire_ext(
        &core,
        "alice",
        &mut sub,
        &mut t,
        "INSERT INTO t (id, a, v, w) VALUES (9, 1, 1, 5) USING OPERATION_ID 'op-4343-vis'",
        1,
    );
    assert!(r.is_ok(), "{}", show(&r, &t));
    for tenant in ["alice", "bob", "carol"] {
        let w = auto_rows(&core, tenant, "SELECT w FROM t");
        assert!(w.starts_with("42703"), "{tenant}: {w}");
    }
    tx(&core, "alice", &mut own, &mut t, "COMMIT").expect("commit");
    assert!(auto_rows(&core, "alice", "SELECT w FROM t WHERE id = 9").contains('5'));
    for tenant in ["bob", "carol"] {
        // 列は確定したが、bob・carol は alice の行を持たない（行は空）。
        assert_eq!(
            auto_rows(&core, tenant, "SELECT w FROM t"),
            "[]",
            "{tenant}"
        );
        let own_rows = auto_rows(&core, tenant, &format!("SELECT a FROM {tenant}_t"));
        assert!(own_rows.contains("99"), "{tenant}: {own_rows}");
    }
}

/// 同じ Tx の `GRANT` の後は通り、確定済みに付与の無い表も同じ Tx の `GRANT` で拡張クエリが通る（基準と一致）。付与なしは `42501`。
#[test]
fn grant_in_the_same_tx_is_followed_and_ungranted_stays_denied() {
    let ddl: &[&str] = &["GRANT SELECT ON td TO rb"];
    let stmt = "SELECT n FROM td";
    let want = run("sql4343-g-o", false, ddl, false, Path::Ext, stmt);
    assert!(want.starts_with("ok SELECT 1 [7]"), "{want}");
    for path in [Path::Ext, Path::Simple] {
        let got = run("sql4343-g-s", false, ddl, true, path, stmt);
        assert_eq!(got, want, "{path:?}");
    }
    // 付与なし（同じ Tx では別の表にだけ付与する）は、基準と同じ `42501`（名前を含まない）。
    let other: &[&str] = &["GRANT SELECT ON tg TO rb"];
    let denied_base = run("sql4343-gd-o", false, other, false, Path::Ext, stmt);
    let denied_ext = run("sql4343-gd-e", false, other, true, Path::Ext, stmt);
    assert!(
        denied_base.starts_with("42501: permission denied for relation ["),
        "{denied_base}"
    );
    assert_eq!(denied_ext, denied_base);
}

/// 権限の DDL だけの Tx で同じ Tx の `REVOKE` の後は、拡張・簡易クエリとも基準と同じ `42501`（古い付与で通らない）。
#[test]
fn revoke_in_the_same_tx_never_leaves_the_stale_privilege_usable() {
    let ddl: &[&str] = &["REVOKE SELECT ON t FROM rb"];
    let stmt = "SELECT id, a FROM t ORDER BY id";
    let base = run("sql4343-r-o", false, ddl, false, Path::Ext, stmt);
    assert!(
        base.starts_with("42501: permission denied for relation ["),
        "{base}"
    );
    let ext = run("sql4343-r-e", false, ddl, true, Path::Ext, stmt);
    // 拒否は同じ SQLSTATE・文言・COMMIT 後の行。Tx の状態は DDL を積んだ Tx のほうが厳しい（`Failed`）。
    let strip = |s: &str| {
        s.replacen("[Failed]", "[X]", 1)
            .replacen("[InTransaction]", "[X]", 1)
    };
    assert_eq!(strip(&ext), strip(&base));
    let simple = run("sql4343-r-s", false, ddl, true, Path::Simple, stmt);
    assert_eq!(strip(&simple), strip(&base));
}

/// Parse と Execute の間の同じ Tx の `REVOKE`（表への付与・メンバーシップ）が、Bind・Describe(S) の再検査に効く。
#[test]
fn revoke_between_parse_and_bind_is_reflected() {
    for (name, table, revoke) in [
        ("direct", "t", "REVOKE SELECT ON t FROM rb"),
        ("membership", "tg", "REVOKE grp FROM rb"),
    ] {
        let (core, _g) = world(&format!("sql4343-win-{name}"), false);
        let mut own = owner();
        let sub = subject();
        let mut t = core.new_session_transaction();
        tx(&core, "alice", &mut own, &mut t, "BEGIN").expect("begin");
        let sql = format!("SELECT * FROM {table}");
        let prepared = Arc::new(
            core.parse_sql_prepared_with_declared_in_txn(&sub, &t, &sql, &[])
                .expect("parse before the revoke"),
        );
        tx(&core, "alice", &mut own, &mut t, revoke).expect("revoke");
        let described = core.describe_prepared_in_txn(&sub, &t, &prepared);
        let described = described.expect_err("describe after the revoke");
        assert_eq!(described.wire_code(), "42501", "{name}");
        let bound = core
            .refresh_prepared_in_txn(&sub, &t, &prepared)
            .and_then(|r| core.bind_refreshed_in_txn(&sub, &t, &r, &[]));
        let bound = bound.expect_err("bind after the revoke");
        assert_eq!(bound.wire_code(), "42501", "{name}");
        assert_eq!(
            bound.to_string(),
            "permission denied for relation",
            "{name}"
        );
        let _ = tx(&core, "alice", &mut own, &mut t, "ROLLBACK");
    }
}

/// 同じ Tx で所有者が作った表への参照は、付与が無くても committed の `ALTER DEFAULT PRIVILEGES` で付与済みでも `42P01`
/// （意図的な拒否。確定済みカタログは存在の照合にだけ使い、受理には使わない）。簡易・拡張とも同じ。
// intentional: docs/design/explicit-transaction.md
#[test]
fn table_created_in_the_same_tx_stays_undefined_for_an_acl_subject() {
    for default_privileges in [false, true] {
        for path in [Path::Simple, Path::Ext] {
            let (core, _g) = world(&format!("sql4343-new-{default_privileges}-{path:?}"), false);
            let mut own = owner();
            let mut sub = subject();
            if default_privileges {
                auto(
                    &core,
                    "alice",
                    &mut own,
                    "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO rb",
                );
            }
            let mut t = core.new_session_transaction();
            tx(&core, "alice", &mut own, &mut t, "BEGIN").expect("begin");
            tx(
                &core,
                "alice",
                &mut own,
                &mut t,
                "CREATE TABLE tn (n INTEGER)",
            )
            .expect("ddl");
            let r = match path {
                Path::Simple => tx(&core, "alice", &mut sub, &mut t, "SELECT n FROM tn"),
                Path::Ext => wire_ext(&core, "alice", &mut sub, &mut t, "SELECT n FROM tn", 1),
            };
            let e = r.expect_err("created in this Tx");
            assert_eq!(e.wire_code(), "42P01", "{default_privileges} {path:?}");
            assert_eq!(
                e.to_string(),
                "undefined table: tn",
                "{default_privileges} {path:?}"
            );
            let _ = tx(&core, "alice", &mut own, &mut t, "ROLLBACK");
        }
    }
}

/// 受理しない形（DDL の種別の混在）は固定文言の `0A000` で、名前・テナント名・件数を含まない。
// tracked: #4345
#[test]
fn rejected_forms_use_a_fixed_message_without_names() {
    let (core, _g) = world("sql4343-fixed", true);
    let mut own = owner();
    let mut sub = subject();
    let mut t = core.new_session_transaction();
    tx(&core, "alice", &mut own, &mut t, "BEGIN").expect("begin");
    tx(
        &core,
        "alice",
        &mut own,
        &mut t,
        "ALTER TABLE t ADD COLUMN w INTEGER",
    )
    .expect("ddl");
    tx(&core, "alice", &mut own, &mut t, "GRANT SELECT ON td TO rb").expect("grant");
    let r = wire_ext(&core, "alice", &mut sub, &mut t, "SELECT n FROM td", 1);
    let e = r.expect_err("mixed kinds stay closed");
    assert_eq!(e.wire_code(), "0A000");
    let text = e.to_string();
    for banned in ["td", "alice", "bob", "carol", "rb"] {
        assert!(
            !text.split_whitespace().any(|w| w == banned),
            "{banned}: {text}"
        );
    }
    let _ = tx(&core, "alice", &mut own, &mut t, "ROLLBACK");
}

/// 巻き戻し: `ROLLBACK TO` の後は、戻った先の状態の ACL で判定する（`REVOKE` の前へ戻せば通り、後へ戻せば落ちる）。
#[test]
fn rollback_to_restores_the_acl_decision() {
    let (core, _g) = world("sql4343-sp", false);
    let mut own = owner();
    let mut sub = subject();
    let mut t = core.new_session_transaction();
    for q in [
        "BEGIN",
        "ALTER TABLE t ADD COLUMN w INTEGER",
        "SAVEPOINT before_revoke",
        "REVOKE SELECT ON t FROM rb",
        "SAVEPOINT after_revoke",
    ] {
        tx(&core, "alice", &mut own, &mut t, q).unwrap_or_else(|e| panic!("{q}: {e:?}"));
    }
    let denied = wire_ext(&core, "alice", &mut sub, &mut t, "SELECT id FROM t", 1);
    assert_eq!(denied.expect_err("after the revoke").wire_code(), "42501");
    tx(
        &core,
        "alice",
        &mut own,
        &mut t,
        "ROLLBACK TO before_revoke",
    )
    .expect("rollback to");
    let ok = wire_ext(&core, "alice", &mut sub, &mut t, "SELECT id FROM t", 1);
    assert!(ok.is_ok(), "{}", show(&ok, &t));
    let _ = tx(&core, "alice", &mut own, &mut t, "ROLLBACK");
    let _ = ctx("alice");
}
