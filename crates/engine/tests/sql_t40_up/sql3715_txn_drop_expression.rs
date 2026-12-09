//! 明示トランザクション内の `ALTER COLUMN ... DROP EXPRESSION`（SQL-80・TABLE-50 (3) のポインタ、Issue #3715。
//! 設計記録: `docs/design/explicit-transaction.md`「#3715 の実装記録」）の結合テスト。同じ文の列を Tx で流した世界と
//! autocommit で順に流した世界を作り、各文の応答と確定後の行・列が一致することを固定する。巻き戻し・SQLSTATE・3 テナントも見る。

use engine::core::EngineCore;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::SqlOutcome;

use crate::sql3746_common::*;

const CREATE_G: &str =
    "CREATE TABLE g (id BIGINT PRIMARY KEY, a BIGINT, b BIGINT GENERATED ALWAYS AS (a * 2) STORED)";
const DROP_EXPR: &str = "ALTER TABLE g ALTER COLUMN b DROP EXPRESSION";
const EXPLICIT_INSERT: &str = "INSERT INTO g (id, a, b) VALUES (2, 1, 99)";

fn world(core: &EngineCore) {
    auto_ok(core, CREATE_G);
    auto_ok(core, "INSERT INTO g (id, a) VALUES (1, 10)");
}

