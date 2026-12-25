//! 自動コミットの共有スナップショットの対象経路（Issue #4308。SQL-40・RLS-12 のポインタ。設計は
//! `docs/design/schema-tenant-namespace.md`「共有点を使わない経路」）の単体テスト。
//!
//! 点を開いた後に別接続の DDL・行の追加が入る競合は wire 越しに決定的に起こせないため、ここで固定する。

use super::recreated_table_identity_tests::{bound, ctx, exec_rows, fx, prepare_read, Fx};
use super::{AutocommitReadPoint, EngineCore, ParsedSql};
use crate::sql::mode::SessionState;

fn parse(f: &Fx, s: &SessionState, sql: &str) -> ParsedSql {
    let txn = f.core.new_session_transaction();
    prepare_read(f, s, &txn, sql).1
}

/// 静的な `EXPLAIN`（JSON の包みを含む）は固定できる。VERBOSE（2 回読む）・`EXPLAIN ANALYZE` は固定しない。
#[test]
fn autocommit_pin_classification_of_explain_forms() {
    let f = fx("readpoint-classify");
    f.admin_run("GRANT SELECT, INSERT, UPDATE ON ca TO alice");
    let s = bound(f.alice, false);
    for sql in [
        "EXPLAIN SELECT n FROM ca LIMIT 5",
        "EXPLAIN (FORMAT JSON) SELECT n FROM ca LIMIT 5",
    ] {
        assert!(EngineCore::pinnable_read(&parse(&f, &s, sql)), "{sql}");
    }
    for sql in [
        "EXPLAIN (VERBOSE) SELECT n FROM ca LIMIT 5",
        "EXPLAIN ANALYZE SELECT n FROM ca LIMIT 5",
        "EXPLAIN INSERT INTO ca (id, embedding, n) VALUES (1, '[1,2]', 1)",
        "UPDATE ca SET n = n WHERE n > 0",
    ] {
        let p = f
            .core
            .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
            .expect(sql);
        let txn = f.core.new_session_transaction();
        let parsed = f.core.bind_refreshed_in_txn(&s, &txn, &p, &[]).expect(sql);
        assert!(!EngineCore::pinnable_read(&parsed), "{sql}");
    }
}

/// 静的な `EXPLAIN` の Execute は、ゲートと同じ点で読む。点の後に表が消えても、点つきなら計画を返し、
/// 点なしなら最新を読んで `42P01`。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 共有点を使わない経路（Issue #4308）。点なしの最新の読み取りは、消えた表を `42P01` で拒否する
#[test]
fn autocommit_static_explain_reads_the_pinned_point() {
    for sql in [
        "EXPLAIN SELECT n FROM ca LIMIT 5",
        "EXPLAIN (FORMAT JSON) SELECT n FROM ca LIMIT 5",
    ] {
        let f = fx("readpoint-explain");
        f.admin_run("GRANT SELECT ON ca TO alice");
        let mut s = bound(f.alice, false);
        let mut txn = f.core.new_session_transaction();
        let stmt = prepare_read(&f, &s, &txn, sql);
        let point = f.core.open_autocommit_read_point(&s, &txn).expect("point");
        f.admin_run("DROP TABLE ca");
        macro_rules! run {
            ($point:expr) => {
                f.core.execute_prepared_in_txn_expecting_at(
                    &ctx(),
                    &mut s,
                    &mut txn,
                    &stmt.0,
                    &stmt.1,
                    None,
                    $point,
                )
            };
        }
        let r = run!(point);
        assert!(r.is_ok(), "{sql}: {:?}", r.err());
        let e = run!(AutocommitReadPoint::empty()).expect_err(sql);
        assert_eq!(e.wire_code(), "42P01", "{sql}");
        assert!(!e.to_string().contains('#'));
    }
}

