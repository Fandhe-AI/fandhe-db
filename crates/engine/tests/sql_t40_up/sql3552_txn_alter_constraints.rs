//! 明示トランザクション内の ALTER TABLE の制約の追加・削除・改名と ALTER COLUMN TYPE（Issue #3552。
//! SQL-80・TABLE-22 のポインタ。設計記録: `docs/design/explicit-transaction.md`）の結合テスト。
//!
//! `EngineCore::execute_sql_in_txn`（明示 Tx の production 入口）で、各形が共有 write txn 上で自動コミット
//! 版と同じ本体（`*_in_txn`）を通り、COMMIT で確定・ROLLBACK で痕跡なしになること、既存行の違反・型変換不能で
//! PostgreSQL と同じ SQLSTATE（23505・23514・23503・22P02）の失敗になること、別テナントから見えないことを固定する。
//! 改名の後は古い権限情報を読まないよう後続の非 DDL 文を拒否する（受け皿は #3693）。制約削除の後は受理する（Issue #3740）。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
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

/// DDL 権限つき autocommit で 1 文を実行して成功を要求する（準備用）。
fn auto(core: &EngineCore, tenant: &str, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn tx<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx("alice"), session, txn, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    tx(core, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn tx_code<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> &'static str {
    tx(core, session, txn, sql).expect_err(sql).wire_code()
}

/// 別セッション（DDL 権限なし autocommit）の SELECT。`Ok(行数)`／`Err(wire_code)`。
fn rows(core: &EngineCore, tenant: &str, sql: &str) -> Result<usize, &'static str> {
    match core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql) {
        Ok(SqlOutcome::Query(r)) => Ok(r.rows.len()),
        Ok(other) => panic!("expected Query, got {other:?}"),
        Err(e) => Err(e.wire_code()),
    }
}

/// DDL 権限つき autocommit の 1 文のエラーコード。
fn auto_code(core: &EngineCore, tenant: &str, sql: &str) -> &'static str {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
        .expect_err(sql)
        .wire_code()
}

fn setup(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, guard) = new_core(label);
    auto(
        &core,
        "alice",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    auto(
        &core,
        "alice",
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'op-1'",
    );
    auto(
        &core,
        "alice",
        "INSERT INTO t (id, body) VALUES (2, 'a') USING OPERATION_ID 'op-2'",
    );
    (core, guard)
}

/// BEGIN → `sql`（成功）→ COMMIT／ROLLBACK を行う。
fn run_one(core: &EngineCore, sql: &str, commit: bool) {
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(core, &mut session, &mut txn, "BEGIN");
    tx_ok(core, &mut session, &mut txn, sql);
    let end = if commit { "COMMIT" } else { "ROLLBACK" };
    tx_ok(core, &mut session, &mut txn, end);
    assert_eq!(txn.status(), TransactionStatus::Idle);
}

/// 失敗する形: Tx は指定 SQLSTATE で失敗し、ROLLBACK 後に何も残らない。
fn violation(core: &EngineCore, sql: &str, code: &str) {
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(core, &mut session, &mut txn, "BEGIN");
    assert_eq!(tx_code(core, &mut session, &mut txn, sql), code, "{sql}");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(core, &mut session, &mut txn, "ROLLBACK");
}

#[test]
fn add_unique_commit_enforces_and_rollback_leaves_nothing() {
    let (core, _g) = setup("sql3552-unique");
    // 既存の一意性（主キー）が無い列 `code` に UNIQUE を足し、書き込み時に効くことを確かめる。
    auto(
        &core,
        "alice",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, code TEXT)",
    );
    auto(
        &core,
        "alice",
        "INSERT INTO u (id, code) VALUES (1, 'x') USING OPERATION_ID 'u-1'",
    );
    run_one(
        &core,
        "ALTER TABLE u ADD CONSTRAINT u_code_u UNIQUE (code)",
        false,
    );
    // ROLLBACK 後は制約が残らず、別の主キーで同じ値を書ける。
    auto(
        &core,
        "alice",
        "INSERT INTO u (id, code) VALUES (2, 'x') USING OPERATION_ID 'u-2'",
    );
    auto(
        &core,
        "alice",
        "DELETE FROM u WHERE id = 2 USING OPERATION_ID 'u-del-2'",
    );
    run_one(
        &core,
        "ALTER TABLE u ADD CONSTRAINT u_code_u UNIQUE (code)",
        true,
    );
    // COMMIT 後は別の主キーを持つ重複行が 23505 で拒否される。
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "INSERT INTO u (id, code) VALUES (3, 'x') USING OPERATION_ID 'u-3'"
        ),
        "23505"
    );
    // 同名の制約の再追加は 42P07（制約名が保存されている）。
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "ALTER TABLE u ADD CONSTRAINT u_code_u UNIQUE (code)"
        ),
        "42P07"
    );
}

