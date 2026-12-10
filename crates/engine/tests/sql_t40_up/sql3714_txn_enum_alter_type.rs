//! 明示トランザクション内で作った ENUM 型を `ALTER COLUMN TYPE`・`ADD COLUMN` の列型に使う形と、ENUM 列への
//! DML の値解決が write txn を読むことの結合テスト（SQL-80・TABLE-19・TABLE-27 のポインタ、Issue #3714。設計記録:
//! `docs/design/explicit-transaction.md`「#3714 の実装記録」）。
//!
//! 受理は「autocommit で同じ DDL を確定させた世界」の結果との一致で固定する（ENUM を目標にする
//! `ALTER COLUMN TYPE` は autocommit でも変換規則の外で `42804`）。絶対値の SQLSTATE も併せて固定する。
use std::sync::Arc;

use engine::core::{EngineCore, PreparedSql};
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
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_write_lock_wait(std::time::Duration::from_millis(150)),
        CleanupGuard(path),
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn session_for(tenant: &str) -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant(tenant));
    s
}

fn code_of(r: Result<SqlOutcome, SqlSurfaceError>) -> &'static str {
    match r {
        Ok(_) => "ok",
        Err(e) => {
            assert!(!e.to_string().contains('#'), "internal key leaked: {e}");
            e.wire_code()
        }
    }
}

fn auto(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> &'static str {
    code_of(core.execute_sql_in_session(&ctx(tenant), s, sql))
}

fn setup(core: &EngineCore, tenant: &str, s: &mut SessionState, sqls: &[&str]) {
    for sql in sqls {
        assert_eq!(auto(core, tenant, s, sql), "ok", "{sql}");
    }
}

fn tx<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> &'static str {
    code_of(core.execute_sql_in_txn(&ctx(tenant), s, txn, sql))
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    assert_eq!(tx(core, "alice", s, txn, sql), "ok", "{sql}");
}

fn tx_is<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
    expect: &str,
) {
    assert_eq!(tx(core, "alice", s, txn, sql), expect, "{sql}");
}

