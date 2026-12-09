//! 明示トランザクション内の SCHEMA 配下の `ALTER TABLE`（SQL-80・TABLE-27 のポインタ、Issue #3747。設計記録:
//! `docs/design/explicit-transaction.md`「#3747 の実装記録」）の結合テスト。受理する形ごとに、同じ文を autocommit で
//! 流した世界（基準）と、結果・SQLSTATE・確定後の行が一致することを固定する。対象外の形の固定文言の `0A000`、
//! 巻き戻し、別セッションの `DROP SCHEMA`、3 テナントの越境、`search_path` による `public` 同名表への非越境も見る。
//! 部品は `sql3746_common` を共有する。

use engine::core::EngineCore;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::SqlOutcome;

use crate::sql3746_common::*;

/// SCHEMA `s` と、3 行（id=1..3）を持つ `s.t` を作る。
fn world(core: &EngineCore) {
    auto_ok(core, "CREATE SCHEMA s");
    auto_ok(core, CREATE_ST);
    for i in 1..=3 {
        auto_ok(
            core,
            &format!("INSERT INTO s.t (id, body) VALUES ({i}, 'b{i}') USING OPERATION_ID 'w{i}'"),
        );
    }
}

/// 結果の簡約表示（成功は `ok:` に続けて結果のデバッグ表示、失敗は SQLSTATE と文言）。
fn brief(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(o) => format!("ok: {o:?}"),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// `SELECT * FROM s.t ORDER BY id` の全セルのデバッグ表示（autocommit。表が無ければ SQLSTATE）。
fn dump(core: &EngineCore) -> String {
    match auto_as(core, "alice", "SELECT * FROM s.t ORDER BY id LIMIT 1000") {
        Ok(SqlOutcome::Query(q)) => {
            let rows: Vec<Vec<&Cell>> = q.rows.iter().map(|r| r.cells.iter().collect()).collect();
            format!("{:?} {rows:?}", q.columns)
        }
        Ok(_) => "non-query".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

/// 受理する形。基準の autocommit と Tx 内で、結果・確定後の表の中身が一致する（成功する形も失敗する形も）。
#[test]
fn accepted_shapes_match_autocommit() {
    let shapes = [
        "ALTER TABLE s.t ADD COLUMN c1 TEXT",
        "ALTER TABLE s.t ADD COLUMN c2 INTEGER DEFAULT 7",
        "ALTER TABLE s.t ADD COLUMN c3 INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE s.t ADD COLUMN c4 INTEGER NOT NULL",
        "ALTER TABLE s.t ADD COLUMN IF NOT EXISTS body TEXT",
        "ALTER TABLE s.t ADD COLUMN IF NOT EXISTS c5 TEXT",
        "ALTER TABLE s.t DROP COLUMN body",
        "ALTER TABLE s.t DROP COLUMN IF EXISTS nosuch",
        "ALTER TABLE s.t DROP COLUMN nosuch",
        "ALTER TABLE s.t ALTER COLUMN body SET NOT NULL",
        "ALTER TABLE s.t ALTER COLUMN body DROP NOT NULL",
        "ALTER TABLE s.t ALTER COLUMN body SET DEFAULT 'z'",
        "ALTER TABLE s.t ALTER COLUMN body DROP DEFAULT",
        "ALTER TABLE s.t ALTER COLUMN body DROP EXPRESSION",
        "ALTER TABLE s.t ALTER COLUMN body DROP EXPRESSION IF EXISTS",
        "ALTER TABLE s.t ALTER COLUMN nosuch DROP EXPRESSION",
        "ALTER TABLE s.t ADD COLUMN m7 INTEGER, ALTER COLUMN body DROP EXPRESSION IF EXISTS",
        "ALTER TABLE s.t ADD CONSTRAINT u1 UNIQUE (body)",
        "ALTER TABLE s.t ADD CONSTRAINT k1 CHECK (id < 100)",
        "ALTER TABLE s.t ADD CONSTRAINT k2 CHECK (id < 2)",
        "ALTER TABLE s.t ADD COLUMN m1 INTEGER, ADD COLUMN m2 TEXT DEFAULT 'q'",
        "ALTER TABLE s.t ADD COLUMN m3 INTEGER, DROP COLUMN body",
        "ALTER TABLE s.t ADD COLUMN m4 INTEGER, ADD COLUMN m4 INTEGER",
        "ALTER TABLE s.t RENAME COLUMN body TO b2",
        "ALTER TABLE s.t RENAME COLUMN body TO id",
        "ALTER TABLE s.t RENAME COLUMN nosuch TO b2",
        "ALTER TABLE s.t ALTER COLUMN body TYPE VARCHAR(10)",
        "ALTER TABLE s.t ALTER COLUMN id TYPE TEXT",
        "ALTER TABLE s.t ADD COLUMN k SERIAL",
        "ALTER TABLE s.t ADD COLUMN k BIGSERIAL",
        "ALTER TABLE s.t ADD COLUMN k INTEGER GENERATED ALWAYS AS IDENTITY",
        "ALTER TABLE s.t ADD COLUMN m5 INTEGER, ADD COLUMN m6 SERIAL",
    ];
    for sql in shapes {
        let (base, _g1) = new_core("sql3747-base");
        world(&base);
        let before = dump(&base);
        let want = brief(&auto_as(&base, "alice", sql));
        let want_dump = dump(&base);

        let (core, _g2) = new_core("sql3747-tx");
        world(&core);
        let (mut session, mut txn) = begin_session(&core, None);
        let got = brief(&tx(&core, &mut session, &mut txn, sql));
        assert_eq!(got, want, "{sql}");
        let committed = tx(&core, &mut session, &mut txn, "COMMIT");
        if want.starts_with("ok") {
            committed.unwrap_or_else(|e| panic!("{sql}: commit {e:?}"));
            assert_eq!(dump(&core), want_dump, "{sql}");
        } else {
            // 失敗した文は Tx を `Failed` にし、COMMIT は何も確定しない。
            assert_eq!(dump(&core), before, "{sql}");
        }
    }
}

/// 同じ Tx の後続文が、追加した列・制約に従う（DEFAULT・CHECK）。ROLLBACK の後は何も残らない。
#[test]
fn later_statements_follow_the_new_shape() {
    let (core, _g) = new_core("sql3747-follow");
    world(&core);
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE s.t ADD COLUMN n INTEGER NOT NULL DEFAULT 5",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE s.t ADD CONSTRAINT n_lt CHECK (n < 10)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO s.t (id, body) VALUES (10, 'new')",
    );
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "INSERT INTO s.t (id, body, n) VALUES (11, 'x', 99)"
        ),
        "23514"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(
        auto_as(&core, "alice", "SELECT n FROM s.t")
            .expect_err("no column")
            .wire_code(),
        "42703"
    );
    assert_eq!(ids_of(&core, "alice", "s.t"), Ok(vec![1, 2, 3]));
}

/// COMMIT の後に列が見え、ROLLBACK TO で DDL の後の SAVEPOINT へ戻すと列は残り、前へ戻すと消える。
#[test]
fn commit_and_savepoint_rewind() {
    let (core, _g) = new_core("sql3747-rewind");
    world(&core);
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT before_ddl");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE s.t ADD COLUMN a INTEGER DEFAULT 1",
    );
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT after_ddl");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE s.t ADD COLUMN b INTEGER DEFAULT 2",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO after_ddl");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "SELECT b FROM s.t"),
        "42703"
    );
    // 失敗した文は Tx を `Failed` にするため、SAVEPOINT へ戻してから続ける。
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO after_ddl");
    tx_ok(&core, &mut session, &mut txn, "SELECT a FROM s.t");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO before_ddl");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "SELECT a FROM s.t"),
        "42703"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO before_ddl");
    // 積み直しは COMMIT まで通る。
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE s.t ADD COLUMN a INTEGER DEFAULT 9",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    match auto_as(&core, "alice", "SELECT a FROM s.t ORDER BY id").expect("a") {
        SqlOutcome::Query(q) => assert_eq!(q.rows.len(), 3),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        auto_as(&core, "alice", "SELECT b FROM s.t")
            .expect_err("b")
            .wire_code(),
        "42703"
    );
}

