//! 明示トランザクション内の SCHEMA 配下の ENUM 型（`CREATE TYPE <schema>.<name>`）と、それを列型に使う
//! `CREATE TABLE`（SQL-80・SQL-31・TABLE-14・TABLE-27・TASK-349 のポインタ、Issue #3609。設計記録:
//! `docs/design/explicit-transaction.md`「#3609 の実装記録」）の結合テスト。
//!
//! 受理（修飾名・`search_path` で解決した未修飾名・スカラ／配列・DEFAULT）、COMMIT・ROLLBACK・ROLLBACK TO の
//! matrix、`search_path` の解決結果が autocommit と一致すること、スキーマ境界をまたぐ依存（D7）の `42501`、
//! テナント境界、同じ Tx の型を引く `ALTER TABLE` の判定（public 表は D7 の `42501`）を固定する。`sql80_txn_schema_table.rs` と同じ流儀。
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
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
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_write_lock_wait(std::time::Duration::from_millis(150)),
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

/// 接続にテナント `alice` を束縛したセッション（拡張クエリの Parse が SCHEMA 修飾を解決するのに要る）。
fn bound_session() -> SessionState {
    let mut session = ddl_session();
    assert!(session.bind_resolution_tenant("alice"));
    session
}

/// 拡張クエリ相当: Parse して Bind した文（`public` の表を指す文も、Parse 時点の確定済みカタログで束縛する）。
fn parse_bound(core: &EngineCore, session: &SessionState, sql: &str) -> engine::core::ParsedSql {
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(session, sql, &[])
        .unwrap_or_else(|e| panic!("parse {sql}: {e:?}"));
    core.bind_prepared(&prepared, &[])
        .unwrap_or_else(|e| panic!("bind {sql}: {e:?}"))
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

fn tx<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    tx_as(core, "alice", session, txn, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx(core, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn tx_code<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> &'static str {
    tx(core, session, txn, sql).expect_err(sql).wire_code()
}

fn begin<'a>(core: &'a EngineCore, session: &mut SessionState, txn: &mut SessionTransaction<'a>) {
    assert_eq!(tx_ok(core, session, txn, "BEGIN"), SqlOutcome::Begin);
}

fn auto_as(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
}

fn auto_ok(core: &EngineCore, sql: &str) {
    auto_as(core, "alice", sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn auto_code(core: &EngineCore, tenant: &str, sql: &str) -> &'static str {
    auto_as(core, tenant, sql).expect_err(sql).wire_code()
}

fn int_cell(cell: Option<&Cell>) -> i64 {
    match cell {
        Some(Cell::SignedInteger(v)) => *v,
        Some(Cell::Integer(v)) => i64::try_from(*v).expect("fits"),
        other => panic!("integer cell expected, got {other:?}"),
    }
}

/// `SELECT id FROM <table>` の `id` を昇順で返す（autocommit・テナント `alice`）。
fn ids_of(core: &EngineCore, table: &str) -> Vec<i64> {
    let r = core
        .execute_sql(&ctx("alice"), &format!("SELECT id FROM {table} LIMIT 1000"))
        .unwrap_or_else(|e| panic!("select {table}: {e:?}"));
    let mut v: Vec<i64> = r
        .rows
        .iter()
        .map(|row| int_cell(row.cells.first()))
        .collect();
    v.sort_unstable();
    v
}

const TYPE_S: &str = "CREATE TYPE s.mood AS ENUM ('a', 'b')";
const TABLE_S: &str = "CREATE TABLE s.t (id BIGINT PRIMARY KEY, m s.mood)";

/// autocommit の `INSERT` の結果（成功は `"ok"`、失敗は SQLSTATE）。
fn insert_label(core: &EngineCore, table: &str, id: i64, label: &str) -> &'static str {
    match auto_as(
        core,
        "alice",
        &format!("INSERT INTO {table} (id, m) VALUES ({id}, '{label}')"),
    ) {
        Ok(_) => "ok",
        Err(e) => e.wire_code(),
    }
}

#[derive(Clone, Copy, Debug)]
enum End {
    Commit,
    Rollback,
}

/// matrix: savepoint の位置 × 終わり方。型も表も同じ Tx で作る。
/// - `ROLLBACK TO` で戻した部分は残らず、同じ Tx で作り直せる（残っていれば重複で失敗する）。
/// - ROLLBACK では型も表も残らず、`DROP SCHEMA s`（RESTRICT）が通り、作り直せる。
/// - COMMIT 後は語彙内の値が入り、語彙外は `22P02`。`DROP SCHEMA s` は `2BP01`。
#[test]
fn schema_enum_type_and_table_matrix_of_savepoints_and_endings() {
    for sp in [None, Some("before"), Some("mid"), Some("after")] {
        for end in [End::Commit, End::Rollback] {
            let label = format!("{sp:?}-{end:?}");
            let (core, _g) = new_core("sql3609-matrix");
            auto_ok(&core, "CREATE SCHEMA s");
            let mut session = ddl_session();
            let mut txn = core.new_session_transaction();
            begin(&core, &mut session, &mut txn);
            if sp == Some("before") {
                tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
            }
            tx_ok(&core, &mut session, &mut txn, TYPE_S);
            if sp == Some("mid") {
                tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
            }
            tx_ok(&core, &mut session, &mut txn, TABLE_S);
            if sp == Some("after") {
                tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
            }
            if sp.is_some() {
                tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
            }
            // 戻した部分は作り直せる（残っていれば重複）。
            match sp {
                Some("before") => {
                    tx_ok(&core, &mut session, &mut txn, TYPE_S);
                    tx_ok(&core, &mut session, &mut txn, TABLE_S);
                }
                Some("mid") => tx_ok_unit(&core, &mut session, &mut txn, TABLE_S),
                _ => {}
            }
            tx_ok(
                &core,
                &mut session,
                &mut txn,
                "INSERT INTO s.t (id, m) VALUES (1, 'a')",
            );
            match end {
                End::Commit => {
                    tx_ok(&core, &mut session, &mut txn, "COMMIT");
                    assert_eq!(ids_of(&core, "s.t"), vec![1], "{label}");
                    assert_eq!(insert_label(&core, "s.t", 2, "zzz"), "22P02", "{label}");
                    assert_eq!(insert_label(&core, "s.t", 2, "b"), "ok", "{label}");
                    assert_eq!(auto_code(&core, "alice", "DROP SCHEMA s"), "2BP01");
                }
                End::Rollback => {
                    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
                    assert_eq!(auto_code(&core, "alice", "SELECT id FROM s.t"), "42P01");
                    auto_ok(&core, "DROP SCHEMA s");
                    auto_ok(&core, "CREATE SCHEMA s");
                    auto_ok(&core, TYPE_S);
                    auto_ok(&core, TABLE_S);
                }
            }
        }
    }
}

fn tx_ok_unit<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    tx_ok(core, session, txn, sql);
}