/// 前提 `pre`（autocommit）の後、`ddls` を Tx 内（Tx 版）と autocommit（オラクル）で流し、最後の `stmt` の
/// SQLSTATE を `(Tx 版, オラクル)` で返す。
fn tx_vs_oracle(
    label: &str,
    pre: &[&str],
    ddls: &[&str],
    stmt: &str,
) -> (&'static str, &'static str) {
    let (core, _g) = new_core(&format!("sql3714-{label}-tx"));
    let mut s = session_for("alice");
    setup(&core, "alice", &mut s, pre);
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    for d in ddls {
        tx_ok(&core, &mut s, &mut txn, d);
    }
    let got = tx(&core, "alice", &mut s, &mut txn, stmt);
    tx(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    let (core, _g2) = new_core(&format!("sql3714-{label}-auto"));
    let mut s = session_for("alice");
    setup(&core, "alice", &mut s, pre);
    setup(&core, "alice", &mut s, ddls);
    (got, auto(&core, "alice", &mut s, stmt))
}

fn check(label: &str, pre: &[&str], ddls: &[&str], stmt: &str, expect: &str) {
    let (got, oracle) = tx_vs_oracle(label, pre, ddls, stmt);
    assert_eq!(got, expect, "{label}: {stmt}");
    assert_eq!(got, oracle, "{label}: tx vs autocommit: {stmt}");
}

const PT: &str = "CREATE TABLE pt (id BIGINT PRIMARY KEY, c INT)";
const ALTER_MOOD: &str = "ALTER TABLE pt ALTER COLUMN c TYPE mood";
const PRE_C: [&str; 4] = [
    "CREATE SCHEMA s",
    "CREATE TYPE public.mood AS ENUM ('p')",
    PT,
    "SET search_path TO s, public",
];

/// 型名の解決元を判別できる組（A・B・C・D・H）。同じ Tx の型を引き、確定済みの同名の別の型へ誤解決しない。
#[test]
fn alter_column_type_resolves_the_enum_type_from_the_write_txn() {
    // A: 同じ Tx で作った public の型。ENUM への変更は autocommit と同じ 42804。
    check(
        "a",
        &[PT],
        &["CREATE TYPE mood AS ENUM ('a')"],
        ALTER_MOOD,
        "42804",
    );
    // B: 確定済みの型を同じ Tx で DROP すると 42704。
    check(
        "b",
        &[PT, "CREATE TYPE mood AS ENUM ('a')"],
        &["DROP TYPE mood"],
        ALTER_MOOD,
        "42704",
    );
    // C: path=s,public。確定済みの public.mood があっても同じ Tx の s.mood へ解決し、D7 で 42501。
    check(
        "c",
        &PRE_C,
        &["CREATE TYPE s.mood AS ENUM ('s')"],
        ALTER_MOOD,
        "42501",
    );
    // D: path=public,s。確定済みの s.mood があっても同じ Tx の public.mood へ解決する。
    check(
        "d",
        &[
            "CREATE SCHEMA s",
            "CREATE TYPE s.mood AS ENUM ('s')",
            PT,
            "SET search_path TO public, s",
        ],
        &["CREATE TYPE public.mood AS ENUM ('p')"],
        ALTER_MOOD,
        "42804",
    );
    // H: ADD COLUMN は従来どおり 42501（D7 が先）。
    check(
        "h",
        &PRE_C,
        &["CREATE TYPE s.mood AS ENUM ('s')"],
        "ALTER TABLE pt ADD COLUMN m mood",
        "42501",
    );
}

/// 失敗した `ALTER COLUMN TYPE` の後に savepoint へ戻って続行できる。ROLLBACK TO で型も戻る。
#[test]
fn failed_alter_column_type_can_be_recovered_with_rollback_to() {
    let (core, _g) = new_core("sql3714-rollback-to");
    let mut s = session_for("alice");
    setup(&core, "alice", &mut s, &[PT]);
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut s, &mut txn, "CREATE TYPE mood AS ENUM ('a')");
    tx_is(&core, &mut s, &mut txn, ALTER_MOOD, "42804");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO a");
    tx_is(&core, &mut s, &mut txn, ALTER_MOOD, "42704");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO a");
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
}

/// SCHEMA 配下の表（E・F）。ENUM 列の追加は受理され、ENUM への変更は autocommit と同じ結果になる。
#[test]
fn schema_table_accepts_enum_columns_and_matches_autocommit() {
    let pre = [
        "CREATE SCHEMA s",
        "CREATE SCHEMA s2",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body INT)",
        "CREATE TYPE s2.other AS ENUM ('x')",
    ];
    let ddl = ["CREATE TYPE s.mood AS ENUM ('a', 'b')"];
    for stmt in [
        "ALTER TABLE s.t ADD COLUMN m s.mood",
        "ALTER TABLE s.t ADD COLUMN m s.mood[]",
        "ALTER TABLE s.t ADD COLUMN m s.mood, ADD COLUMN n BIGINT",
        "ALTER TABLE s.t ADD COLUMN m s2.other",
    ] {
        check("f", &pre, &ddl, stmt, "ok");
    }
    for stmt in [
        "ALTER TABLE s.t ALTER COLUMN body TYPE s.mood",
        "ALTER TABLE s.t ALTER COLUMN body TYPE s.mood[]",
    ] {
        check("e", &pre, &ddl, stmt, "42804");
    }
    // public の型は SCHEMA 配下の表の依存先にできない（D7）。
    check(
        "pub",
        &pre,
        &["CREATE TYPE public.pm AS ENUM ('a')"],
        "ALTER TABLE s.t ADD COLUMN m public.pm",
        "42501",
    );
}