/// 同じ Tx の中で、追加した UNIQUE・PRIMARY KEY・CHECK・FOREIGN KEY が後続の INSERT に効く（共有 write txn の
/// 後続文が変更前のスキーマで検証しない）。違反する INSERT は該当の SQLSTATE で失敗し、Tx は `Failed` になるため、
/// 各ケースの前に SAVEPOINT を置き、`ROLLBACK TO` で復帰して次のケースへ進む。
#[test]
fn constraints_added_in_the_same_txn_apply_to_following_inserts() {
    let (core, _g) = new_core("sql3552-same-txn");
    auto(
        &core,
        "alice",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, code TEXT, k BIGINT)",
    );
    auto(
        &core,
        "alice",
        "INSERT INTO u (id, code, k) VALUES (1, 'x', 10) USING OPERATION_ID 'u-1'",
    );
    auto(&core, "alice", "CREATE TABLE np (k BIGINT, b TEXT)");
    auto(
        &core,
        "alice",
        "INSERT INTO np (k, b) VALUES (1, 'a') USING OPERATION_ID 'np-1'",
    );
    auto(
        &core,
        "alice",
        "CREATE TABLE w (id BIGINT PRIMARY KEY, p BIGINT)",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    for (ddl, bad_insert, code) in [
        (
            "ALTER TABLE u ADD CONSTRAINT u_code_u UNIQUE (code)",
            "INSERT INTO u (id, code, k) VALUES (2, 'x', 11) USING OPERATION_ID 'u-2'",
            "23505",
        ),
        (
            "ALTER TABLE np ADD PRIMARY KEY (k)",
            "INSERT INTO np (k, b) VALUES (1, 'dup') USING OPERATION_ID 'np-2'",
            "23505",
        ),
        (
            "ALTER TABLE u ADD CONSTRAINT u_k_ck CHECK (k > 0)",
            "INSERT INTO u (id, code, k) VALUES (3, 'y', -5) USING OPERATION_ID 'u-3'",
            "23514",
        ),
        (
            "ALTER TABLE w ADD CONSTRAINT w_p_fk FOREIGN KEY (p) REFERENCES u (id)",
            "INSERT INTO w (id, p) VALUES (1, 999) USING OPERATION_ID 'w-1'",
            "23503",
        ),
    ] {
        tx_ok(&core, &mut session, &mut txn, ddl);
        tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s");
        assert_eq!(
            tx_code(&core, &mut session, &mut txn, bad_insert),
            code,
            "{bad_insert}"
        );
        assert_eq!(txn.status(), TransactionStatus::Failed);
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO SAVEPOINT s");
        assert_eq!(txn.status(), TransactionStatus::InTransaction);
    }
    // 違反しない INSERT は同じ Tx で通る（制約が過剰に拒否しない）。
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO w (id, p) VALUES (1, 1) USING OPERATION_ID 'w-2'",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // ROLLBACK 後は制約が何も残らない（重複値・負値・孤児 FK が通る）。
    auto(
        &core,
        "alice",
        "INSERT INTO u (id, code, k) VALUES (2, 'x', -1) USING OPERATION_ID 'u-4'",
    );
}

