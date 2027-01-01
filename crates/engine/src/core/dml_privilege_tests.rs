//! 書き込み系の文の表単位権限検査（SQL-40・RLS-12・SQL-19・SQL-22 ポインタ。Issue #1968。設計は
//! `docs/design/role-privilege-model.md` §17）の結合テスト。
//!
//! 現在ロールを束縛したセッション（`SessionState::bind_role_ids`）で、`GRANT` で付与した表単位の
//! INSERT／UPDATE／DELETE／TRUNCATE が各文種（UPSERT・RETURNING・INSERT ... SELECT・UPDATE ... FROM・
//! ビュー DML・データ変更 CTE・分割実行・TRUNCATE CASCADE の連鎖先・明示 Tx・拡張クエリ）に効くこと、
//! 拒否時に行データと `operation_id` 台帳が変化しないこと、未束縛のセッションが従来と同一に書けることを
//! 固定する。ロールを作る `Storage::create_role` が `pub(crate)` のため crate 内に置く。

use super::EngineCore;
use crate::catalog::role::{RoleAttributes, RoleDef};
use crate::catalog::{ColumnDef, ColumnType, TableSchema};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

const A: &str = "tenant-a";

struct Fx {
    core: EngineCore,
    _g: CleanupGuard,
    admin: u64,
    alice: u64,
}

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities(A, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn role(storage: &Storage, name: &str) -> u64 {
    storage
        .create_role(
            A,
            &RoleDef {
                id: 0,
                name: name.to_string(),
                attributes: RoleAttributes::default(),
                connection_limit: -1,
                valid_until: None,
                scram_verifier: Vec::new(),
                legacy_phc: Vec::new(),
            },
        )
        .expect("role")
}

fn fx(label: &str) -> Fx {
    let path = unique_db_path(label);
    let g = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open");
    for name in ["ca", "cb"] {
        storage
            .create_table(&TableSchema::new(
                name,
                vec![
                    ColumnDef::new("embedding", ColumnType::Vector(2), false),
                    ColumnDef::new("n", ColumnType::BigInt, false),
                ],
            ))
            .expect("table");
    }
    let admin = role(&storage, "admin_r");
    let alice = role(&storage, "alice");
    Fx {
        core: EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        _g: g,
        admin,
        alice,
    }
}

fn bound(id: u64, ddl: bool) -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(id, id);
    assert!(s.bind_resolution_tenant(A));
    if ddl {
        s.allow_ddl();
    }
    s
}