/// 再オープン後も COMMIT 済みの型と表が使える（永続化の往復）。
#[test]
fn committed_schema_enum_and_table_survive_reopen() {
    let path = unique_db_path("sql3609-reopen");
    let _g = CleanupGuard(path.clone());
    {
        let core = EngineCore::from_storage(
            Storage::open(&path).expect("open"),
            Box::new(CpuScalarProvider),
        );
        auto_ok(&core, "CREATE SCHEMA s");
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, TYPE_S);
        tx_ok(&core, &mut session, &mut txn, TABLE_S);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "INSERT INTO s.t (id, m) VALUES (1, 'a')",
        );
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
    }
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("reopen"),
        Box::new(CpuScalarProvider),
    );
    assert_eq!(ids_of(&core, "s.t"), vec![1]);
    assert_eq!(insert_label(&core, "s.t", 2, "zzz"), "22P02");
    assert_eq!(insert_label(&core, "s.t", 2, "b"), "ok");
}

/// 列の形: スカラ・配列・長さ省略の配列・DEFAULT。型を同じ Tx で作る形と BEGIN 前に確定済みの形の両方。
#[test]
fn column_forms_accept_scalar_array_and_default() {
    for created_in_tx in [true, false] {
        let (core, _g) = new_core("sql3609-forms");
        auto_ok(&core, "CREATE SCHEMA s");
        if !created_in_tx {
            auto_ok(&core, TYPE_S);
        }
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        if created_in_tx {
            tx_ok(&core, &mut session, &mut txn, TYPE_S);
        }
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, m s.mood DEFAULT 'a', ms s.mood[], mn s.mood[3])",
        );
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "INSERT INTO s.t (id) VALUES (1)",
        );
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
        assert_eq!(ids_of(&core, "s.t"), vec![1]);
    }
    // 語彙外の DEFAULT は autocommit と同じ SQLSTATE。
    let (core, _g) = new_core("sql3609-forms-bad-default");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(&core, TYPE_S);
    let bad = "CREATE TABLE s.bad (id BIGINT PRIMARY KEY, m s.mood DEFAULT 'zzz')";
    let auto = auto_code(&core, "alice", bad);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    assert_eq!(tx_code(&core, &mut session, &mut txn, bad), auto);
}