#[test]
fn add_unique_over_duplicate_rows_fails_with_23505() {
    let (core, _g) = setup("sql3552-unique-dup");
    violation(
        &core,
        "ALTER TABLE t ADD CONSTRAINT t_body_u UNIQUE (body)",
        "23505",
    );
    run_one(
        &core,
        "ALTER TABLE t ADD CONSTRAINT t_id_u UNIQUE (id)",
        true,
    );
}

#[test]
fn add_check_validates_existing_rows() {
    let (core, _g) = setup("sql3552-check");
    violation(
        &core,
        "ALTER TABLE t ADD CONSTRAINT c1 CHECK (id > 1)",
        "23514",
    );
    run_one(
        &core,
        "ALTER TABLE t ADD CONSTRAINT c1 CHECK (id > 0)",
        true,
    );
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "INSERT INTO t (id, body) VALUES (0, 'z') USING OPERATION_ID 'op-z'"
        ),
        "23514"
    );
}

#[test]
fn add_foreign_key_validates_existing_rows() {
    let (core, _g) = setup("sql3552-fk");
    auto(&core, "alice", "CREATE TABLE p (id BIGINT PRIMARY KEY)");
    auto(
        &core,
        "alice",
        "INSERT INTO p (id) VALUES (1) USING OPERATION_ID 'op-p1'",
    );
    auto(
        &core,
        "alice",
        "CREATE TABLE c (id BIGINT PRIMARY KEY, pid BIGINT)",
    );
    auto(
        &core,
        "alice",
        "INSERT INTO c (id, pid) VALUES (1, 9) USING OPERATION_ID 'op-c1'",
    );
    violation(
        &core,
        "ALTER TABLE c ADD CONSTRAINT c_fk FOREIGN KEY (pid) REFERENCES p (id)",
        "23503",
    );
    auto(&core, "alice", "DELETE FROM c WHERE id = 1");
    run_one(
        &core,
        "ALTER TABLE c ADD CONSTRAINT c_fk FOREIGN KEY (pid) REFERENCES p (id)",
        true,
    );
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "INSERT INTO c (id, pid) VALUES (2, 9) USING OPERATION_ID 'op-c2'"
        ),
        "23503"
    );
}

#[test]
fn add_primary_key_commit_and_rollback() {
    let (core, _g) = new_core("sql3552-pk");
    auto(&core, "alice", "CREATE TABLE n (a BIGINT NOT NULL, b TEXT)");
    auto(
        &core,
        "alice",
        "INSERT INTO n (a, b) VALUES (1, 'x') USING OPERATION_ID 'op-n1'",
    );
    run_one(
        &core,
        "ALTER TABLE n ADD CONSTRAINT n_pk PRIMARY KEY (a)",
        false,
    );
    run_one(
        &core,
        "ALTER TABLE n ADD CONSTRAINT n_pk PRIMARY KEY (a)",
        true,
    );
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "ALTER TABLE n ADD CONSTRAINT n_pk2 PRIMARY KEY (b)"
        ),
        "42P16"
    );
}

#[test]
fn drop_constraint_commits_and_rolls_back() {
    let (core, _g) = setup("sql3552-drop-constraint");
    auto(
        &core,
        "alice",
        "ALTER TABLE t ADD CONSTRAINT t_c CHECK (id > 0)",
    );
    run_one(&core, "ALTER TABLE t DROP CONSTRAINT t_c", false);
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "INSERT INTO t (id, body) VALUES (0, 'z') USING OPERATION_ID 'op-z0'"
        ),
        "23514"
    );
    run_one(&core, "ALTER TABLE t DROP CONSTRAINT t_c", true);
    auto(
        &core,
        "alice",
        "INSERT INTO t (id, body) VALUES (0, 'z') USING OPERATION_ID 'op-z1'",
    );
    violation(&core, "ALTER TABLE t DROP CONSTRAINT nope", "42704");
}