/// 書き込み文は点ではなく writer の時点で読む。点の後に増えた行も更新の対象になる。
#[test]
fn autocommit_write_reads_the_writer_not_the_point() {
    let f = fx("readpoint-write");
    f.admin_run("GRANT SELECT, UPDATE ON ca TO alice");
    f.admin_run("INSERT INTO ca (id, embedding, n) VALUES (1, '[1,2]', 1)");
    let mut s = bound(f.alice, false);
    let mut txn = f.core.new_session_transaction();
    let sql = "UPDATE ca SET n = n WHERE n > 0";
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
        .expect("parse");
    let parsed = f
        .core
        .bind_refreshed_in_txn(&s, &txn, &prepared, &[])
        .expect("bind");
    assert!(!EngineCore::pinnable_read(&parsed));
    let point = f.core.open_autocommit_read_point(&s, &txn).expect("point");
    f.admin_run("INSERT INTO ca (id, embedding, n) VALUES (2, '[1,2]', 2)");
    let out = f
        .core
        .execute_prepared_in_txn_expecting_at(
            &ctx(),
            &mut s,
            &mut txn,
            &prepared,
            &parsed,
            None,
            point,
        )
        .expect("execute");
    match out {
        crate::sql::SqlOutcome::Update(u) => assert_eq!(u.rows_affected, 2),
        other => panic!("unexpected outcome {other:?}"),
    }
}

/// `nextval` を含む走査は暗黙の write Tx で読むので、点を使わず点より新しい行を見る。
#[test]
fn autocommit_session_routine_statement_reads_the_implicit_writer() {
    let f = fx("readpoint-routine");
    f.admin_run("CREATE SEQUENCE q");
    f.admin_run("GRANT SELECT ON ca TO alice");
    f.admin_run("GRANT USAGE ON SEQUENCE q TO alice");
    f.admin_run("INSERT INTO ca (id, embedding, n) VALUES (1, '[1,2]', 1)");
    let mut s = bound(f.alice, false);
    let mut txn = f.core.new_session_transaction();
    let stmt = prepare_read(&f, &s, &txn, "SELECT nextval('q') FROM ca");
    assert!(EngineCore::calls_session_routine(&s, &stmt.1));
    let point = f.core.open_autocommit_read_point(&s, &txn).expect("point");
    f.admin_run("INSERT INTO ca (id, embedding, n) VALUES (2, '[1,2]', 2)");
    assert_eq!(exec_rows(&f, &mut s, &mut txn, &stmt, point), 2);
}

/// 関数スキャンのビュー（`SELECT ... FROM f()`）は `calls_session_routine` に入り、点を張らずに入口で手放す。
/// 暗黙の write Tx で読むので、点より新しい行が見える。
#[test]
fn autocommit_function_scan_view_skips_the_pin_and_reads_the_implicit_writer() {
    use super::autocommit_read_point::PinnedReadScope;
    use crate::sql::allowlist::Statement;

    let f = fx("readpoint-fnscan");
    f.admin_run("GRANT SELECT ON ca TO alice");
    f.admin_run("INSERT INTO ca (id, embedding, n) VALUES (1, '[1,2]', 1)");
    f.admin_run("CREATE FUNCTION sf() RETURNS SETOF BIGINT LANGUAGE sql AS $$ SELECT n FROM ca $$");
    let mut s = bound(f.alice, false);
    f.core.load_session_udfs(&ctx(), &mut s).expect("load");
    let mut txn = f.core.new_session_transaction();
    let stmt = prepare_read(&f, &s, &txn, "SELECT * FROM sf()");

    // 分類: 関数スキャンのビューで、固定できる読み取り文だが、ルーチン呼び出しとして点を使わない。
    match &stmt.1 {
        ParsedSql::Statement(Statement::BufferedView(v)) => {
            assert!(EngineCore::is_function_scan_view(v));
        }
        other => panic!("unexpected parsed form {other:?}"),
    }
    assert!(EngineCore::pinnable_read(&stmt.1));
    assert!(EngineCore::calls_session_routine(&s, &stmt.1));

    // 入口で点を手放す。対照の通常の読み取りは点を固定する。
    {
        let point = f.core.open_autocommit_read_point(&s, &txn).expect("point");
        assert!(point.is_open());
        let _pin = PinnedReadScope::enter(&f.core, &s, &stmt.1, point);
        assert!(f.core.with_pinned_snapshot(|_| ()).is_none());
    }
    {
        let plain = prepare_read(&f, &s, &txn, "SELECT n FROM ca LIMIT 5");
        let point = f.core.open_autocommit_read_point(&s, &txn).expect("point");
        assert!(point.is_open());
        let _pin = PinnedReadScope::enter(&f.core, &s, &plain.1, point);
        assert!(f.core.with_pinned_snapshot(|_| ()).is_some());
    }

    // 実行は暗黙の writer の時点で読む。
    let point = f.core.open_autocommit_read_point(&s, &txn).expect("point");
    assert!(point.is_open());
    f.admin_run("INSERT INTO ca (id, embedding, n) VALUES (2, '[1,2]', 2)");
    assert_eq!(exec_rows(&f, &mut s, &mut txn, &stmt, point), 2);
}