/// 同じ Tx で DROP した SCHEMA 配下の型は 42704。
#[test]
fn dropped_schema_enum_type_is_not_resolved_for_alter_column_type() {
    check(
        "drop-s",
        &[
            "CREATE SCHEMA s",
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body INT)",
            "CREATE TYPE s.mood AS ENUM ('a')",
        ],
        &["DROP TYPE s.mood"],
        "ALTER TABLE s.t ALTER COLUMN body TYPE s.mood",
        "42704",
    );
}

/// ENUM 列を足した型は DROP できず（2BP01）、COMMIT 後も列と型が残る。ROLLBACK では残らない。
#[test]
fn enum_column_added_in_a_schema_table_depends_on_the_type() {
    let pre = [
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY)",
    ];
    let (core, _g) = new_core("sql3714-dep");
    let mut s = session_for("alice");
    setup(&core, "alice", &mut s, &pre);
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE TYPE s.mood AS ENUM ('a', 'b')",
    );
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "ALTER TABLE s.t ADD COLUMN m s.mood",
    );
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT x");
    tx_is(&core, &mut s, &mut txn, "DROP TYPE s.mood", "2BP01");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO x");
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert_eq!(
        auto(
            &core,
            "alice",
            &mut s,
            "INSERT INTO s.t (id, m) VALUES (1, 'a') USING OPERATION_ID 'op-3714-1'"
        ),
        "ok"
    );
    assert_eq!(
        auto(
            &core,
            "alice",
            &mut s,
            "INSERT INTO s.t (id, m) VALUES (2, 'zz') USING OPERATION_ID 'op-3714-2'"
        ),
        "22P02"
    );
    assert_eq!(auto(&core, "alice", &mut s, "DROP TYPE s.mood"), "2BP01");

    let (core, _g) = new_core("sql3714-dep-rb");
    let mut s = session_for("alice");
    setup(&core, "alice", &mut s, &pre);
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE TYPE s.mood AS ENUM ('a')");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "ALTER TABLE s.t ADD COLUMN m s.mood",
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    setup(
        &core,
        "alice",
        &mut s,
        &[
            "CREATE TYPE s.mood AS ENUM ('a')",
            "ALTER TABLE s.t ADD COLUMN m s.mood",
        ],
    );
}

/// 依存列を持つ型の DROP は 2BP01。ENUM への変更が 42804 で失敗しても依存列は残る。
#[test]
fn drop_type_with_a_dependent_column_is_rejected_after_alter_attempt() {
    let (core, _g) = new_core("sql3714-2bp01");
    let mut s = session_for("alice");
    setup(&core, "alice", &mut s, &[PT]);
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE TYPE mood AS ENUM ('a')");
    tx_ok(&core, &mut s, &mut txn, "ALTER TABLE pt ADD COLUMN m mood");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT x");
    tx_is(&core, &mut s, &mut txn, ALTER_MOOD, "42804");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO x");
    tx_is(&core, &mut s, &mut txn, "DROP TYPE mood", "2BP01");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
}

const DML_PRE: [&str; 2] = [
    "CREATE TYPE mood AS ENUM ('a')",
    "CREATE TABLE ta (id BIGINT PRIMARY KEY)",
];
const DML_DDL: [&str; 4] = [
    "DROP TYPE mood",
    "CREATE TYPE mood AS ENUM ('b', 'c')",
    "ALTER TABLE ta ADD COLUMN m mood",
    "ALTER TABLE ta ADD COLUMN ms mood[]",
];

/// DML の値解決（簡易クエリ）。確定済みの `mood ('a')` を同じ Tx で作り直した `mood ('b', 'c')` が、列の値の検査に使われる。
#[test]
fn dml_value_resolution_reads_the_type_created_in_the_same_txn() {
    let (core, _g) = new_core("sql3714-dml");
    let mut s = session_for("alice");
    setup(&core, "alice", &mut s, &DML_PRE);
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    for d in DML_DDL {
        tx_ok(&core, &mut s, &mut txn, d);
    }
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO ta (id, m) VALUES (1, 'b')",
    );
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT x");
    tx_is(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO ta (id, m) VALUES (2, 'a')",
        "22P02",
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO x");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "UPDATE ta SET m = 'c' WHERE id = 1",
    );
    tx_is(
        &core,
        &mut s,
        &mut txn,
        "UPDATE ta SET m = 'a' WHERE id = 1",
        "22P02",
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO x");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "SELECT id FROM ta WHERE m = 'c' ORDER BY m",
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
}