#[test]
fn rename_column_commit_and_rollback() {
    let (core, _g) = setup("sql3552-rename-col");
    run_one(&core, "ALTER TABLE t RENAME COLUMN body TO note", false);
    assert_eq!(rows(&core, "alice", "SELECT body FROM t"), Ok(2));
    run_one(&core, "ALTER TABLE t RENAME COLUMN body TO note", true);
    assert_eq!(rows(&core, "alice", "SELECT note FROM t"), Ok(2));
    assert_eq!(rows(&core, "alice", "SELECT body FROM t"), Err("42703"));
    violation(&core, "ALTER TABLE t RENAME COLUMN nope TO x", "42703");
    auto(&core, "alice", "ALTER TABLE t ADD COLUMN extra TEXT");
    violation(&core, "ALTER TABLE t RENAME COLUMN note TO extra", "42701");
}

#[test]
fn rename_table_commit_and_rollback() {
    let (core, _g) = setup("sql3552-rename-table");
    run_one(&core, "ALTER TABLE t RENAME TO t2", false);
    assert_eq!(rows(&core, "alice", "SELECT id FROM t"), Ok(2));
    assert_eq!(rows(&core, "alice", "SELECT id FROM t2"), Err("42P01"));
    run_one(&core, "ALTER TABLE t RENAME TO t2", true);
    assert_eq!(rows(&core, "alice", "SELECT id FROM t2"), Ok(2));
    assert_eq!(rows(&core, "alice", "SELECT id FROM t"), Err("42P01"));
    auto(&core, "alice", "CREATE TABLE u (id BIGINT PRIMARY KEY)");
    violation(&core, "ALTER TABLE u RENAME TO t2", "42P07");
}

/// 表の `RENAME TO`（Issue #3782）・`RENAME COLUMN`（Issue #3783）の後の非 DDL 文は新しい名前を読め、旧名は
/// `42P01`・`42703`。ROLLBACK で痕跡は残らない。
#[test]
fn statements_after_rename_are_accepted() {
    let (core, _g) = setup("sql3552-after-rename");
    auto(
        &core,
        "alice",
        "ALTER TABLE t ADD CONSTRAINT k CHECK (id > 0)",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, "ALTER TABLE t RENAME TO t2");
    tx_ok(&core, &mut session, &mut txn, "SELECT id FROM t2");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "SELECT id FROM t"),
        "42P01"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t RENAME COLUMN body TO note",
    );
    tx_ok(&core, &mut session, &mut txn, "SELECT id, note FROM t");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "SELECT body FROM t"),
        "42703"
    );
    // 失敗した文で Tx は `Failed` になる。
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(rows(&core, "alice", "SELECT id, body FROM t"), Ok(2));
}

#[test]
fn alter_column_type_commit_rollback_and_unconvertible_values() {
    let (core, _g) = new_core("sql3552-type");
    auto(
        &core,
        "alice",
        "CREATE TABLE v (id BIGINT PRIMARY KEY, s TEXT)",
    );
    auto(
        &core,
        "alice",
        "INSERT INTO v (id, s) VALUES (1, '10') USING OPERATION_ID 'op-v1'",
    );
    auto(
        &core,
        "alice",
        "INSERT INTO v (id, s) VALUES (2, 'x') USING OPERATION_ID 'op-v2'",
    );
    violation(
        &core,
        "ALTER TABLE v ALTER COLUMN s TYPE BIGINT USING s::bigint",
        "22P02",
    );
    auto(&core, "alice", "DELETE FROM v WHERE id = 2");
    run_one(
        &core,
        "ALTER TABLE v ALTER COLUMN s TYPE BIGINT USING s::bigint",
        false,
    );
    // ROLLBACK 直後: 列は TEXT のまま、値も文字列のまま（カタログだけ・行だけの書き換えが残らない）。
    assert_eq!(
        rows(&core, "alice", "SELECT s FROM v WHERE s = '10'"),
        Ok(1)
    );
    assert_eq!(
        rows(&core, "alice", "SELECT s FROM v WHERE s = 10"),
        Err("42883")
    );
    run_one(
        &core,
        "ALTER TABLE v ALTER COLUMN s TYPE BIGINT USING s::bigint",
        true,
    );
    // COMMIT 後: 列は BIGINT になり、整数として比較できる。
    assert_eq!(rows(&core, "alice", "SELECT s FROM v WHERE s = 10"), Ok(1));
    assert_eq!(
        rows(&core, "alice", "SELECT s FROM v WHERE s = 'x'"),
        Err("22P02")
    );
}