/// 失敗した制約の追加（既存行の違反）は `ROLLBACK TO` で部分適用なく戻れる。
#[test]
fn failed_constraint_leaves_nothing_after_rollback_to() {
    let (core, _g) = new_core("sql3747-failed");
    world(&core);
    auto_ok(
        &core,
        "INSERT INTO s.t (id, body) VALUES (4, 'b1') USING OPERATION_ID 'dup'",
    );
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE s.t ADD CONSTRAINT u UNIQUE (body)"
        ),
        "23505"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    // 制約は付いておらず、重複行を入れられる。
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO s.t (id, body) VALUES (5, 'b1')",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s.t"), Ok(vec![1, 2, 3, 4, 5]));
}

/// 対象外の形は固定文言の `0A000`。対象の有無で文言が変わらず、内部キー（`#`）を含まない。
// tracked: #3714
#[test]
fn unsupported_shapes_are_a_fixed_0a000() {
    let shapes = ["ALTER TABLE s.t ADD COLUMN m s.mood"];
    for sql in shapes {
        let (core, _g) = new_core("sql3747-unsupported");
        world(&core);
        let (mut session, mut txn) = begin_session(&core, None);
        let with_table = brief(&tx(&core, &mut session, &mut txn, sql));
        assert!(with_table.starts_with("0A000"), "{sql}: {with_table}");
        assert!(!with_table.contains('#'), "{sql}: {with_table}");
        let (empty, _g2) = new_core("sql3747-unsupported-empty");
        auto_ok(&empty, "CREATE SCHEMA s");
        let (mut s2, mut t2) = begin_session(&empty, None);
        let without_table = brief(&tx(&empty, &mut s2, &mut t2, sql));
        assert_eq!(with_table, without_table, "{sql}");
        assert_eq!(ids_of(&core, "alice", "s.t"), Ok(vec![1, 2, 3]));
    }
}