/// 関数 EXECUTE の拒否集合は「点の時点」と「最新」の和集合。点の後の `REVOKE` も、点の時点で未付与の関数も拒否する。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 共有点を使わない経路（Issue #4308）。関数 EXECUTE の拒否集合は点と最新の和集合で、通る集合を広げない
#[test]
fn autocommit_function_acl_is_checked_at_the_pin_and_latest() {
    let f = fx("readpoint-fnacl");
    f.admin_run("GRANT SELECT ON ca TO alice");
    f.admin_run("INSERT INTO ca (id, embedding, n) VALUES (1, '[1,2]', 1)");
    f.admin_run("CREATE FUNCTION plus1(x) AS x + 1");
    let mut s = bound(f.alice, false);
    f.core.load_session_udfs(&ctx(), &mut s).expect("load");
    let mut txn = f.core.new_session_transaction();
    let stmt = prepare_read(&f, &s, &txn, "SELECT plus1(n) FROM ca LIMIT 5");
    macro_rules! code {
        ($point:expr) => {
            f.core
                .execute_prepared_in_txn_expecting_at(
                    &ctx(),
                    &mut s,
                    &mut txn,
                    &stmt.0,
                    &stmt.1,
                    None,
                    $point,
                )
                .map(|_| ())
                .map_err(|e| {
                    assert!(!e.to_string().contains('#'));
                    e.wire_code()
                })
        };
    }
    assert_eq!(code!(AutocommitReadPoint::empty()), Ok(()));

    // 点を開いた後の REVOKE は、最新側で拒否する。
    let point = f.core.open_autocommit_read_point(&s, &txn).expect("point");
    f.admin_run("REVOKE EXECUTE ON FUNCTION plus1 FROM PUBLIC");
    assert_eq!(code!(point), Err("42501"));

    // 点の時点で未付与なら、後の GRANT があっても点側で拒否する。点なしの最新は通る。
    let point = f.core.open_autocommit_read_point(&s, &txn).expect("point");
    f.admin_run("GRANT EXECUTE ON FUNCTION plus1 TO PUBLIC");
    assert_eq!(code!(point), Err("42501"));
    assert_eq!(code!(AutocommitReadPoint::empty()), Ok(()));
}

/// `current_schema` 系の束縛でやり直す 2 回目も、固定した点を読む。点の後に増えた行は見えない。
#[test]
fn autocommit_schema_fn_retry_reads_the_pinned_point() {
    let f = fx("readpoint-schemafn");
    f.admin_run("GRANT SELECT ON ca TO alice");
    f.admin_run("INSERT INTO ca (id, embedding, n) VALUES (1, '[1,2]', 1)");
    let mut s = bound(f.alice, false);
    let mut txn = f.core.new_session_transaction();
    let stmt = prepare_read(&f, &s, &txn, "SELECT current_schema() FROM ca LIMIT 5");
    let point = f.core.open_autocommit_read_point(&s, &txn).expect("point");
    f.admin_run("INSERT INTO ca (id, embedding, n) VALUES (2, '[1,2]', 2)");
    assert_eq!(exec_rows(&f, &mut s, &mut txn, &stmt, point), 1);
}
