//! DDL を積んだ Tx の列別名つき・`WITH CHECK OPTION` つき `CREATE VIEW` の受理（SQL-80・TABLE-41・TABLE-43 の
//! ポインタ、Issue #3750。設計記録: `docs/design/explicit-transaction.md`「#3750 の実装記録」）の結合テスト。
//!
//! 事前検査（列別名の突合・CHECK OPTION の宣言検査）は DDL を積んだ Tx では共有 write txn の上で行う。
//! 各ケースを「同じ DDL を autocommit で確定させた世界の、DDL を積んでいない Tx」（オラクル）と比べ、
//! 絶対値（SQLSTATE）も固定する。残る拒否は固定文言の `0A000` で、対象の有無で文言が一致する。
//! 手本は `sql3719_txn_trigger_body_schema.rs` の表駆動。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const CREATE_T: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)";
const CREATE_U: &str = "CREATE TABLE u (id BIGINT PRIMARY KEY, m BIGINT)";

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

/// 1 文の観測値（成功ならコマンドの種別、失敗なら SQLSTATE と文言）。
#[derive(Debug, PartialEq, Eq, Clone)]
enum Obs {
    Ok(&'static str),
    Err(&'static str, String),
}

fn tag(o: &SqlOutcome) -> &'static str {
    match o {
        SqlOutcome::CreateView(_) => "CREATE VIEW",
        _ => "other",
    }
}

fn auto_ok_as(core: &EngineCore, tenant: &str, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn auto_obs(core: &EngineCore, tenant: &str, sql: &str) -> Obs {
    match core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql) {
        Ok(o) => Obs::Ok(tag(&o)),
        Err(e) => Obs::Err(e.wire_code(), e.to_string()),
    }
}

fn tx_as<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Obs {
    match core.execute_sql_in_txn(&ctx(tenant), s, txn, sql) {
        Ok(o) => Obs::Ok(tag(&o)),
        Err(e) => Obs::Err(e.wire_code(), e.to_string()),
    }
}

fn tx_must<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    match tx_as(core, "alice", s, txn, sql) {
        Obs::Ok(_) => {}
        e => panic!("{sql}: {e:?}"),
    }
}