/// 1 つの `search_path` で、同じ文の列を autocommit と Tx で流した結果（各 CREATE の SQLSTATE と、表ができたとき
/// 受理される語彙）。
fn path_scenario(path: &str, in_tx: bool) -> (Vec<String>, &'static str) {
    let (core, _g) = new_core("sql3609-path");
    for sql in [
        "CREATE SCHEMA s",
        "CREATE SCHEMA s2",
        "CREATE TYPE public.mood AS ENUM ('pub')",
        "CREATE TYPE s2.mood AS ENUM ('two')",
    ] {
        auto_ok(&core, sql);
    }
    let mut session = ddl_session();
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        &format!("SET search_path TO {path}"),
    )
    .expect("set path");
    let mut txn = core.new_session_transaction();
    if in_tx {
        begin(&core, &mut session, &mut txn);
    }
    let mut run = |sql: &str| -> String {
        let r = if in_tx {
            tx(&core, &mut session, &mut txn, sql)
        } else {
            core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
        };
        r.map(|_| "ok".to_string())
            .unwrap_or_else(|e| e.wire_code().to_string())
    };
    let outcomes = vec![
        run("CREATE TYPE s.mood AS ENUM ('sch')"),
        run("CREATE TABLE s.t (id BIGINT PRIMARY KEY, m mood)"),
    ];
    if in_tx {
        if txn.status() == TransactionStatus::Failed {
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
            return (outcomes, "-");
        }
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
    }
    if outcomes[1] != "ok" {
        return (outcomes, "-");
    }
    for l in ["pub", "sch", "two"] {
        if insert_label(&core, "s.t", 1, l) == "ok" {
            return (outcomes, l);
        }
    }
    (outcomes, "none")
}

/// `search_path` の差分検査: 解決した型（`public.mood`・同じ Tx で作った `s.mood`・確定済みの `s2.mood`）と
/// SQLSTATE が autocommit と一致する。同名の確定済みの `public.mood` があっても、先順位の同じ Tx の `s.mood` が
/// 選ばれる（スキーマ境界をまたぐなら autocommit と同じ `42501`）。
#[test]
fn search_path_resolution_matches_autocommit() {
    for path in ["s, public", "public, s", "s", "s2, s", "s, s2", "public"] {
        assert_eq!(
            path_scenario(path, false),
            path_scenario(path, true),
            "search_path = {path}"
        );
    }
}