/// 配列列・`ON CONFLICT` の UPDATE 側の代入も同じ型定義で検査する。
#[test]
fn dml_array_and_upsert_assignments_use_the_same_definition() {
    let (core, _g) = new_core("sql3714-dml-arr");
    let mut s = session_for("alice");
    setup(&core, "alice", &mut s, &DML_PRE);
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    for d in DML_DDL {
        tx_ok(&core, &mut s, &mut txn, d);
    }
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO ta (id, m) VALUES (1, 'b')",
    );
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT x");
    tx_is(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO ta (id, ms) VALUES (3, ARRAY['a'])",
        "22P02",
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO x");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO ta (id, ms) VALUES (3, ARRAY['b', 'c'])",
    );
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO ta (id, m) VALUES (1, 'b') ON CONFLICT (id) DO UPDATE SET m = 'c'",
    );
    tx_is(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO ta (id, m) VALUES (1, 'b') ON CONFLICT (id) DO UPDATE SET m = 'a'",
        "22P02",
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO x");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
}

/// search_path = s,public の変種: 同じ Tx で作った `s.mood` の列は `s.mood` のラベルだけを受理する。
#[test]
fn dml_value_resolution_follows_the_schema_type_of_the_column() {
    let (core, _g) = new_core("sql3714-dml-s");
    let mut s = session_for("alice");
    setup(
        &core,
        "alice",
        &mut s,
        &[
            "CREATE SCHEMA s",
            "CREATE TYPE public.mood AS ENUM ('pub')",
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY)",
        ],
    );
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE TYPE s.mood AS ENUM ('sch')",
    );
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "ALTER TABLE s.t ADD COLUMN m s.mood",
    );
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO s.t (id, m) VALUES (1, 'sch')",
    );
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT x");
    tx_is(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO s.t (id, m) VALUES (2, 'pub')",
        "22P02",
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO x");
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
}

/// 拡張クエリの 1 文（Parse → Describe → refresh → Bind（`values`）→ Execute）。
fn ext_values<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
    values: &[Option<Vec<u8>>],
) -> &'static str {
    let prepared = match core.parse_sql_prepared_with_declared_in_txn(s, txn, sql, &[]) {
        Ok(p) => Arc::new(p),
        Err(e) => return e.wire_code(),
    };
    ext_run(core, s, txn, &prepared, values)
}

fn ext_run<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    prepared: &Arc<PreparedSql>,
    values: &[Option<Vec<u8>>],
) -> &'static str {
    let r = (|| {
        core.describe_prepared_in_txn(s, txn, prepared)?;
        let refreshed = core.refresh_prepared_in_txn(s, txn, prepared)?;
        let parsed = core.bind_refreshed_in_txn(s, txn, &refreshed, values)?;
        core.execute_prepared_in_txn(&ctx("alice"), s, txn, &refreshed, &parsed)
    })();
    code_of(r)
}

fn text(v: &str) -> Vec<Option<Vec<u8>>> {
    vec![Some(v.as_bytes().to_vec())]
}