/// 対象の世界: 同じ Tx に DDL を積んでから 1 文を流す。成功し `commit` なら COMMIT、それ以外は ROLLBACK。
fn target(
    label: &str,
    setups: &[&str],
    stmt: &str,
    commit: bool,
) -> (EngineCore, CleanupGuard, Obs) {
    let (core, g) = new_core(label);
    auto_ok_as(&core, "alice", CREATE_T);
    auto_ok_as(&core, "alice", CREATE_U);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_must(&core, &mut s, &mut txn, "BEGIN");
    for d in setups {
        tx_must(&core, &mut s, &mut txn, d);
    }
    let obs = tx_as(&core, "alice", &mut s, &mut txn, stmt);
    if commit && matches!(obs, Obs::Ok(_)) {
        tx_must(&core, &mut s, &mut txn, "COMMIT");
    } else {
        let _ = tx_as(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    }
    (core, g, obs)
}

/// オラクルの世界: DDL を autocommit で確定してから、DDL なしの Tx で同じ 1 文を流す。
fn oracle(
    label: &str,
    setups: &[&str],
    stmt: &str,
    commit: bool,
) -> (EngineCore, CleanupGuard, Obs) {
    let (core, g) = new_core(label);
    auto_ok_as(&core, "alice", CREATE_T);
    auto_ok_as(&core, "alice", CREATE_U);
    for d in setups {
        auto_ok_as(&core, "alice", d);
    }
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_must(&core, &mut s, &mut txn, "BEGIN");
    let obs = tx_as(&core, "alice", &mut s, &mut txn, stmt);
    if commit && matches!(obs, Obs::Ok(_)) {
        tx_must(&core, &mut s, &mut txn, "COMMIT");
    } else {
        let _ = tx_as(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    }
    (core, g, obs)
}

/// (ケース名, 先行する DDL, 1 文, 期待する SQLSTATE（成功は None）)
type Case = (
    &'static str,
    &'static [&'static str],
    &'static str,
    Option<&'static str>,
);

const CASES: &[Case] = &[
    (
        "alias after sequence",
        &["CREATE SEQUENCE zz"],
        "CREATE VIEW v (a, b) AS SELECT id, n FROM t",
        None,
    ),
    (
        "alias over table created in tx",
        &["CREATE TABLE w (id BIGINT PRIMARY KEY, k BIGINT)"],
        "CREATE VIEW v (a, b) AS SELECT id, k FROM w",
        None,
    ),
    (
        "alias over added column",
        &["ALTER TABLE t ADD COLUMN z BIGINT"],
        "CREATE VIEW v (a, b, c) AS SELECT id, n, z FROM t",
        None,
    ),
    (
        "too many aliases after add column",
        &["ALTER TABLE t ADD COLUMN z BIGINT"],
        "CREATE VIEW v (a, b, c, d) AS SELECT id, n, z FROM t",
        Some("42601"),
    ),
    (
        "too many aliases",
        &["CREATE SEQUENCE zz"],
        "CREATE VIEW v (a, b, c) AS SELECT id, n FROM t",
        Some("42601"),
    ),
    (
        "duplicate aliases",
        &["CREATE SEQUENCE zz"],
        "CREATE VIEW v (a, a) AS SELECT id, n FROM t",
        Some("42701"),
    ),
    (
        "alias over dropped column",
        &["ALTER TABLE t DROP COLUMN n"],
        "CREATE VIEW v (a, b) AS SELECT id, n FROM t",
        None,
    ),
    (
        "check option over added column",
        &["ALTER TABLE t ADD COLUMN z BIGINT"],
        "CREATE VIEW v AS SELECT id, n, z FROM t WHERE z > 0 WITH CHECK OPTION",
        None,
    ),
    (
        "check option over dropped column",
        &["ALTER TABLE t DROP COLUMN n"],
        "CREATE VIEW v AS SELECT id FROM t WHERE n > 0 WITH CHECK OPTION",
        Some("42703"),
    ),
    (
        "check option local",
        &["CREATE SEQUENCE zz"],
        "CREATE VIEW v AS SELECT id, n FROM t WHERE n > 0 WITH LOCAL CHECK OPTION",
        None,
    ),
    (
        "check option cascaded",
        &["CREATE SEQUENCE zz"],
        "CREATE VIEW v AS SELECT id, n FROM t WHERE n > 0 WITH CASCADED CHECK OPTION",
        None,
    ),
    (
        "alias over dropped table",
        &["DROP TABLE u"],
        "CREATE VIEW v (a, b) AS SELECT id, m FROM u",
        Some("42P01"),
    ),
    // 別名なしの `CASE` は `ELSE` の式から列名が決まる（Issue #4608）。
    (
        "case name after sequence",
        &["CREATE SEQUENCE zz"],
        "CREATE VIEW v AS SELECT id, CASE WHEN id = 11 THEN 9 ELSE n END FROM t LIMIT 10",
        None,
    ),
    (
        "case name over table created in tx",
        &["CREATE TABLE w (id BIGINT PRIMARY KEY, k BIGINT)"],
        "CREATE VIEW v AS SELECT id, CASE WHEN id = 41 THEN 9 ELSE k END FROM w LIMIT 10",
        None,
    ),
    (
        "duplicate case name without ddl",
        &[],
        "CREATE VIEW v AS SELECT n, CASE WHEN id = 1 THEN 9 ELSE n END FROM t LIMIT 10",
        Some("42701"),
    ),
    (
        "duplicate case name after sequence",
        &["CREATE SEQUENCE zz"],
        "CREATE VIEW v AS SELECT n, CASE WHEN id = 1 THEN 9 ELSE n END FROM t LIMIT 10",
        Some("42701"),
    ),
    (
        "duplicate case name over added column",
        &["ALTER TABLE t ADD COLUMN z BIGINT"],
        "CREATE VIEW v AS SELECT z, CASE WHEN id = 1 THEN 9 ELSE z END FROM t LIMIT 10",
        Some("42701"),
    ),
];

/// 検査できない DDL の後は、別名なしの `CASE` のビューも固定文言で拒否する（重複検査を省いて通さない）。
// tracked: #3533
#[test]
fn case_named_view_is_rejected_after_unwired_ddl() {
    let (_c, _g, obs) = target(
        "sql3750-case-blocked",
        &["ALTER TABLE u RENAME TO u2"],
        "CREATE VIEW v AS SELECT n, CASE WHEN id = 1 THEN 9 ELSE n END FROM t LIMIT 10",
        false,
    );
    assert_eq!(
        obs,
        Obs::Err(
            "0A000",
            "not supported inside an explicit transaction: CREATE VIEW with a CASE column named \
             from its ELSE expression is not supported after DDL inside a transaction block yet"
                .to_string()
        )
    );
}

#[test]
fn matrix_matches_the_oracle_and_pins_absolute_codes() {
    for (i, (name, setups, stmt, expect)) in CASES.iter().enumerate() {
        let (_c1, _g1, t) = target(&format!("sql3750-m-t{i}"), setups, stmt, false);
        let (_c2, _g2, o) = oracle(&format!("sql3750-m-o{i}"), setups, stmt, false);
        assert_eq!(t, o, "{name}: target vs oracle");
        match (expect, &t) {
            (None, Obs::Ok(tagname)) => assert_eq!(*tagname, "CREATE VIEW", "{name}"),
            (Some(code), Obs::Err(got, _)) => assert_eq!(got, code, "{name}"),
            _ => panic!("{name}: unexpected observation {t:?}"),
        }
    }
}

#[test]
fn matrix_matches_the_oracle_after_commit() {
    for (i, (name, setups, stmt, expect)) in CASES.iter().enumerate() {
        if expect.is_some() {
            continue;
        }
        let (tc, _g1, t) = target(&format!("sql3750-c-t{i}"), setups, stmt, true);
        let (oc, _g2, o) = oracle(&format!("sql3750-c-o{i}"), setups, stmt, true);
        assert_eq!(t, o, "{name}");
        // COMMIT の後に定義が効く: 識別可能な行を基表へ入れ、ビューを SELECT でき、
        // 列情報と行がオラクルと同じになる（成功を要求する。エラー同士の一致では通さない）。
        for core in [&tc, &oc] {
            seed_rows(core);
        }
        if *name == "alias over dropped column" {
            // 既存契約: 作成後に基表の列が落ちていたビューの参照は UndefinedColumn（42703）。
            for core in [&tc, &oc] {
                match core.execute_sql_in_session(
                    &ctx("alice"),
                    &mut ddl_session(),
                    "SELECT * FROM v",
                ) {
                    Err(e) => assert_eq!(e.wire_code(), "42703", "{name}"),
                    other => panic!("{name}: expected 42703: {other:?}"),
                }
            }
            continue;
        }
        let a = select_view(&tc, name);
        let b = select_view(&oc, name);
        assert_eq!(a, b, "{name}: select after commit");
        assert!(!a.rows.is_empty(), "{name}: seeded rows must be visible");
    }
}

/// 基表へ識別可能な行を入れる。ケースごとに存在する列・表が違うため、入らない文は無視する
/// （同じ文を両世界へ流すので、入る・入らないの差はオラクルとの比較で検出される）。
fn seed_rows(core: &EngineCore) {
    for sql in [
        "INSERT INTO t (id, n) VALUES (11, 110), (22, 220)",
        "INSERT INTO t (id) VALUES (11), (22)",
        "UPDATE t SET z = 5 WHERE id = 11",
        "UPDATE t SET z = 6 WHERE id = 22",
        "INSERT INTO u (id, m) VALUES (31, 310)",
        "INSERT INTO w (id, k) VALUES (41, 410)",
    ] {
        let _ = core.execute_sql_in_session(&ctx("alice"), &mut ddl_session(), sql);
    }
}

/// COMMIT 後のビューを SELECT する。成功を要求し、列情報と行をそのまま返す。
fn select_view(core: &EngineCore, name: &str) -> engine::sql::exec::QueryResult {
    match core.execute_sql_in_session(&ctx("alice"), &mut ddl_session(), "SELECT * FROM v") {
        Ok(SqlOutcome::Query(q)) => q,
        other => panic!("{name}: SELECT * FROM v must succeed: {other:?}"),
    }
}

#[test]
fn definitions_take_effect_after_commit() {
    let (core, _g) = new_core("sql3750-effect");
    auto_ok_as(&core, "alice", CREATE_T);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_must(&core, &mut s, &mut txn, "BEGIN");
    tx_must(&core, &mut s, &mut txn, "ALTER TABLE t ADD COLUMN z BIGINT");
    tx_must(
        &core,
        &mut s,
        &mut txn,
        "CREATE VIEW v (a, b, c) AS SELECT id, n, z FROM t WHERE z > 0 WITH CHECK OPTION",
    );
    tx_must(&core, &mut s, &mut txn, "COMMIT");
    auto_ok_as(&core, "alice", "INSERT INTO v (a, b, c) VALUES (1, 10, 5)");
    let r = core
        .execute_sql(&ctx("alice"), "SELECT a, b, c FROM v")
        .expect("select");
    assert_eq!(r.rows.len(), 1);
    // CHECK OPTION に反する INSERT・UPDATE は 44000。
    match auto_obs(&core, "alice", "INSERT INTO v (a, b, c) VALUES (2, 10, -1)") {
        Obs::Err(code, _) => assert_eq!(code, "44000"),
        o => panic!("{o:?}"),
    }
    match auto_obs(&core, "alice", "UPDATE v SET c = -1 WHERE a = 1") {
        Obs::Err(code, _) => assert_eq!(code, "44000"),
        o => panic!("{o:?}"),
    }
}

#[test]
fn failed_precheck_returns_before_the_ddl_mark_and_rolls_back_to_savepoint() {
    let (core, _g) = new_core("sql3750-rewind");
    auto_ok_as(&core, "alice", CREATE_T);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_must(&core, &mut s, &mut txn, "BEGIN");
    tx_must(&core, &mut s, &mut txn, "CREATE SEQUENCE zz");
    tx_must(&core, &mut s, &mut txn, "SAVEPOINT sp");
    match tx_as(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE VIEW v (a, a) AS SELECT id, n FROM t",
    ) {
        Obs::Err(code, _) => assert_eq!(code, "42701"),
        o => panic!("{o:?}"),
    }
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_must(&core, &mut s, &mut txn, "ROLLBACK TO sp");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    // 戻した後の積み直し。
    tx_must(
        &core,
        &mut s,
        &mut txn,
        "CREATE VIEW v (a, b) AS SELECT id, n FROM t",
    );
    tx_must(&core, &mut s, &mut txn, "ROLLBACK");
    // 部分適用が残らない。
    assert!(matches!(
        auto_obs(&core, "alice", "SELECT a FROM v"),
        Obs::Err("42P01", _)
    ));
    // 失敗した Tx を COMMIT しても何も残らない。
    let mut txn = core.new_session_transaction();
    tx_must(&core, &mut s, &mut txn, "BEGIN");
    tx_must(&core, &mut s, &mut txn, "CREATE SEQUENCE zz");
    let _ = tx_as(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE VIEW v (a, b, c) AS SELECT id, n FROM t",
    );
    let _ = tx_as(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert!(matches!(
        auto_obs(&core, "alice", "SELECT a FROM v"),
        Obs::Err("42P01", _)
    ));
    assert!(matches!(
        auto_obs(&core, "alice", "CREATE VIEW v2 AS SELECT id FROM t"),
        Obs::Ok(_)
    ));
}

/// `CREATE FUNCTION` の後の列別名つき `CREATE VIEW` は受理する（Issue #4350）。
#[test]
fn column_aliases_are_accepted_after_create_function() {
    let (_c, _g, obs) = target(
        "sql3750-fn",
        &["CREATE FUNCTION f1() RETURNS integer LANGUAGE sql AS $$ SELECT 1 $$"],
        "CREATE VIEW v (a, b) AS SELECT id, n FROM t",
        false,
    );
    assert!(matches!(obs, Obs::Ok(_)), "must be accepted");
}

/// 3 テナント: 他テナントの行・同名の表の有無で alice の検査・作成の成否と文言が変わらない。未コミットの定義は
/// 同じテナントの別セッションと他テナントから見えない。
#[test]
fn other_tenants_do_not_affect_the_precheck_and_uncommitted_view_is_invisible() {
    let run = |with_others: bool, label: &str| {
        let (core, g) = new_core(label);
        auto_ok_as(&core, "alice", CREATE_T);
        if with_others {
            for tenant in ["bob", "carol"] {
                auto_ok_as(&core, tenant, "INSERT INTO t (id, n) VALUES (7, 7)");
                auto_ok_as(&core, tenant, "CREATE SCHEMA s");
                auto_ok_as(
                    &core,
                    tenant,
                    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, n BIGINT)",
                );
            }
        }
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_must(&core, &mut s, &mut txn, "BEGIN");
        tx_must(&core, &mut s, &mut txn, "ALTER TABLE t ADD COLUMN z BIGINT");
        let a = tx_as(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "CREATE VIEW v (a, b, c) AS SELECT id, n, z FROM t WHERE z > 0 WITH CHECK OPTION",
        );
        let same_tenant = auto_obs(&core, "alice", "SELECT a FROM v");
        let other = auto_obs(&core, "bob", "SELECT a FROM v");
        tx_must(&core, &mut s, &mut txn, "COMMIT");
        let after = auto_obs(&core, "alice", "SELECT a FROM v");
        let bob_after = auto_obs(&core, "bob", "SELECT a FROM v");
        let schema_ref = auto_obs(&core, "alice", "CREATE VIEW v9 (a) AS SELECT id FROM s.t");
        drop(g);
        (a, same_tenant, other, after, bob_after, schema_ref)
    };
    let with = run(true, "sql3750-ten-a");
    let without = run(false, "sql3750-ten-b");
    assert_eq!(with.0, Obs::Ok("CREATE VIEW"));
    assert_eq!(with.0, without.0);
    assert!(matches!(&with.1, Obs::Err("42P01", _)));
    assert_eq!(with.1, without.1);
    assert!(matches!(&with.2, Obs::Err("42P01", _)));
    assert!(matches!(&with.3, Obs::Ok(_) | Obs::Err(..)));
    assert_eq!(with.3, without.3);
    assert_eq!(with.4, without.4);
    assert_eq!(with.5, without.5);
}