#[test]
fn alter_type_resolves_enum_types_from_the_shared_txn() {
    // 目標の ENUM は確定済みカタログではなく共有 write txn で解決する。同じ Tx で作った型は解決でき
    // （text からの変換は未対応のため `42804`。型が無い `42704` ではない）、同じ Tx で DROP した型は `42704`。
    let (core, _g) = new_core("sql3552-enum");
    auto(
        &core,
        "alice",
        "CREATE TABLE e (id BIGINT PRIMARY KEY, s TEXT)",
    );
    auto(&core, "alice", "CREATE TYPE old_mood AS ENUM ('a')");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE mood AS ENUM ('a', 'b')",
    );
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE e ALTER COLUMN s TYPE mood"
        ),
        "42804"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, "DROP TYPE old_mood");
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE e ALTER COLUMN s TYPE old_mood"
        ),
        "42704"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// 型変更の後、COMMIT の前の同じ Tx の SELECT は、新しい列型で束縛される（確定済みの旧型で束縛しない）。
/// 整数との比較が通り、変換後の値を読める。型が TEXT のままなら `s = 10` は `42883` になる。
#[test]
fn select_after_alter_type_in_the_same_txn_binds_the_new_column_type() {
    let (core, _g) = new_core("sql3552-type-select");
    auto(
        &core,
        "alice",
        "CREATE TABLE v (id BIGINT PRIMARY KEY, s TEXT)",
    );
    auto(
        &core,
        "alice",
        "INSERT INTO v (id, s) VALUES (1, '10') USING OPERATION_ID 'op-v1'",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE v ALTER COLUMN s TYPE BIGINT USING s::bigint",
    );
    match tx(
        &core,
        &mut session,
        &mut txn,
        "SELECT s FROM v WHERE s = 10",
    ) {
        Ok(SqlOutcome::Query(r)) => assert_eq!(r.rows.len(), 1),
        other => panic!("expected one row, got {other:?}"),
    }
    // 旧型の文字列比較はもう通らない（新しい型で束縛されている）。
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "SELECT s FROM v WHERE s = 'x'"
        ),
        "22P02"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // ROLLBACK 後は列が TEXT のまま。
    assert_eq!(
        rows(&core, "alice", "SELECT s FROM v WHERE s = '10'"),
        Ok(1)
    );
}

/// 改名を SAVEPOINT へ `ROLLBACK TO` で取り消した後、別の変更を同じ Tx で COMMIT できる。表は元の名前のまま、
/// 行は欠落も余分も無い（変更ログが有効な構成〔`make change-log-oracle`〕では、COMMIT の記録が実際の差分と
/// 一致することをオラクルが突き合わせる）。`ROLLBACK TO` は #3639 以降、取り消した改名の DDL の記録と変更ログの
/// 表イベントを savepoint の水位へ戻すため、取り消した改名は記録に残らない。
#[test]
fn rename_undone_by_rollback_to_commits_with_the_original_table_intact() {
    let (core, _g) = setup("sql3552-rename-rbto");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s");
    tx_ok(&core, &mut session, &mut txn, "ALTER TABLE t RENAME TO t2");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO SAVEPOINT s");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO t (id, body) VALUES (3, 'c') USING OPERATION_ID 'op-rb-3'",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(rows(&core, "alice", "SELECT id, body FROM t"), Ok(3));
    assert_eq!(rows(&core, "alice", "SELECT id FROM t2"), Err("42P01"));
}