/// 拡張クエリでも、`$1` の値の検査は簡易クエリと同じ型定義（Tx で作り直した型）を読む。
#[test]
fn extended_dml_value_resolution_matches_the_simple_query() {
    let (core, _g) = new_core("sql3714-ext-dml");
    let mut s = session_for("alice");
    setup(&core, "alice", &mut s, &DML_PRE);
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    for d in DML_DDL {
        tx_ok(&core, &mut s, &mut txn, d);
    }
    let ins = "INSERT INTO ta (id, m) VALUES (1, $1)";
    let upd = "UPDATE ta SET m = $1 WHERE id = 1";
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT x");
    assert_eq!(
        ext_values(&core, &mut s, &mut txn, ins, &text("a")),
        "22P02"
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO x");
    assert_eq!(ext_values(&core, &mut s, &mut txn, ins, &text("b")), "ok");
    assert_eq!(ext_values(&core, &mut s, &mut txn, upd, &text("c")), "ok");
    assert_eq!(
        ext_values(&core, &mut s, &mut txn, upd, &text("a")),
        "22P02"
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO x");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
}

/// 拡張クエリの `ALTER COLUMN TYPE`: Tx の前に Parse した文も、Tx 内で Parse した文も、同じ Tx の型へ解決する（C）。
#[test]
fn extended_alter_column_type_resolves_the_type_of_the_txn() {
    let (core, _g) = new_core("sql3714-ext-alter");
    let mut s = session_for("alice");
    setup(&core, "alice", &mut s, &PRE_C);
    let early = Arc::new(
        core.parse_sql_prepared_with_declared_in_session(&s, ALTER_MOOD, &[])
            .expect("parse"),
    );
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE TYPE s.mood AS ENUM ('s')");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT x");
    assert_eq!(ext_run(&core, &mut s, &mut txn, &early, &[]), "42501");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO x");
    assert_eq!(
        ext_values(&core, &mut s, &mut txn, ALTER_MOOD, &[]),
        "42501"
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
}

/// 照合の根拠が無い経路（生の `ParsedSql`）は、同じ Tx で SCHEMA 配下の型を作った後の ENUM 型つき `ALTER TABLE` を
/// 固定文言の `0A000` で閉じたまま（確定済みカタログで書き換えた型名を持ちうる）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn raw_parsed_alter_table_with_enum_type_is_closed_after_creating_a_schema_type() {
    let (core, _g) = new_core("sql3714-raw");
    let mut s = session_for("alice");
    setup(&core, "alice", &mut s, &PRE_C);
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(&s, ALTER_MOOD, &[])
        .expect("parse");
    let raw = core.bind_prepared(&prepared, &[]).expect("bind");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE TYPE s.mood AS ENUM ('s')");
    let r = core.execute_parsed_in_txn(&ctx("alice"), &mut s, &mut txn, &raw);
    assert_eq!(code_of(r), "0A000");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
}

/// 3 テナント: SCHEMA 配下の型は自テナントのものだけが解決され、他テナントの同名の型・SCHEMA は見えない。
#[test]
fn three_tenants_never_resolve_each_others_enum_types() {
    let (core, _g) = new_core("sql3714-tenants");
    let tenants = ["alice", "bob", "carol"];
    let mut sessions: Vec<SessionState> = tenants.iter().map(|t| session_for(t)).collect();
    for (t, s) in tenants.iter().zip(sessions.iter_mut()) {
        setup(
            &core,
            t,
            s,
            &[
                "CREATE SCHEMA s",
                "CREATE TABLE s.t (id BIGINT PRIMARY KEY, c INT)",
            ],
        );
    }
    // bob だけが確定済みの同名の型を持つ。
    setup(
        &core,
        "bob",
        &mut sessions[1],
        &["CREATE TYPE s.mood AS ENUM ('bob1')"],
    );
    // alice は Tx で作った型を列に使う。
    let mut txn = core.new_session_transaction();
    let a = &mut sessions[0];
    for (sql, expect) in [
        ("BEGIN", "ok"),
        ("CREATE TYPE s.mood AS ENUM ('al')", "ok"),
        ("ALTER TABLE s.t ADD COLUMN m s.mood", "ok"),
        ("ALTER TABLE s.t ALTER COLUMN c TYPE s.mood", "42804"),
    ] {
        assert_eq!(tx(&core, "alice", a, &mut txn, sql), expect, "{sql}");
    }
    assert_eq!(tx(&core, "alice", a, &mut txn, "ROLLBACK"), "ok");
    let mut txn = core.new_session_transaction();
    for sql in [
        "BEGIN",
        "CREATE TYPE s.mood AS ENUM ('al')",
        "ALTER TABLE s.t ADD COLUMN m s.mood",
        "COMMIT",
    ] {
        assert_eq!(tx(&core, "alice", a, &mut txn, sql), "ok", "{sql}");
    }
    // carol: alice の型・bob の型は見えない。誰も作っていない型名と応答が同じ。
    let c = &mut sessions[2];
    let alter = |ty: &str| format!("ALTER TABLE s.t ALTER COLUMN c TYPE {ty}");
    let seen = auto(&core, "carol", c, &alter("s.mood"));
    let missing = auto(&core, "carol", c, &alter("s.nomood"));
    assert_eq!(seen, "42704");
    assert_eq!(seen, missing);
    let mut txn = core.new_session_transaction();
    assert_eq!(tx(&core, "carol", c, &mut txn, "BEGIN"), "ok");
    assert_eq!(
        tx(
            &core,
            "carol",
            c,
            &mut txn,
            "ALTER TABLE s.t ADD COLUMN m s.mood"
        ),
        "42704"
    );
    assert_eq!(tx(&core, "carol", c, &mut txn, "ROLLBACK"), "ok");
    // bob: 自分の型へ解決される（alice のラベルは通らない）。
    let b = &mut sessions[1];
    let mut txn = core.new_session_transaction();
    for sql in [
        "BEGIN",
        "ALTER TABLE s.t ADD COLUMN m s.mood",
        "INSERT INTO s.t (id, m) VALUES (1, 'bob1')",
        "SAVEPOINT x",
    ] {
        assert_eq!(tx(&core, "bob", b, &mut txn, sql), "ok", "{sql}");
    }
    assert_eq!(
        tx(
            &core,
            "bob",
            b,
            &mut txn,
            "INSERT INTO s.t (id, m) VALUES (2, 'al')"
        ),
        "22P02"
    );
    assert_eq!(tx(&core, "bob", b, &mut txn, "ROLLBACK TO x"), "ok");
    assert_eq!(tx(&core, "bob", b, &mut txn, "ROLLBACK"), "ok");
}

/// 束縛ロール（ID 1・DDL 許可）の主体。SQL 経由で REVOKE を積めるのはこの形だけ（`sql4029_roles` の記録）。
fn bound_owner() -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    s.bind_role_ids(1, 1);
    s.allow_ddl();
    s
}