/// 外部キー: 同じ SCHEMA の親・`public` の親・無い親のいずれも autocommit と一致する。
#[test]
fn foreign_key_targets_match_autocommit() {
    let make = |core: &EngineCore| {
        world(core);
        auto_ok(core, "CREATE TABLE s.par (id BIGINT PRIMARY KEY)");
        auto_ok(core, "CREATE TABLE pubp (id BIGINT PRIMARY KEY)");
        auto_ok(core, "ALTER TABLE s.t ADD COLUMN p BIGINT");
    };
    for sql in [
        "ALTER TABLE s.t ADD CONSTRAINT f FOREIGN KEY (p) REFERENCES s.par (id)",
        "ALTER TABLE s.t ADD CONSTRAINT f FOREIGN KEY (p) REFERENCES pubp (id)",
        "ALTER TABLE s.t ADD CONSTRAINT f FOREIGN KEY (p) REFERENCES s.nosuch (id)",
    ] {
        let (base, _g1) = new_core("sql3747-fk-base");
        make(&base);
        let want = brief(&auto_as(&base, "alice", sql));
        let (core, _g2) = new_core("sql3747-fk-tx");
        make(&core);
        let (mut session, mut txn) = begin_session(&core, None);
        assert_eq!(
            brief(&tx(&core, &mut session, &mut txn, sql)),
            want,
            "{sql}"
        );
    }
}

/// BEGIN の後に別セッションが確定した `DROP SCHEMA` の後の ALTER は通らない（writer 取得後の再判定）。
#[test]
fn schema_dropped_by_another_session_after_begin_is_not_reachable() {
    let (core, _g) = new_core("sql3747-concurrent");
    world(&core);
    let (mut session, mut txn) = begin_session(&core, None);
    auto_ok(&core, "DROP SCHEMA s CASCADE");
    let want = auto_as(&core, "alice", "ALTER TABLE s.t ADD COLUMN c TEXT")
        .expect_err("gone")
        .wire_code();
    let got = tx(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE s.t ADD COLUMN c TEXT",
    )
    .expect_err("schema gone")
    .wire_code();
    assert_eq!(got, want);
}