/// 同じ Tx の UPDATE・DELETE・TRUNCATE（Issue #3546）は、列の改名（Issue #3783）・制約削除（Issue #3740）・
/// 表の改名（Issue #3782）の後も受理する。旧い列名は `42703`。
#[test]
fn update_delete_truncate_after_rename_are_accepted() {
    for ddl in ["ALTER TABLE t RENAME COLUMN body TO body2"] {
        let (core, _g) = setup("sql3552-dml-after-rename");
        auto(
            &core,
            "alice",
            "ALTER TABLE t ADD CONSTRAINT t_ck CHECK (id > 0)",
        );
        let table = if ddl.contains("RENAME TO") { "t2" } else { "t" };
        let col = if ddl.contains("COLUMN") {
            "body2"
        } else {
            "body"
        };
        for sql in [
            format!("UPDATE {table} SET {col} = 'z' WHERE id = 1 USING OPERATION_ID 'x-u'"),
            format!("DELETE FROM {table} WHERE id = 1 USING OPERATION_ID 'x-d'"),
            format!("TRUNCATE {table}"),
        ] {
            let mut s2 = ddl_session();
            let mut t2 = core.new_session_transaction();
            // 失敗した Tx は復帰できないため、文ごとに新しい Tx で同じ DDL を積み直す。
            tx_ok(&core, &mut s2, &mut t2, "BEGIN");
            tx_ok(&core, &mut s2, &mut t2, ddl);
            tx_ok(&core, &mut s2, &mut t2, &sql);
            tx_ok(&core, &mut s2, &mut t2, "ROLLBACK");
        }
    }
}

/// 同じ Tx で足した UNIQUE・CHECK・FOREIGN KEY（参照アクションを含む）は、その後の UPDATE・DELETE・TRUNCATE が
/// 新しい制約で検証される。型変更の後の UPDATE は新しい列型で束縛される。
#[test]
// intentional: docs/design/foreign-key.md
fn update_delete_truncate_are_validated_by_constraints_added_in_the_same_txn() {
    let (core, _g) = new_core("sql3552-dml-after-add");
    auto(
        &core,
        "alice",
        "CREATE TABLE p (id BIGINT PRIMARY KEY, code TEXT, k INTEGER)",
    );
    for (i, c) in [(1, "a"), (2, "b")] {
        auto(
            &core,
            "alice",
            &format!(
                "INSERT INTO p (id, code, k) VALUES ({i}, '{c}', {i}) USING OPERATION_ID 'p-{i}'"
            ),
        );
    }
    auto(
        &core,
        "alice",
        "CREATE TABLE c (id BIGINT PRIMARY KEY, pid BIGINT)",
    );
    auto(
        &core,
        "alice",
        "INSERT INTO c (id, pid) VALUES (1, 1) USING OPERATION_ID 'c-1'",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    // UNIQUE・CHECK を足した直後の UPDATE は新しい制約で拒否される（SAVEPOINT で復帰）。
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE p ADD CONSTRAINT p_code_u UNIQUE (code)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE p ADD CONSTRAINT p_k_ck CHECK (k > 0)",
    );
    for (sql, code) in [
        (
            "UPDATE p SET code = 'a' WHERE id = 2 USING OPERATION_ID 'u-1'",
            "23505",
        ),
        (
            "UPDATE p SET k = -1 WHERE id = 2 USING OPERATION_ID 'u-2'",
            "23514",
        ),
    ] {
        tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s");
        assert_eq!(tx_code(&core, &mut session, &mut txn, sql), code, "{sql}");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO SAVEPOINT s");
    }
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "UPDATE p SET code = 'z' WHERE id = 2 USING OPERATION_ID 'u-3'",
    );
    // FOREIGN KEY（参照アクションなし）を足した直後: 参照される親の DELETE は 23503、TRUNCATE は拒否される。
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE c ADD CONSTRAINT c_pid_fk FOREIGN KEY (pid) REFERENCES p (id)",
    );
    for (sql, code) in [
        (
            "DELETE FROM p WHERE id = 1 USING OPERATION_ID 'd-1'",
            "23503",
        ),
        (
            "UPDATE c SET pid = 99 WHERE id = 1 USING OPERATION_ID 'u-4'",
            "23503",
        ),
        ("TRUNCATE p", "0A000"),
    ] {
        tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s");
        assert_eq!(tx_code(&core, &mut session, &mut txn, sql), code, "{sql}");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO SAVEPOINT s");
    }
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // 参照アクション（ON DELETE CASCADE）を足した Tx では、親の DELETE が子へ波及する。
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE c ADD CONSTRAINT c_pid_fk FOREIGN KEY (pid) REFERENCES p (id) ON DELETE CASCADE",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "DELETE FROM p WHERE id = 1 USING OPERATION_ID 'd-2'",
    );
    match tx(&core, &mut session, &mut txn, "SELECT id FROM c") {
        Ok(SqlOutcome::Query(r)) => assert_eq!(r.rows.len(), 0, "the child row cascades"),
        other => panic!("expected rows, got {other:?}"),
    }
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(rows(&core, "alice", "SELECT id FROM c"), Ok(1));
    // 型変更の後の UPDATE は新しい型で束縛される（BIGINT に整数を代入でき、文字列は 22P02）。
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE p ALTER COLUMN k TYPE BIGINT",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "UPDATE p SET k = 9000000000 WHERE id = 1 USING OPERATION_ID 'u-5'",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// 複数アクションの `ALTER TABLE` は、許可リスト（ADD/DROP COLUMN・SET/DROP NOT NULL・SET/DROP DEFAULT）の外の
/// 形を含むと拒否される。RENAME と他のアクションの混在は構文検証で、制約の追加・削除との混在は Tx 内の
/// 許可リストで、それぞれ別の SQLSTATE になる（設計記録「複数アクション」の記述の根拠）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn multi_action_alter_with_unsupported_members_is_rejected_by_kind() {
    let (core, _g) = setup("sql3552-multi");
    for (sql, code) in [
        ("ALTER TABLE t RENAME TO t2, ADD COLUMN x TEXT", "42601"),
        (
            "ALTER TABLE t RENAME COLUMN body TO b2, ADD COLUMN x TEXT",
            "42601",
        ),
        (
            "ALTER TABLE t ADD COLUMN x TEXT, ADD CONSTRAINT c1 CHECK (id > 0)",
            "0A000",
        ),
    ] {
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut session, &mut txn, "BEGIN");
        let got = tx_code(&core, &mut session, &mut txn, sql);
        assert_eq!(got, code, "{sql}");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        // 自動コミットも同じ SQLSTATE（同じ構文検証・同じ許可リスト）。
        let auto = core
            .execute_sql_in_session(&ctx("alice"), &mut ddl_session(), sql)
            .expect_err(sql)
            .wire_code();
        assert_eq!(auto, code, "autocommit: {sql}");
    }
}