fn code(r: Result<crate::sql::SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

impl Fx {
    fn admin_run(&self, sql: &str) {
        let mut s = bound(self.admin, true);
        self.core
            .execute_sql_in_session(&ctx(), &mut s, sql)
            .unwrap_or_else(|e| panic!("{sql} must succeed, got {e:?}"));
    }

    fn alice_run(&self, sql: &str) -> String {
        let mut s = bound(self.alice, false);
        code(self.core.execute_sql_in_session(&ctx(), &mut s, sql))
    }

    /// 管理者として行数を数える（権限検査の対象外）。
    fn count(&self, table: &str) -> usize {
        let mut s = bound(self.admin, true);
        let out = self
            .core
            .execute_sql_in_session(
                &ctx(),
                &mut s,
                &format!("SELECT id FROM {table} LIMIT 1000"),
            )
            .expect("select");
        match out {
            crate::sql::SqlOutcome::Query(q) => q.rows.len(),
            other => panic!("unexpected outcome {other:?}"),
        }
    }
}

fn ins(table: &str, id: i64, op: &str) -> String {
    format!(
        "INSERT INTO {table} (id, embedding, n) VALUES ({id}, '[1.0, 0.0]', 1) \
         USING OPERATION_ID '{op}'"
    )
}

#[test]
fn unbound_session_writes_without_any_grant() {
    let f = fx("dmlpriv-unbound");
    let mut s = SessionState::default();
    for sql in [
        ins("ca", 1, "u1"),
        "UPDATE ca SET n = 2 WHERE n > 0 USING OPERATION_ID 'u2'".to_string(),
        "DELETE FROM ca WHERE n > 0 USING OPERATION_ID 'u3'".to_string(),
        "TRUNCATE TABLE ca USING OPERATION_ID 'u4'".to_string(),
    ] {
        assert_eq!(
            code(f.core.execute_sql_in_session(&ctx(), &mut s, &sql)),
            "ok",
            "{sql}"
        );
    }
}

#[test]
fn insert_needs_insert_and_returning_needs_select() {
    let f = fx("dmlpriv-insert");
    assert_eq!(f.alice_run(&ins("ca", 1, "i1")), "42501");
    // 拒否した operation_id は台帳に残らない（付与後の同じ id の再送が新規として成功する）。
    assert_eq!(f.count("ca"), 0);
    f.admin_run("GRANT INSERT ON ca TO alice");
    assert_eq!(f.alice_run(&ins("ca", 1, "i1")), "ok");
    assert_eq!(f.alice_run(&ins("cb", 1, "i2")), "42501");
    let ret = "INSERT INTO ca (id, embedding, n) VALUES (2, '[1.0, 0.0]', 1) RETURNING id \
               USING OPERATION_ID 'i3'";
    assert_eq!(f.alice_run(ret), "42501");
    f.admin_run("GRANT SELECT ON ca TO alice");
    assert_eq!(f.alice_run(ret), "ok");
    assert_eq!(f.count("ca"), 2);
}

/// `UPDATE ... FROM`／`DELETE ... USING` の `RETURNING` は FROM／USING 側の列を直接返す（Issue #3204）。
/// 書き込み先の権限だけでは足りず、読み取り側の表への `SELECT` が無いロールは `42501` で拒否され、
/// 行は変化しない。付与後は同じ文が通る。
#[test]
fn joined_dml_returning_needs_select_on_the_from_table() {
    let f = fx("dmlpriv-joined-returning");
    f.admin_run(&ins("ca", 1, "j1"));
    f.admin_run(&ins("cb", 1, "j2"));
    f.admin_run("GRANT SELECT, UPDATE, DELETE ON ca TO alice");
    let upd = "UPDATE ca SET n = 7 FROM cb WHERE ca.id = cb.id RETURNING cb.n";
    let del = "DELETE FROM ca USING cb WHERE ca.id = cb.id RETURNING cb.n";
    assert_eq!(f.alice_run(upd), "42501");
    assert_eq!(f.alice_run(del), "42501");
    assert_eq!(f.count("ca"), 1);
    f.admin_run("GRANT SELECT ON cb TO alice");
    assert_eq!(f.alice_run(upd), "ok");
    assert_eq!(f.alice_run(del), "ok");
    assert_eq!(f.count("ca"), 0);
}

/// `UPDATE ... FROM` の SET が FROM 側の列を式・行値代入で参照する形（Issue #3296）も、書き込み先の
/// 権限だけでは足りず FROM 側の表への `SELECT` を要求する（列参照 1 個の形と同じゲート）。拒否時は行不変。
#[test]
fn joined_update_set_expression_needs_select_on_the_from_table() {
    let f = fx("dmlpriv-joined-set-expr");
    f.admin_run(&ins("ca", 1, "j1"));
    f.admin_run(&ins("cb", 1, "j2"));
    f.admin_run("GRANT SELECT, UPDATE ON ca TO alice");
    let expr = "UPDATE ca SET n = cb.n + 1 FROM cb WHERE ca.id = cb.id";
    let row = "UPDATE ca SET (n) = ROW(cb.n + 1) FROM cb WHERE ca.id = cb.id";
    assert_eq!(f.alice_run(expr), "42501");
    assert_eq!(f.alice_run(row), "42501");
    f.admin_run("GRANT SELECT ON cb TO alice");
    assert_eq!(f.alice_run(expr), "ok");
}

/// FROM／USING 内の `JOIN` で加わる表にも `SELECT` が要る（Issue #3294）。書き込み先（`ca`）の権限だけの
/// ロールは、JOIN の先の `cb` を読む文を `42501` で拒否され、行は変化しない。付与後は同じ文が通る。
#[test]
fn joined_dml_needs_select_on_tables_added_by_join() {
    let f = fx("dmlpriv-joined-join-on");
    f.admin_run(&ins("ca", 1, "jj1"));
    f.admin_run(&ins("cb", 1, "jj2"));
    f.admin_run("GRANT SELECT, UPDATE, DELETE ON ca TO alice");
    let upd = "UPDATE ca SET n = 7 FROM ca AS a2 JOIN cb ON a2.id = cb.id WHERE ca.id = a2.id";
    let del = "DELETE FROM ca USING ca AS a2 JOIN cb ON a2.id = cb.id WHERE ca.id = a2.id";
    assert_eq!(f.alice_run(upd), "42501");
    assert_eq!(f.alice_run(del), "42501");
    assert_eq!(f.count("ca"), 1);
    f.admin_run("GRANT SELECT ON cb TO alice");
    assert_eq!(f.alice_run(upd), "ok");
    assert_eq!(f.alice_run(del), "ok");
    assert_eq!(f.count("ca"), 0);
}

/// HTTP（NoSQL）表層の `RETURNING` 付き束縛済み入口（NOSQL-22・Issue #2091）は、書き込み権限に加えて
/// `SELECT` を要求する（SQL 表層の `RETURNING` 付き文と同じ。全列要求で SQL より厳しい側）。
/// 拒否時は行・台帳とも変化せず、`SELECT` 付与後の同じ `operation_id` の再送は新規として成功する。
#[test]
fn bound_returning_entries_need_select_in_addition() {
    use crate::recovery::required_op_id::OperationId;
    use crate::row_codec::Value;
    use crate::sql::allowlist::{InsertLiteral, Projection, WherePredicate};
    use crate::sql::parser::BoundInsert;

    let f = fx("dmlpriv-bound-returning");
    f.admin_run(&ins("ca", 1, "seed"));
    f.admin_run("GRANT INSERT, UPDATE, DELETE ON ca TO alice");
    let op = |s: &str| OperationId::parse(s).expect("op");
    let session = || bound(f.alice, false);
    let all = Projection::All;
    let pred = || {
        vec![WherePredicate::Equality {
            column: "n".to_string(),
            value: "1".to_string(),
        }]
    };
    let insert_bound = |id: u64, o: &str| {
        vec![BoundInsert {
            table: "ca".to_string(),
            id,
            values: vec![Value::Vector(vec![1.0, 0.0]), Value::BigInt(1)],
            operation_id: Some(op(o)),
            volatile_default_columns: Vec::new(),
            id_omitted: false,
        }]
    };
    let ins_ret = |o: &str, id: u64| {
        f.core
            .execute_bound_insert_returning_in_session(
                &ctx(),
                &session(),
                "ca",
                1,
                Some(&op(o)),
                &all,
                |_| Ok(insert_bound(id, o)),
            )
            .map(|r| r.rows_affected)
            .map_err(|e| e.wire_code().to_string())
    };
    let upd_ret = |o: &str| {
        f.core
            .execute_bound_predicate_update_returning_in_session(
                &ctx(),
                &session(),
                "ca",
                Some(&op(o)),
                &all,
                |_| {
                    Ok((
                        vec![("n".to_string(), InsertLiteral::Number("1".to_string()))],
                        pred(),
                    ))
                },
            )
            .map(|r| r.rows_affected)
            .map_err(|e| e.wire_code().to_string())
    };
    let del_ret = |o: &str| {
        f.core
            .execute_bound_predicate_delete_returning_in_session(
                &ctx(),
                &session(),
                "ca",
                Some(&op(o)),
                &all,
                |_| Ok(pred()),
            )
            .map(|r| r.rows_affected)
            .map_err(|e| e.wire_code().to_string())
    };

    // SELECT なし: 3 入口とも 42501 で、行は変わらない。
    assert_eq!(ins_ret("b-i1", 2), Err("42501".to_string()));
    assert_eq!(upd_ret("b-u1"), Err("42501".to_string()));
    assert_eq!(del_ret("b-d1"), Err("42501".to_string()));
    assert_eq!(f.count("ca"), 1);

    f.admin_run("GRANT SELECT ON ca TO alice");
    assert_eq!(ins_ret("b-i1", 2), Ok(1));
    assert_eq!(upd_ret("b-u1"), Ok(2));
    assert_eq!(del_ret("b-d1"), Ok(2));
    assert_eq!(f.count("ca"), 0);
}

#[test]
fn upsert_do_update_needs_update_and_select() {
    let f = fx("dmlpriv-upsert");
    f.admin_run(&ins("ca", 1, "seed"));
    f.admin_run("GRANT INSERT ON ca TO alice");
    let upsert = "INSERT INTO ca (id, embedding, n) VALUES (1, '[1.0, 0.0]', 2) \
                  ON CONFLICT (id) DO UPDATE SET n = 9 USING OPERATION_ID 'up1'";
    assert_eq!(f.alice_run(upsert), "42501");
    f.admin_run("GRANT UPDATE ON ca TO alice");
    assert_eq!(f.alice_run(upsert), "42501");
    f.admin_run("GRANT SELECT ON ca TO alice");
    assert_eq!(f.alice_run(upsert), "ok");
}

#[test]
fn update_and_delete_need_their_privilege_and_select_for_where() {
    let f = fx("dmlpriv-upd-del");
    f.admin_run(&ins("ca", 1, "seed"));
    let upd = "UPDATE ca SET n = 5 WHERE n > 0 USING OPERATION_ID 'x1'";
    let upd_all = "UPDATE ca SET n = 5 USING OPERATION_ID 'x2'";
    assert_eq!(f.alice_run(upd), "42501");
    f.admin_run("GRANT UPDATE ON ca TO alice");
    // WHERE なし・リテラル SET は列を読まないので UPDATE だけで通る。WHERE 付きは SELECT も要る。
    assert_eq!(f.alice_run(upd_all), "ok");
    assert_eq!(f.alice_run(upd), "42501");
    f.admin_run("GRANT SELECT ON ca TO alice");
    assert_eq!(f.alice_run(upd), "ok");

    let del = "DELETE FROM ca WHERE n > 0 USING OPERATION_ID 'd1'";
    assert_eq!(f.alice_run(del), "42501");
    f.admin_run("GRANT DELETE ON ca TO alice");
    assert_eq!(f.alice_run(del), "ok");
    assert_eq!(f.count("ca"), 0);
}

#[test]
fn denied_statement_leaves_rows_and_ledger_untouched() {
    let f = fx("dmlpriv-ledger");
    f.admin_run(&ins("ca", 1, "seed"));
    let del = "DELETE FROM ca WHERE n > 0 USING OPERATION_ID 'dl1'";
    assert_eq!(f.alice_run(del), "42501");
    assert_eq!(f.count("ca"), 1);
    f.admin_run("GRANT DELETE ON ca TO alice");
    f.admin_run("GRANT SELECT ON ca TO alice");
    // 同じ operation_id が新規として成功する（拒否で台帳に記録されていない）。
    assert_eq!(f.alice_run(del), "ok");
    assert_eq!(f.count("ca"), 0);
    // 剥奪後の再送は、重複の成功応答ではなく `42501`（台帳照合より前に拒否）。
    f.admin_run("REVOKE DELETE ON ca FROM alice");
    assert_eq!(f.alice_run(del), "42501");
}

#[test]
fn insert_select_checks_target_and_source() {
    let f = fx("dmlpriv-insel");
    f.admin_run(&ins("cb", 1, "seed"));
    let sql = "INSERT INTO ca (id, embedding, n) SELECT id, embedding, n FROM cb \
               USING OPERATION_ID 'is1'";
    f.admin_run("GRANT INSERT ON ca TO alice");
    assert_eq!(f.alice_run(sql), "42501");
    f.admin_run("GRANT SELECT ON cb TO alice");
    assert_eq!(f.alice_run(sql), "ok");
    assert_eq!(f.count("ca"), 1);
}

#[test]
fn truncate_checks_every_listed_table_and_cascade_closure() {
    let f = fx("dmlpriv-trunc");
    assert_eq!(
        f.alice_run("TRUNCATE TABLE ca USING OPERATION_ID 't1'"),
        "42501"
    );
    f.admin_run("GRANT TRUNCATE ON ca TO alice");
    assert_eq!(
        f.alice_run("TRUNCATE TABLE ca, cb USING OPERATION_ID 't2'"),
        "42501"
    );
    assert_eq!(
        f.alice_run("TRUNCATE TABLE ca USING OPERATION_ID 't3'"),
        "ok"
    );

    // CASCADE で連鎖して空になる表にも TRUNCATE が要る（親だけの権限では子の行を消せない）。
    f.admin_run("CREATE TABLE par (k BIGINT PRIMARY KEY)");
    f.admin_run("CREATE TABLE ch (parent_id BIGINT REFERENCES par)");
    f.admin_run("GRANT TRUNCATE ON par TO alice");
    assert_eq!(
        f.alice_run("TRUNCATE TABLE par CASCADE USING OPERATION_ID 't4'"),
        "42501"
    );
    f.admin_run("GRANT TRUNCATE ON ch TO alice");
    assert_eq!(
        f.alice_run("TRUNCATE TABLE par CASCADE USING OPERATION_ID 't4'"),
        "ok"
    );
}

#[test]
fn partitioned_dml_is_gated_before_the_job_starts() {
    let f = fx("dmlpriv-part");
    f.admin_run(&ins("ca", 1, "seed"));
    f.admin_run(&ins("ca", 2, "seed2"));
    let sql = "DELETE FROM ca WHERE n > 0 USING OPERATION_ID 'pd1' PARTITIONED CHUNK 1";
    assert_eq!(f.alice_run(sql), "42501");
    assert_eq!(f.count("ca"), 2);
    let explain = "EXPLAIN DELETE FROM ca WHERE n > 0 USING OPERATION_ID 'pd2' PARTITIONED";
    assert_eq!(f.alice_run(explain), "42501");
    f.admin_run("GRANT DELETE ON ca TO alice");
    f.admin_run("GRANT SELECT ON ca TO alice");
    assert_eq!(f.alice_run(sql), "ok");
    assert_eq!(f.count("ca"), 0);
}

#[test]
fn view_dml_needs_privilege_on_the_view_itself() {
    let f = fx("dmlpriv-view");
    f.admin_run("CREATE VIEW va AS SELECT id, embedding, n FROM ca");
    f.admin_run("GRANT INSERT ON ca TO alice");
    let sql = "INSERT INTO va (id, embedding, n) VALUES (1, '[1.0, 0.0]', 1) \
               USING OPERATION_ID 'v1'";
    assert_eq!(f.alice_run(sql), "42501");
    f.admin_run("GRANT INSERT ON va TO alice");
    // ビューの所有者 `admin_r` も、書き込む表の権限を持つ必要がある（Issue #4693）。
    assert_eq!(f.alice_run(sql), "42501");
    f.admin_run("GRANT INSERT ON ca TO admin_r");
    assert_eq!(f.alice_run(sql), "ok");
}

#[test]
fn explicit_transaction_dml_is_denied_and_nothing_commits() {
    let f = fx("dmlpriv-txn");
    let mut s = bound(f.alice, false);
    let mut txn = f.core.new_session_transaction();
    f.core
        .execute_sql_in_txn(&ctx(), &mut s, &mut txn, "BEGIN")
        .expect("begin");
    let e = f
        .core
        .execute_sql_in_txn(&ctx(), &mut s, &mut txn, &ins("ca", 1, "tx1"))
        .expect_err("denied");
    assert_eq!(e.wire_code(), "42501");
    // 固定文言で、表名を含まない。
    assert!(!e.client_message().contains("ca"), "{}", e.client_message());
    let _ = f
        .core
        .execute_sql_in_txn(&ctx(), &mut s, &mut txn, "COMMIT");
    assert_eq!(f.count("ca"), 0);
}

#[test]
fn qualified_target_is_checked_under_its_resolved_key() {
    let f = fx("dmlpriv-qual");
    f.admin_run("CREATE SCHEMA app");
    f.admin_run("CREATE TABLE app.q (v BIGINT)");
    let sql = "INSERT INTO app.q (v) VALUES (1) USING OPERATION_ID 'q1'";
    // 修飾名でも名前解決後のキーで ACL を引く（素通しにならない）。
    assert_eq!(f.alice_run(sql), "42501");
    f.admin_run("GRANT INSERT ON app.q TO alice");
    // 表の権限だけでは足りず、SCHEMA の USAGE も要る（Issue #2234）。
    assert_eq!(f.alice_run(sql), "42501");
    f.admin_run("GRANT USAGE ON SCHEMA app TO alice");
    let r = f.alice_run(sql);
    assert_eq!(r, "ok");
}

#[test]
fn missing_table_still_reports_42p01_before_privilege() {
    let f = fx("dmlpriv-missing");
    assert_eq!(f.alice_run(&ins("nope", 1, "m1")), "42P01");
}

#[test]
fn quoted_only_table_with_alias_is_checked_as_a_relation() {
    // 実表 `"only"` を別名 `ca` で読む文は、別名と同名の表 `ca` の権限では通らない（`ONLY` を構文語と
    // 誤認して検査対象から落とさない）。
    let f = fx("dmlpriv-only");
    f.admin_run("CREATE TABLE \"only\" (k BIGINT PRIMARY KEY)");
    f.admin_run("GRANT SELECT ON ca TO alice");
    assert_eq!(f.alice_run("SELECT k FROM \"only\" ca LIMIT 5"), "42501");
    f.admin_run("GRANT SELECT ON \"only\" TO alice");
    assert_ne!(f.alice_run("SELECT k FROM \"only\" ca LIMIT 5"), "42501");
}

/// 明示 Tx を BEGIN したあとで別セッションが `drop_sql` を実行し、その Tx で `sql` を流した結果の SQLSTATE。
/// 主体は `ddl` が真なら運用者権限つき（権限検査を通る基準）、偽なら権限の無い束縛ロール。ケースごとに
/// 新しい DB を使うので、事前に作る表・付与は `setup` で渡す。
fn code_after_concurrent_drop(
    label: &str,
    ddl: bool,
    setup: &[&str],
    drop_sql: &str,
    sql: &str,
) -> String {
    let f = fx(label);
    for stmt in setup {
        f.admin_run(stmt);
    }
    let mut s = bound(if ddl { f.admin } else { f.alice }, ddl);
    let mut txn = f.core.new_session_transaction();
    f.core
        .execute_sql_in_txn(&ctx(), &mut s, &mut txn, "BEGIN")
        .expect("begin");
    f.admin_run(drop_sql);
    let c = code(f.core.execute_sql_in_txn(&ctx(), &mut s, &mut txn, sql));
    let _ = f
        .core
        .execute_sql_in_txn(&ctx(), &mut s, &mut txn, "ROLLBACK");
    c
}

/// BEGIN 後に別セッションが書き込み先を DROP しても、権限の無い主体は書き込めない。書き込み文は最新カタログで検証されるため解析で
/// 止まり、その誤りより先に BEGIN 時点の ACL で権限を判定する。権限の無い主体は `42501`、権限のある主体と運用者権限の主体は
/// `42P01`。いずれも行は変化しない（Issue #1968 の指摘対応・#4532）。
#[test]
fn explicit_txn_dml_is_denied_after_concurrent_drop_of_the_target() {
    for (i, sql) in [
        "INSERT INTO ca (id, embedding, n) VALUES (1, '[1.0, 0.0]', 1)",
        "UPDATE ca SET n = 2 WHERE n > 0",
        "DELETE FROM ca WHERE n > 0",
    ]
    .into_iter()
    .enumerate()
    {
        let alice = code_after_concurrent_drop(
            &format!("dmlpriv-cd-t{i}"),
            false,
            &[],
            "DROP TABLE ca",
            sql,
        );
        let granted = code_after_concurrent_drop(
            &format!("dmlpriv-cd-g{i}"),
            false,
            &["GRANT INSERT ON ca TO alice"],
            "DROP TABLE ca",
            sql,
        );
        let admin = code_after_concurrent_drop(
            &format!("dmlpriv-cd-a{i}"),
            true,
            &[],
            "DROP TABLE ca",
            sql,
        );
        assert_eq!(alice, "42501", "{sql}");
        assert_eq!(granted, "42P01", "{sql}");
        assert_eq!(admin, "42P01", "{sql}");
    }
}

/// 実表 `"only"` の SELECT 元（別名 `x`）が、BEGIN 後に別セッションから DROP されても、解析と読み取りは
/// BEGIN 時のスナップショットで行われる。権限の無い束縛ロールは読めず（`42501`）、運用者権限の主体は
/// 読める（基準）。解析が実在を確認した relation を必須候補として保持し、スナップショットの ACL で
/// 権限を確認できなければ拒否する（Issue #1968 の指摘対応）。`INSERT ... SELECT` の読み取り元は
/// 書き込み文として最新カタログで検証されるため解析で止まり、権限の無い主体は `42501`、運用者権限の主体は `42P01`（#4532）。
#[test]
fn explicit_txn_check_keeps_quoted_only_as_required_after_concurrent_drop() {
    let setup = [
        "CREATE TABLE \"only\" (k BIGINT PRIMARY KEY, embedding VECTOR(2), n BIGINT)",
        "GRANT SELECT, INSERT ON ca TO alice",
    ];
    let drop_sql = "DROP TABLE \"only\"";
    let select = "SELECT k FROM \"only\" x LIMIT 5";
    assert_eq!(
        code_after_concurrent_drop("dmlpriv-only-sel-a", false, &setup, drop_sql, select),
        "42501"
    );
    assert_eq!(
        code_after_concurrent_drop("dmlpriv-only-sel-o", true, &setup, drop_sql, select),
        "ok"
    );
    let ins_sel = "INSERT INTO ca (id, embedding, n) SELECT k, embedding, n FROM \"only\" x";
    for (label, ddl, want) in [
        ("dmlpriv-only-ins-a", false, "42501"),
        ("dmlpriv-only-ins-o", true, "42P01"),
    ] {
        assert_eq!(
            code_after_concurrent_drop(label, ddl, &setup, drop_sql, ins_sel),
            want
        );
    }
}

/// `WITH RECURSIVE` の再帰項の自己参照（CTE 名）は実表の候補に残らない。SELECT 形は SELECT 権限だけで通る。
/// データ変更 CTE と再帰 CTE の併用は現状 `0A000` で、解析で止まり権限ゲートへ届かない。受理される形に
/// なった時点で `42501`（再帰項の CTE 名を実表と誤認）にならないことを固定する（収集器の単体テストは
/// `privilege_gate/read/tests.rs`。Issue #1968 の指摘対応）。
#[test]
fn recursive_cte_self_reference_is_not_a_relation_for_dml() {
    let f = fx("dmlpriv-recursive");
    f.admin_run("GRANT SELECT, INSERT, DELETE ON ca TO alice");
    let rec = "t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 3)";
    assert_eq!(
        f.alice_run(&format!("WITH RECURSIVE {rec} SELECT n FROM t")),
        "ok"
    );
    for sql in [
        format!(
            "WITH RECURSIVE d AS (DELETE FROM ca WHERE n > 100 RETURNING id), {rec} SELECT n FROM t"
        ),
        format!(
            "WITH RECURSIVE {rec}, d AS (INSERT INTO ca (id, embedding, n) \
             VALUES (1, '[1.0, 0.0]', 1) RETURNING id) SELECT n FROM t"
        ),
    ] {
        assert_ne!(f.alice_run(&sql), "42501", "{sql}");
    }
}

/// 書き込み先が読み取り側にも現れる文（自己参照）は、書き込み先の権限に加えて SELECT を要求する。
/// 実表 `"only"` は文頭が INSERT で別名が続く位置で収集器が構文語として落とすため、名前の出現数の数え引きだと
/// SELECT 要求が消えて INSERT 権限だけで内側 SELECT を実行できてしまう（Issue #1968 の指摘対応）。
/// 通常名・引用付き `"only"` のどちらも、INSERT だけでは拒否され SELECT を足すと通る。
#[test]
fn self_referencing_write_requires_select_on_the_target() {
    let f = fx("dmlpriv-selfref");
    f.admin_run("CREATE TABLE \"only\" (k BIGINT PRIMARY KEY)");
    for (table, sql) in [
        (
            "ca",
            "INSERT INTO ca (id, embedding, n) SELECT id + 100, embedding, n FROM ca LIMIT 5",
        ),
        (
            "\"only\"",
            "INSERT INTO \"only\" (k) SELECT k + 100 FROM \"only\" x LIMIT 5",
        ),
        (
            "\"only\"",
            "INSERT INTO \"only\" (k) SELECT x.k + 100 FROM \"only\" AS x LIMIT 5",
        ),
    ] {
        f.admin_run(&format!("GRANT INSERT ON {table} TO alice"));
        assert_eq!(f.alice_run(sql), "42501", "{sql}");
        f.admin_run(&format!("GRANT SELECT ON {table} TO alice"));
        assert_ne!(f.alice_run(sql), "42501", "{sql}");
        f.admin_run(&format!("REVOKE ALL ON {table} FROM alice"));
    }
    // UPDATE ... FROM・DELETE ... USING・サブクエリの自己参照も、書き込みの権限だけでは通らない。
    for (table, grant, sql) in [
        (
            "ca",
            "UPDATE",
            "UPDATE ca SET n = c.n FROM ca c WHERE ca.id = c.id",
        ),
        (
            "ca",
            "DELETE",
            "DELETE FROM ca USING ca c WHERE ca.id = c.id",
        ),
        (
            "ca",
            "DELETE",
            "DELETE FROM ca WHERE n IN (SELECT n FROM ca LIMIT 5)",
        ),
        (
            "\"only\"",
            "DELETE",
            "DELETE FROM \"only\" WHERE k IN (SELECT k FROM \"only\" x LIMIT 5)",
        ),
    ] {
        f.admin_run(&format!("GRANT {grant} ON {table} TO alice"));
        assert_eq!(f.alice_run(sql), "42501", "{sql}");
        f.admin_run(&format!("GRANT SELECT ON {table} TO alice"));
        assert_ne!(f.alice_run(sql), "42501", "{sql}");
        f.admin_run(&format!("REVOKE ALL ON {table} FROM alice"));
    }
}

/// Issue #2055・SQL-40: DML の `EXPLAIN ANALYZE` は実際に書き込むため、通常の DML と同じ権限を実行前に要求する。
/// 拒否時は行も台帳も変わらず、GRANT の後は実行されて変更が残る。
#[test]
fn explain_analyze_dml_needs_the_same_privileges() {
    let f = fx("dmlpriv-analyze");
    f.admin_run(&ins("ca", 1, "seed"));
    f.admin_run(&ins("cb", 5, "seed-b"));
    let del = "EXPLAIN ANALYZE DELETE FROM ca WHERE n > 0 USING OPERATION_ID 'ea-d'";
    let upd = "EXPLAIN ANALYZE UPDATE ca SET n = 5 WHERE n > 0";
    let insert = "EXPLAIN ANALYZE INSERT INTO ca (id, embedding, n) VALUES (9, '[1.0, 0.0]', 1)";
    let insert_select = "EXPLAIN ANALYZE INSERT INTO ca (id, embedding, n) \
                         SELECT id, embedding, n FROM cb";
    for sql in [del, upd, insert, insert_select] {
        assert_eq!(f.alice_run(sql), "42501", "{sql}");
    }
    assert_eq!(f.count("ca"), 1);
    f.admin_run("GRANT INSERT ON ca TO alice");
    assert_eq!(f.alice_run(insert), "ok");
    assert_eq!(f.alice_run(insert_select), "42501");
    f.admin_run("GRANT SELECT ON cb TO alice");
    assert_eq!(f.alice_run(insert_select), "ok");
    assert_eq!(f.count("ca"), 3);
    f.admin_run("GRANT UPDATE ON ca TO alice");
    f.admin_run("GRANT DELETE ON ca TO alice");
    assert_eq!(f.alice_run(del), "42501");
    f.admin_run("GRANT SELECT ON ca TO alice");
    assert_eq!(f.alice_run(upd), "ok");
    assert_eq!(f.alice_run(del), "ok");
    assert_eq!(f.count("ca"), 0);
}