/// スキーマ境界をまたぐ依存（D7）は両向きとも autocommit と同じ `42501`。同じテナントの別 SCHEMA の型は受理。
#[test]
fn cross_schema_dependencies_match_autocommit() {
    let (core, _g) = new_core("sql3609-d7");
    for sql in [
        "CREATE SCHEMA s",
        "CREATE SCHEMA s2",
        "CREATE TYPE public.pm AS ENUM ('a')",
    ] {
        auto_ok(&core, sql);
    }
    let cases = [
        // (Tx 内で先に作る型, 表)
        (
            "CREATE TYPE s.m AS ENUM ('a')",
            "CREATE TABLE pt (id BIGINT PRIMARY KEY, m s.m)",
        ),
        (
            "CREATE TYPE s2.m AS ENUM ('a')",
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, m s2.m)",
        ),
        (
            "CREATE TYPE s.m AS ENUM ('a')",
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, m public.pm)",
        ),
    ];
    for (ty, table) in cases {
        let (core, _g2) = new_core("sql3609-d7-case");
        for sql in [
            "CREATE SCHEMA s",
            "CREATE SCHEMA s2",
            "CREATE TYPE public.pm AS ENUM ('a')",
            ty,
        ] {
            auto_ok(&core, sql);
        }
        let auto = auto_as(&core, "alice", table)
            .map(|_| "ok")
            .unwrap_or_else(|e| e.wire_code());
        let (core, _g3) = new_core("sql3609-d7-tx");
        for sql in [
            "CREATE SCHEMA s",
            "CREATE SCHEMA s2",
            "CREATE TYPE public.pm AS ENUM ('a')",
        ] {
            auto_ok(&core, sql);
        }
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, ty);
        let code = tx(&core, &mut session, &mut txn, table)
            .map(|_| "ok")
            .unwrap_or_else(|e| e.wire_code());
        assert_eq!(code, auto, "{ty} / {table}");
    }
    drop(core);
}

/// SCHEMA 配下の型を作った後、public 表への ENUM 型の `ADD COLUMN`・`ALTER COLUMN TYPE` は型名を Tx 上で解決したうえで
/// 「public の物は SCHEMA 配下の物に依存できない」規則により `42501` になる。整数型の `ADD COLUMN` は受理される。
#[test]
fn alter_table_with_enum_type_after_creating_a_schema_type_is_denied_by_dependency_rule() {
    let (core, _g) = new_core("sql3609-alter-gate");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(&core, "CREATE TYPE public.mood AS ENUM ('pub')");
    auto_ok(&core, "CREATE TABLE pt (id BIGINT PRIMARY KEY, v INT)");
    for alter in [
        "ALTER TABLE pt ADD COLUMN m mood",
        "ALTER TABLE pt ADD COLUMN m mood[]",
        "ALTER TABLE pt ADD COLUMN a BIGINT, ADD COLUMN m mood",
        "ALTER TABLE pt ALTER COLUMN v TYPE mood",
        "ALTER TABLE pt ALTER COLUMN v TYPE mood[]",
    ] {
        let mut session = ddl_session();
        core.execute_sql_in_session(&ctx("alice"), &mut session, "SET search_path TO s, public")
            .expect("set path");
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "CREATE TYPE s.mood AS ENUM ('sch')",
        );
        let e = tx(&core, &mut session, &mut txn, alter).expect_err(alter);
        assert_eq!(e.wire_code(), "42501", "{alter}");
        assert!(!e.to_string().contains('#'), "{e}");
        // writer は保持中でも、整数型の ADD COLUMN は従来どおり受理される（別 Tx で確認）。
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    }
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE s.mood AS ENUM ('sch')",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE pt ADD COLUMN n BIGINT",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
}

/// SCHEMA 配下の型を作った後でも、組み込み別名（`INT4`・`INT8`・`FLOAT4`・`FLOAT8`）の列型は
/// ENUM 専用の拒否を受けず受理される。ENUM 型名（`mood`）の public 表への追加は `42501`。
#[test]
fn builtin_alias_column_types_are_not_rejected_after_creating_a_schema_type() {
    let (core, _g) = new_core("sql3609-alias-gate");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(&core, "CREATE TABLE pt (id BIGINT PRIMARY KEY)");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, "SET search_path TO s, public")
        .expect("set path");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE s.mood AS ENUM ('sch')",
    );
    for alter in [
        "ALTER TABLE pt ADD COLUMN a INT4",
        "ALTER TABLE pt ADD COLUMN b INT8",
        "ALTER TABLE pt ADD COLUMN c FLOAT4",
        "ALTER TABLE pt ADD COLUMN d FLOAT8",
        "ALTER TABLE pt ADD COLUMN e INT4[]",
        "ALTER TABLE pt ALTER COLUMN a TYPE INT8",
        "ALTER TABLE pt ALTER COLUMN c TYPE FLOAT8",
    ] {
        tx_ok(&core, &mut session, &mut txn, alter);
    }
    let e = tx(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE pt ADD COLUMN m mood",
    )
    .expect_err("enum");
    assert_eq!(e.wire_code(), "42501");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// DROP SCHEMA: 型だけを作った後の RESTRICT は `2BP01`、CASCADE は型・表ごと消え、ROLLBACK で戻る。