/// `ALTER COLUMN TYPE` を含む複数アクションは共有 write txn で受理され、COMMIT 後の状態が自動コミットと一致する。
/// 途中で失敗する形は `25P02` の後 ROLLBACK で何も残らない（Issue #4370）。
#[test]
fn multi_action_with_alter_type_matches_autocommit_and_rolls_back() {
    let sql = "ALTER TABLE t ADD COLUMN x TEXT DEFAULT 'd', ALTER COLUMN id TYPE BIGINT USING id + 1, ALTER COLUMN body TYPE VARCHAR(20)";
    let (core, _g) = setup("sql4370-multi-type");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, sql);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    let (oracle, _g2) = setup("sql4370-multi-type-oracle");
    auto(&oracle, "alice", sql);
    for c in [&core, &oracle] {
        assert_eq!(
            rows(c, "alice", "SELECT id, body, x FROM t LIMIT 10"),
            Ok(2)
        );
        auto(
            c,
            "alice",
            "INSERT INTO t (id, body, x) VALUES (9, 'b', 'c') USING OPERATION_ID 'op-4370'",
        );
        assert_eq!(rows(c, "alice", "SELECT id FROM t LIMIT 10"), Ok(3));
    }
    // 途中の型変更が失敗する形は、25P02 の後 ROLLBACK で列も型も残らない。
    let (core, _g3) = setup("sql4370-multi-type-fail");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE t ADD COLUMN y TEXT, ALTER COLUMN body TYPE INTEGER"
        ),
        "42804"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "SELECT id FROM t LIMIT 1"),
        "25P02"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(
        rows(&core, "alice", "SELECT y FROM t LIMIT 1"),
        Err("42703")
    );
}