fn revoke_world(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    let mut op = session_for("alice");
    setup(
        &core,
        "alice",
        &mut op,
        &[
            "CREATE ROLE ra",
            "CREATE ROLE rb",
            "CREATE SCHEMA s",
            "CREATE SCHEMA s2",
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body INT)",
            "CREATE TYPE s2.mood AS ENUM ('a')",
        ],
    );
    (core, g)
}

const REVOKES: [&str; 2] = [
    "REVOKE USAGE ON SCHEMA s2 FROM rb",
    "REVOKE USAGE ON SCHEMA s2 FROM PUBLIC",
];
const ADD_S2: &str = "ALTER TABLE s.t ADD COLUMN m s2.mood";

/// 同じ Tx で `REVOKE USAGE ON SCHEMA s2` の後に、その SCHEMA の ENUM 型を `ADD COLUMN` に使う。
/// 簡易クエリ・拡張クエリとも REVOKE を確定させた autocommit と同じ結果になる。DDL 許可つきの束縛ロールは
/// 所有者相当で SCHEMA の ACL を引かないため `ok`（`42501` は SQL 経由では作れない。`sql4029_roles` の記録）。
#[test]
fn revoke_usage_then_add_column_with_the_schema_type_matches_autocommit() {
    for revoke in REVOKES {
        let (oracle_core, _go) = revoke_world("sql3714-revoke-auto");
        let mut o = bound_owner();
        assert_eq!(
            auto(&oracle_core, "alice", &mut o, revoke),
            "ok",
            "{revoke}"
        );
        let oracle = auto(&oracle_core, "alice", &mut o, ADD_S2);
        assert_eq!(oracle, "ok", "{revoke}: autocommit");

        let (core, _g) = revoke_world("sql3714-revoke-simple");
        let mut s = bound_owner();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        tx_ok(&core, &mut s, &mut txn, revoke);
        let simple = tx(&core, "alice", &mut s, &mut txn, ADD_S2);
        assert_eq!(simple, oracle, "{revoke}: simple vs autocommit");
        if simple == "ok" {
            tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
        }

        let (core, _g) = revoke_world("sql3714-revoke-ext");
        let mut s = bound_owner();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        tx_ok(&core, &mut s, &mut txn, revoke);
        let ext = ext_values(&core, &mut s, &mut txn, ADD_S2, &[]);
        assert_eq!(ext, oracle, "{revoke}: extended vs autocommit");
        if ext != "ok" {
            // 拒否された ALTER は列を残さない（Tx は中止されうるため確定済みの世界で確かめる）。
            let mut chk = session_for("alice");
            assert_eq!(auto(&core, "alice", &mut chk, "SELECT m FROM s.t"), "42703");
        }
    }
}