fn dump(core: &EngineCore, tenant: &str) -> String {
    match auto_as(core, tenant, "SELECT * FROM g ORDER BY id LIMIT 1000") {
        Ok(SqlOutcome::Query(q)) => {
            let rows: Vec<Vec<&Cell>> = q.rows.iter().map(|r| r.cells.iter().collect()).collect();
            format!("{:?} {rows:?}", q.columns)
        }
        Ok(_) => "non-query".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

fn brief(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(o) => format!("ok: {o:?}"),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// 文の列を Tx（BEGIN … COMMIT）と autocommit で流し、各文の応答と最終状態が一致することを確かめる。
fn assert_same(label: &str, stmts: &[&str]) {
    let (base, _g1) = new_core("sql3715-base");
    world(&base);
    let want: Vec<String> = stmts
        .iter()
        .map(|s| brief(&auto_as(&base, "alice", s)))
        .collect();
    let (core, _g2) = new_core("sql3715-tx");
    world(&core);
    let (mut session, mut txn) = begin_session(&core, None);
    let got: Vec<String> = stmts
        .iter()
        .map(|s| brief(&tx(&core, &mut session, &mut txn, s)))
        .collect();
    assert_eq!(got, want, "{label}");
    if got.iter().any(|r| !r.starts_with("ok")) {
        return;
    }
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(dump(&core, "alice"), dump(&base, "alice"), "{label}");
}

#[test]
fn accepted_forms_and_followups_match_autocommit() {
    let cases: &[(&str, &[&str])] = &[
        ("single", &[DROP_EXPR]),
        (
            "if exists",
            &["ALTER TABLE g ALTER COLUMN b DROP EXPRESSION IF EXISTS"],
        ),
        (
            "if exists on plain column",
            &["ALTER TABLE g ALTER COLUMN a DROP EXPRESSION IF EXISTS"],
        ),
        (
            "multi",
            &["ALTER TABLE g ADD COLUMN x TEXT, ALTER COLUMN b DROP EXPRESSION"],
        ),
        (
            "multi with drop column",
            &["ALTER TABLE g DROP COLUMN a, ALTER COLUMN b DROP EXPRESSION"],
        ),
        ("explicit insert", &[DROP_EXPR, EXPLICIT_INSERT]),
        (
            "omitted insert",
            &[DROP_EXPR, "INSERT INTO g (id, a) VALUES (2, 1)"],
        ),
        (
            "update dropped col",
            &[DROP_EXPR, "UPDATE g SET b = 5 WHERE id = 1"],
        ),
        (
            "update ref col",
            &[DROP_EXPR, "UPDATE g SET a = 7 WHERE id = 1"],
        ),
        ("drop ref col", &[DROP_EXPR, "ALTER TABLE g DROP COLUMN a"]),
        (
            "rename ref col",
            &[DROP_EXPR, "ALTER TABLE g RENAME COLUMN a TO a2"],
        ),
        (
            "type ref col",
            &[DROP_EXPR, "ALTER TABLE g ALTER COLUMN a TYPE TEXT"],
        ),
        (
            "twice",
            &[
                DROP_EXPR,
                "ALTER TABLE g ALTER COLUMN b DROP EXPRESSION IF EXISTS",
            ],
        ),
    ];
    for (label, stmts) in cases {
        assert_same(label, stmts);
    }
}

/// 失敗する形の SQLSTATE が autocommit と一致する（生成列でない列・無い列・無い表・ビュー）。
#[test]
fn error_codes_match_autocommit() {
    let sqls = [
        "ALTER TABLE g ALTER COLUMN a DROP EXPRESSION",
        "ALTER TABLE g ALTER COLUMN nope DROP EXPRESSION",
        "ALTER TABLE g ALTER COLUMN nope DROP EXPRESSION IF EXISTS",
        "ALTER TABLE nope ALTER COLUMN a DROP EXPRESSION",
        "ALTER TABLE v ALTER COLUMN a DROP EXPRESSION",
    ];
    for sql in sqls {
        let prep = |core: &EngineCore| {
            world(core);
            auto_ok(core, "CREATE VIEW v AS SELECT id, a FROM g");
        };
        let (base, _g1) = new_core("sql3715-err-base");
        prep(&base);
        let want = brief(&auto_as(&base, "alice", sql));
        let (core, _g2) = new_core("sql3715-err-tx");
        prep(&core);
        let (mut session, mut txn) = begin_session(&core, None);
        assert_eq!(
            brief(&tx(&core, &mut session, &mut txn, sql)),
            want,
            "{sql}"
        );
    }
}

/// ROLLBACK・`ROLLBACK TO`・失敗後の復帰で、生成列に戻る（明示値は autocommit と同じ拒否、参照列の更新で再計算）。
#[test]
fn rewinds_restore_the_generated_column() {
    let (base, _gb) = new_core("sql3715-rw-base");
    world(&base);
    let reject = brief(&auto_as(&base, "alice", EXPLICIT_INSERT));
    assert!(reject.starts_with("428C9"), "{reject}");
    let pristine = dump(&base, "alice");

    let (core, _g) = new_core("sql3715-rw-rollback");
    world(&core);
    let (mut s, mut t) = begin_session(&core, None);
    tx_ok(&core, &mut s, &mut t, DROP_EXPR);
    tx_ok(&core, &mut s, &mut t, EXPLICIT_INSERT);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(dump(&core, "alice"), pristine);
    assert_eq!(brief(&auto_as(&core, "alice", EXPLICIT_INSERT)), reject);
    auto_ok(&core, "UPDATE g SET a = 3 WHERE id = 1");
    auto_ok(&base, "UPDATE g SET a = 3 WHERE id = 1");
    assert_eq!(dump(&core, "alice"), dump(&base, "alice"));

    let (core, _g) = new_core("sql3715-rw-savepoint");
    world(&core);
    let (mut s, mut t) = begin_session(&core, None);
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT sp");
    tx_ok(&core, &mut s, &mut t, DROP_EXPR);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO sp");
    assert_eq!(brief(&tx(&core, &mut s, &mut t, EXPLICIT_INSERT)), reject);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO sp");
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    assert_eq!(dump(&core, "alice"), pristine);

    let (core, _g) = new_core("sql3715-rw-failed");
    world(&core);
    let (mut s, mut t) = begin_session(&core, None);
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT sp");
    assert_eq!(
        tx_code(
            &core,
            &mut s,
            &mut t,
            "ALTER TABLE g ALTER COLUMN a DROP EXPRESSION"
        ),
        "55000"
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO sp");
    tx_ok(&core, &mut s, &mut t, DROP_EXPR);
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    auto_ok(&core, EXPLICIT_INSERT);
}

/// 同じ Tx で作った表への DROP EXPRESSION と、COMMIT 前の別セッションからの見え方。
#[test]
fn same_txn_table_and_uncommitted_visibility() {
    let (core, _g) = new_core("sql3715-same-txn");
    let (mut s, mut t) = begin_session(&core, None);
    tx_ok(&core, &mut s, &mut t, CREATE_G);
    tx_ok(&core, &mut s, &mut t, DROP_EXPR);
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "INSERT INTO g (id, a, b) VALUES (1, 1, 5)",
    );
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    assert!(
        dump(&core, "alice").contains('5'),
        "{}",
        dump(&core, "alice")
    );

    let (core, _g) = new_core("sql3715-visibility");
    world(&core);
    let (mut s, mut t) = begin_session(&core, None);
    tx_ok(&core, &mut s, &mut t, DROP_EXPR);
    // 別セッションには生成列のまま見える（または writer 待ちで拒否される）。明示値の書き込みは通らない。
    let other = brief(&auto_as(&core, "alice", EXPLICIT_INSERT));
    assert!(!other.starts_with("ok"), "{other}");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
}

/// 後続文の失敗で ROLLBACK した後は、DROP EXPRESSION も残らない。
#[test]
fn failing_followup_leaves_no_trace() {
    let (core, _g) = new_core("sql3715-atomic");
    world(&core);
    let (mut s, mut t) = begin_session(&core, None);
    tx_ok(&core, &mut s, &mut t, DROP_EXPR);
    assert!(tx(&core, &mut s, &mut t, "INSERT INTO g (id, a) VALUES (1, 1)").is_err());
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    let reject = brief(&auto_as(&core, "alice", EXPLICIT_INSERT));
    assert!(reject.starts_with("428C9"), "{reject}");
}

/// 3 テナント: alice の未確定の変更は bob・carol に見えず、確定後も各テナントは自分の行だけを読み書きする。
#[test]
fn tenants_are_isolated() {
    let (core, _g) = new_core("sql3715-tenants");
    auto_ok_as(&core, "alice", CREATE_G);
    for t in ["alice", "bob", "carol"] {
        auto_ok_as(
            &core,
            t,
            &format!("INSERT INTO g (id, a) VALUES (1, {})", t.len()),
        );
    }
    let bob_before = dump(&core, "bob");
    let carol_before = dump(&core, "carol");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_as(&core, "alice", &mut s, &mut t, "BEGIN").expect("begin");
    tx_as(&core, "alice", &mut s, &mut t, DROP_EXPR).expect("drop expr");
    tx_as(
        &core,
        "alice",
        &mut s,
        &mut t,
        "INSERT INTO g (id, a, b) VALUES (2, 1, 77)",
    )
    .expect("insert");
    assert_eq!(dump(&core, "bob"), bob_before);
    assert_eq!(dump(&core, "carol"), carol_before);
    tx_as(&core, "alice", &mut s, &mut t, "COMMIT").expect("commit");
    assert_eq!(dump(&core, "bob"), bob_before);
    assert_eq!(dump(&core, "carol"), carol_before);
    assert!(dump(&core, "alice").contains("77"));
    // 越境の UPDATE・DELETE は bob の行にしか効かず、alice の 2 行目は変わらない。
    auto_ok_as(&core, "bob", "UPDATE g SET a = 99 WHERE id = 2");
    auto_ok_as(&core, "bob", "DELETE FROM g WHERE id = 2");
    assert_eq!(dump(&core, "bob"), bob_before);
    assert!(dump(&core, "alice").contains("77"));
    assert_eq!(dump(&core, "carol"), carol_before);
}

/// SCHEMA 配下の表: 生成列でない列は autocommit と同じ `55000`、`IF EXISTS` は no-op、生成列は通常の列になる。
#[test]
fn schema_scoped_table_matches_autocommit() {
    let prep = |core: &EngineCore| {
        auto_ok(core, "CREATE SCHEMA s");
        auto_ok(
            core,
            "CREATE TABLE s.g (id BIGINT PRIMARY KEY, a BIGINT, b BIGINT GENERATED ALWAYS AS (a * 2) STORED)",
        );
    };
    for sql in [
        "ALTER TABLE s.g ALTER COLUMN a DROP EXPRESSION",
        "ALTER TABLE s.g ALTER COLUMN a DROP EXPRESSION IF EXISTS",
        "ALTER TABLE s.g ALTER COLUMN b DROP EXPRESSION",
    ] {
        let (base, _g1) = new_core("sql3715-schema-base");
        prep(&base);
        let want = brief(&auto_as(&base, "alice", sql));
        let (core, _g2) = new_core("sql3715-schema-tx");
        prep(&core);
        let (mut s, mut t) = begin_session(&core, None);
        assert_eq!(brief(&tx(&core, &mut s, &mut t, sql)), want, "{sql}");
    }
    let (core, _g) = new_core("sql3715-schema-commit");
    prep(&core);
    let (mut s, mut t) = begin_session(&core, None);
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "ALTER TABLE s.g ALTER COLUMN b DROP EXPRESSION",
    );
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    auto_ok(&core, "INSERT INTO s.g (id, a, b) VALUES (1, 1, 99)");
}

/// 拡張クエリ: DROP EXPRESSION の後に Parse した INSERT・UPDATE は、autocommit と同じく通常の列として扱われる。
#[test]
fn extended_statements_follow_the_new_schema() {
    let (core, _g) = new_core("sql3715-ext");
    world(&core);
    let (mut s, mut t) = begin_session(&core, None);
    tx_ok(&core, &mut s, &mut t, DROP_EXPR);
    let r = ext(&core, "alice", &mut s, &mut t, EXPLICIT_INSERT);
    assert!(r.is_ok(), "{}", brief(&r));
    let r = ext(
        &core,
        "alice",
        &mut s,
        &mut t,
        "UPDATE g SET b = 5 WHERE id = 1",
    );
    assert!(r.is_ok(), "{}", brief(&r));
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    assert!(
        dump(&core, "alice").contains("99"),
        "{}",
        dump(&core, "alice")
    );
}