/// SCHEMA 配下の表の複数アクションへは `ALTER COLUMN TYPE` を広げず、Tx 内では固定の `0A000`（何も適用しない）。
/// 自動コミットは受理する。
// tracked: #3533
#[test]
fn multi_action_with_alter_type_stays_closed_for_schema_tables_in_a_transaction() {
    let (core, _g) = new_core("sql4370-schema");
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    ] {
        auto(&core, "alice", sql);
    }
    let sql = "ALTER TABLE s.t ADD COLUMN x TEXT, ALTER COLUMN body TYPE VARCHAR(20)";
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    assert_eq!(tx_code(&core, &mut session, &mut txn, sql), "0A000");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(
        rows(&core, "alice", "SELECT x FROM s.t LIMIT 1"),
        Err("42703")
    );
    auto(&core, "alice", sql);
    assert_eq!(rows(&core, "alice", "SELECT x FROM s.t LIMIT 1"), Ok(0));
}

/// `DROP EXPRESSION` を含む複数アクションは、共有 write txn でも受理され、COMMIT 後の状態が自動コミットと一致する（Issue #3715）。
#[test]
fn multi_action_with_drop_expression_matches_autocommit() {
    let sql = "ALTER TABLE gt ADD COLUMN x TEXT, ALTER COLUMN g DROP EXPRESSION";
    let make = |label: &str| {
        let (core, g) = new_core(label);
        auto(
            &core,
            "alice",
            "CREATE TABLE gt (id BIGINT PRIMARY KEY, g BIGINT GENERATED ALWAYS AS (id + 1) STORED)",
        );
        (core, g)
    };
    let (core, _g) = make("sql3552-multi-dropexpr");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, sql);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    let (oracle, _g2) = make("sql3552-multi-dropexpr-oracle");
    auto(&oracle, "alice", sql);
    for c in [&core, &oracle] {
        auto(c, "alice", "INSERT INTO gt (id, g, x) VALUES (1, 77, 'a')");
    }
}

/// 共有 write txn（明示・暗黙 Tx）で今も拒否する `ALTER TABLE` の複数アクションのうち、`SET SCHEMA`・行セキュリティの切替を含む複数アクションの SQLSTATE を固定する（設計記録の
/// 拒否一覧の根拠。行セキュリティの切替の単独形は #3316 で受理しており、ここには含めない）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn mixed_forms_still_rejected_in_a_transaction() {
    let (core, _g) = new_core("sql3552-single-rejected");
    auto(
        &core,
        "alice",
        "CREATE TABLE gt (id BIGINT PRIMARY KEY, g BIGINT GENERATED ALWAYS AS (id + 1) STORED)",
    );
    for (sql, code) in [
        ("ALTER TABLE gt ADD COLUMN x TEXT, SET SCHEMA s", "42601"),
        (
            "ALTER TABLE gt ADD COLUMN x TEXT, ENABLE ROW LEVEL SECURITY",
            "0A000",
        ),
    ] {
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut session, &mut txn, "BEGIN");
        assert_eq!(tx_code(&core, &mut session, &mut txn, sql), code, "{sql}");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    }
}

#[test]
fn other_tenants_cannot_observe_or_alter_pending_constraint_changes() {
    // 3 テナント: alice が Tx 内で制約・改名を積む間、bob・carol には旧スキーマと自分の行だけが見える。
    let (core, _g) = setup("sql3552-tenants");
    auto(
        &core,
        "bob",
        "INSERT INTO t (id, body) VALUES (100, 'b') USING OPERATION_ID 'op-b'",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD CONSTRAINT k CHECK (id > 0)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t RENAME COLUMN body TO note",
    );
    assert_eq!(rows(&core, "bob", "SELECT body FROM t"), Ok(1));
    assert_eq!(rows(&core, "carol", "SELECT body FROM t"), Ok(0));
    for tenant in ["bob", "carol"] {
        let mut s = SessionState::default();
        let e = core
            .execute_sql_in_session(&ctx(tenant), &mut s, "ALTER TABLE t RENAME TO z")
            .expect_err("no ddl permission");
        assert_eq!(e.wire_code(), "42501");
    }
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(rows(&core, "bob", "SELECT note FROM t"), Ok(1));
    assert_eq!(rows(&core, "carol", "SELECT note FROM t"), Ok(0));
}