/// 同じ Tx で SCHEMA を作ってから型・表を作った後の、未修飾の型名の `ALTER TABLE` は固定文言の `0A000` で閉じる
/// （SCHEMA を足した Tx の後続文の範囲。確定済みの `public` の同名の型へは解決されず、列も足されない）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn unqualified_type_name_after_creating_the_schema_in_the_txn_is_closed() {
    let pre = [
        "CREATE TYPE public.mood AS ENUM ('p')",
        "SET search_path TO s, public",
    ];
    let ddls = [
        "CREATE SCHEMA s",
        "CREATE TYPE s.mood AS ENUM ('a')",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body INT)",
    ];
    for stmt in [
        "ALTER TABLE s.t ADD COLUMN m mood",
        "ALTER TABLE s.t ALTER COLUMN body TYPE mood",
    ] {
        let (got, _oracle) = tx_vs_oracle("unq-closed", &pre, &ddls, stmt);
        assert_eq!(got, "0A000", "{stmt}");
    }
}

/// 確定済みの SCHEMA に同じ Tx で型を作った場合、`search_path` で解決する未修飾の型名は同じ Tx の型を引く。
/// 確定済みの `public` の同名の型へ解決されると、SCHEMA 配下の表の依存先にできず `42501` になる。
#[test]
fn unqualified_type_name_resolves_to_the_type_created_in_the_same_txn() {
    let pre = [
        "CREATE SCHEMA s",
        "CREATE TYPE public.mood AS ENUM ('p')",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body INT)",
        "SET search_path TO s, public",
    ];
    let ddls = ["CREATE TYPE s.mood AS ENUM ('a')"];
    check(
        "unq-add",
        &pre,
        &ddls,
        "ALTER TABLE s.t ADD COLUMN m mood",
        "ok",
    );
    check(
        "unq-alter",
        &pre,
        &ddls,
        "ALTER TABLE s.t ALTER COLUMN body TYPE mood",
        "42804",
    );
    // 依存の有無で解決先を判別する: 追加した列は s.mood に依存し、public.mood は消せる。
    let (core, _g) = new_core("sql3714-unq-dep");
    let mut s = session_for("alice");
    setup(&core, "alice", &mut s, &pre);
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    for d in ddls {
        tx_ok(&core, &mut s, &mut txn, d);
    }
    tx_ok(&core, &mut s, &mut txn, "ALTER TABLE s.t ADD COLUMN m mood");
    tx_ok(&core, &mut s, &mut txn, "DROP TYPE public.mood");
    tx_is(&core, &mut s, &mut txn, "DROP TYPE s.mood", "2BP01");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
}