/// alice の ALTER と後続文は bob・carol の同名の SCHEMA・表に触れず、他テナントの有無で応答が変わらない。
#[test]
fn alter_never_touches_other_tenants() {
    let (core, _g) = new_core("sql3747-tenants");
    for (tenant, id) in [("alice", 1), ("bob", 11), ("carol", 21)] {
        auto_ok_as(&core, tenant, "CREATE SCHEMA s");
        auto_ok_as(&core, tenant, CREATE_ST);
        auto_ok_as(
            &core,
            tenant,
            &format!("INSERT INTO s.t (id, body) VALUES ({id}, 'x')"),
        );
    }
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE s.t ADD COLUMN only_alice INTEGER DEFAULT 3",
    );
    // 未コミットの列は別セッション・別テナントから見えない。
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(
            auto_as(&core, tenant, "SELECT only_alice FROM s.t")
                .expect_err("invisible")
                .wire_code(),
            "42703",
            "{tenant}"
        );
    }
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    auto_ok_as(&core, "alice", "SELECT only_alice FROM s.t");
    for tenant in ["bob", "carol"] {
        assert_eq!(
            auto_as(&core, tenant, "SELECT only_alice FROM s.t")
                .expect_err("other tenant")
                .wire_code(),
            "42703",
            "{tenant}"
        );
    }
    // 自分が持たない SCHEMA を指す ALTER は、誰も持たない世界と同じ応答。
    let sql = "ALTER TABLE nosuch.t ADD COLUMN c TEXT";
    let (mut s2, mut t2) = begin_session(&core, None);
    let got = brief(&tx(&core, &mut s2, &mut t2, sql));
    let (empty, _g2) = new_core("sql3747-tenants-empty");
    let (mut s3, mut t3) = begin_session(&empty, None);
    assert_eq!(got, brief(&tx(&empty, &mut s3, &mut t3, sql)));
}

/// P0: `search_path = s, public` で `public.t` があるとき、未修飾の ALTER と後続文は `s.t` だけに当たる。
#[test]
fn unqualified_alter_resolves_to_the_schema_table_only() {
    let (core, _g) = new_core("sql3747-path");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(
        &core,
        "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    auto_ok(&core, "INSERT INTO public.t (id, body) VALUES (100, 'pub')");
    auto_ok(&core, CREATE_ST);
    let (mut session, mut txn) = begin_session(&core, Some("s, public"));
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t DROP COLUMN body",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO t (id) VALUES (1)",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "public.t"), Ok(vec![100]));
    auto_ok(&core, "SELECT body FROM public.t");
    assert_eq!(
        auto_as(&core, "alice", "SELECT body FROM s.t")
            .expect_err("dropped")
            .wire_code(),
        "42703"
    );
}
/// 既存の ENUM 型の列（autocommit で作成済み）への `DROP COLUMN`・`SET DEFAULT` は、write txn の表スキーマに
/// 埋め込まれた型定義を読み、autocommit と同じ結果になる（Issue #3747。ENUM 型の列の追加は #3714）。
#[test]
fn existing_enum_column_alters_match_autocommit() {
    let make = |core: &EngineCore| {
        auto_ok(core, "CREATE SCHEMA s");
        auto_ok(core, "CREATE TYPE s.mood AS ENUM ('a', 'b')");
        auto_ok(core, "CREATE TABLE s.e (id BIGINT PRIMARY KEY, m s.mood)");
    };
    for sql in [
        "ALTER TABLE s.e ALTER COLUMN m SET DEFAULT 'a'",
        "ALTER TABLE s.e ALTER COLUMN m SET DEFAULT 'zzz'",
        "ALTER TABLE s.e DROP COLUMN m",
    ] {
        let (base, _g1) = new_core("sql3747-enum-base");
        make(&base);
        let want = brief(&auto_as(&base, "alice", sql));
        let (core, _g2) = new_core("sql3747-enum-tx");
        make(&core);
        let (mut session, mut txn) = begin_session(&core, None);
        assert_eq!(
            brief(&tx(&core, &mut session, &mut txn, sql)),
            want,
            "{sql}"
        );
    }
}