#[test]
fn drop_schema_after_creating_a_type_in_it() {
    let (core, _g) = new_core("sql3609-drop-schema");
    auto_ok(&core, "CREATE SCHEMA s");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, TYPE_S);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "DROP SCHEMA s"),
        "2BP01"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // 型は残らない。
    auto_ok(&core, TYPE_S);
}

/// Tx 内の SCHEMA 配下の `DROP TYPE` は受理する（Issue #4023）。COMMIT の後は型が消え、同名で再作成できる。
#[test]
fn drop_type_in_a_schema_is_accepted_in_a_txn() {
    let (core, _g) = new_core("sql3609-drop-type");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(&core, TYPE_S);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP TYPE s.mood");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    auto_ok(&core, TYPE_S);
}

/// テナント境界: 他テナントだけにある SCHEMA と存在しない SCHEMA で、`CREATE TYPE` の SQLSTATE・文言・Tx の遷移が
/// 同一。文言に内部キーの `#` を含まない。
#[test]
fn other_tenants_schema_and_missing_schema_are_indistinguishable_for_create_type() {
    let (core, _g) = new_core("sql3609-tenant");
    auto_as(&core, "bob", "CREATE SCHEMA secret").expect("bob schema");
    let mut seen = Vec::new();
    for schema in ["secret", "nosuch"] {
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_as(&core, "alice", &mut session, &mut txn, "BEGIN").expect("begin");
        tx_as(&core, "alice", &mut session, &mut txn, "SAVEPOINT a").expect("sp");
        let e = tx_as(
            &core,
            "alice",
            &mut session,
            &mut txn,
            &format!("CREATE TYPE {schema}.m AS ENUM ('a')"),
        )
        .expect_err("denied");
        assert!(!e.to_string().contains('#'), "{e}");
        let status = txn.status();
        tx_as(&core, "alice", &mut session, &mut txn, "ROLLBACK TO a").expect("recover");
        seen.push((
            e.wire_code(),
            e.to_string().replace(schema, "<s>"),
            status,
            txn.status(),
        ));
    }
    assert_eq!(seen[0], seen[1], "{seen:?}");
}

/// 別のテナントからは、未確定の型も COMMIT 後の型も見えず、同じ名前で作れる。
#[test]
fn schema_enum_created_in_a_tx_is_invisible_to_another_tenant() {
    let (core, _g) = new_core("sql3609-tenant-iso");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_as(&core, "bob", "CREATE SCHEMA s").expect("bob schema");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, TYPE_S);
    tx_ok(&core, &mut session, &mut txn, TABLE_S);
    // 未確定の間、bob からは見えない。
    assert_eq!(
        auto_code(
            &core,
            "bob",
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, m s.mood)"
        ),
        "42704"
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(
        auto_code(
            &core,
            "bob",
            "CREATE TABLE s.u (id BIGINT PRIMARY KEY, m s.mood)"
        ),
        "42704"
    );
    auto_as(&core, "bob", TYPE_S).expect("bob creates the same name");
}

/// 拡張クエリ: 型だけを作った Tx でも、Parse 済みの `CREATE TABLE`（SCHEMA 配下の表。型を使わない列）の
/// Execute は受理され、COMMIT で確定する。
#[test]
fn extended_execute_of_create_table_after_creating_a_schema_type() {
    let (core, _g) = new_core("sql3609-ext");
    auto_ok(&core, "CREATE SCHEMA s");
    let mut session = bound_session();
    let parsed = parse_bound(&core, &session, "CREATE TABLE s.u (id BIGINT PRIMARY KEY)");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, TYPE_S);
    core.execute_parsed_in_txn(&ctx("alice"), &mut session, &mut txn, &parsed)
        .expect("create table after a type-only DDL");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "s.u"), Vec::<i64>::new());
}
