//! DDL を積んだ Tx の `CREATE OR REPLACE VIEW` の受理（SQL-80・TABLE-41 のポインタ、Issue #3819。設計記録:
//! `docs/design/explicit-transaction.md`「#3819 の実装記録」）の結合テスト。
//!
//! 互換性検査は DDL を積んだ Tx では共有 write txn の上で行い、失敗は DDL の印の前に返る。各ケースを
//! 「同じ DDL を autocommit で確定させた世界の、DDL を積んでいない Tx」（オラクル）と比べ、絶対値（SQLSTATE）も
//! 固定する。残る拒否は固定文言の `0A000` で、対象の名前・他テナントの有無を含まない。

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
const BASE_V: &str = "CREATE VIEW v AS SELECT id, n FROM t";
const BASE_W2: &str = "CREATE VIEW w2 AS SELECT id, n FROM v";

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
    auto_ok_as(&core, "alice", BASE_V);
    auto_ok_as(&core, "alice", BASE_W2);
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
    auto_ok_as(&core, "alice", BASE_V);
    auto_ok_as(&core, "alice", BASE_W2);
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
        "alias count mismatch wins over cycle",
        &["CREATE SEQUENCE zz"],
        "CREATE OR REPLACE VIEW v (a, b, c) AS SELECT id, n FROM v",
        Some("42601"),
    ),
    (
        "same columns after sequence",
        &["CREATE SEQUENCE zz"],
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM t",
        None,
    ),
    (
        "append added column",
        &["ALTER TABLE t ADD COLUMN z BIGINT"],
        "CREATE OR REPLACE VIEW v AS SELECT id, n, z FROM t",
        None,
    ),
    (
        "body over table created in tx",
        &["CREATE TABLE x (id BIGINT PRIMARY KEY, n BIGINT)"],
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM x",
        None,
    ),
    (
        "fresh name after sequence",
        &["CREATE SEQUENCE zz"],
        "CREATE OR REPLACE VIEW fresh AS SELECT id FROM t",
        None,
    ),
    (
        "check option over added column",
        &["ALTER TABLE t ADD COLUMN z BIGINT"],
        "CREATE OR REPLACE VIEW v AS SELECT id, n, z FROM t WHERE z > 0 WITH CHECK OPTION",
        None,
    ),
    (
        "column dropped",
        &["CREATE SEQUENCE zz"],
        "CREATE OR REPLACE VIEW v AS SELECT id FROM t",
        Some("42P16"),
    ),
    (
        "column type changed",
        &["CREATE TABLE x (id BIGINT PRIMARY KEY, n TEXT)"],
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM x",
        Some("42P16"),
    ),
    (
        "columns reordered",
        &["CREATE SEQUENCE zz"],
        "CREATE OR REPLACE VIEW v AS SELECT n, id FROM t",
        Some("42P16"),
    ),
    (
        "self reference",
        &["CREATE SEQUENCE zz"],
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM v",
        Some("42P17"),
    ),
    (
        "cycle through dependent view",
        &["CREATE SEQUENCE zz"],
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM w2",
        Some("42P17"),
    ),
    (
        "self reference with valid aliases",
        &["CREATE SEQUENCE zz"],
        "CREATE OR REPLACE VIEW v (id, n) AS SELECT id, n FROM v",
        Some("42P17"),
    ),
    (
        "body over dropped table",
        &["DROP TABLE u"],
        "CREATE OR REPLACE VIEW v AS SELECT id, m FROM u",
        Some("42P01"),
    ),
    (
        "too many aliases",
        &["CREATE SEQUENCE zz"],
        "CREATE OR REPLACE VIEW v (a, b, c) AS SELECT id, n FROM t",
        Some("42601"),
    ),
    (
        "duplicate aliases",
        &["CREATE SEQUENCE zz"],
        "CREATE OR REPLACE VIEW v (a, a) AS SELECT id, n FROM t",
        Some("42701"),
    ),
];

#[test]
fn matrix_matches_the_oracle_and_pins_absolute_codes() {
    for (i, (name, setups, stmt, expect)) in CASES.iter().enumerate() {
        let (_c1, _g1, t) = target(&format!("sql3819-m-t{i}"), setups, stmt, false);
        let (_c2, _g2, o) = oracle(&format!("sql3819-m-o{i}"), setups, stmt, false);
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
        let (tc, _g1, t) = target(&format!("sql3819-c-t{i}"), setups, stmt, true);
        let (oc, _g2, o) = oracle(&format!("sql3819-c-o{i}"), setups, stmt, true);
        assert_eq!(t, o, "{name}");
        let view = if stmt.contains("fresh") { "fresh" } else { "v" };
        // COMMIT の後に新定義が効く: 識別可能な行を入れ、列情報と行がオラクルと同じになる（成功を要求する）。
        for core in [&tc, &oc] {
            seed_rows(core);
        }
        let a = select_view(&tc, name, view);
        let b = select_view(&oc, name, view);
        assert_eq!(a, b, "{name}: select after commit");
        assert!(!a.rows.is_empty(), "{name}: seeded rows must be visible");
    }
}

/// 基表へ識別可能な行を入れる。ケースごとに存在する列・表が違うため、入らない文は無視する
/// （同じ文を両世界へ流すので、入る・入らないの差はオラクルとの比較で検出される）。
fn seed_rows(core: &EngineCore) {
    for sql in [
        "INSERT INTO t (id, n) VALUES (11, 110), (22, 220)",
        "INSERT INTO x (id, n) VALUES (51, 510)",
        "UPDATE t SET z = 5 WHERE id = 11",
    ] {
        let _ = core.execute_sql_in_session(&ctx("alice"), &mut ddl_session(), sql);
    }
}

fn select_view(core: &EngineCore, name: &str, view: &str) -> engine::sql::exec::QueryResult {
    let sql = format!("SELECT * FROM {view}");
    match core.execute_sql_in_session(&ctx("alice"), &mut ddl_session(), &sql) {
        Ok(SqlOutcome::Query(q)) => q,
        other => panic!("{name}: {sql} must succeed: {other:?}"),
    }
}

#[test]
fn rollback_restores_the_old_definition() {
    let (core, _g) = new_core("sql3819-rollback");
    auto_ok_as(&core, "alice", CREATE_T);
    auto_ok_as(&core, "alice", BASE_V);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_must(&core, &mut s, &mut txn, "BEGIN");
    tx_must(&core, &mut s, &mut txn, "CREATE SEQUENCE zz");
    tx_must(&core, &mut s, &mut txn, "ALTER TABLE t ADD COLUMN z BIGINT");
    tx_must(
        &core,
        &mut s,
        &mut txn,
        "CREATE OR REPLACE VIEW v AS SELECT id, n, z FROM t",
    );
    tx_must(&core, &mut s, &mut txn, "ROLLBACK");
    assert!(matches!(
        auto_obs(&core, "alice", "SELECT n FROM v"),
        Obs::Ok(_)
    ));
    assert!(matches!(
        auto_obs(&core, "alice", "SELECT z FROM v"),
        Obs::Err("42703", _)
    ));
    assert!(matches!(
        auto_obs(&core, "alice", "DROP SEQUENCE zz"),
        Obs::Err("42P01", _)
    ));
    // COMMIT した版では新定義が効く。
    let mut txn = core.new_session_transaction();
    tx_must(&core, &mut s, &mut txn, "BEGIN");
    tx_must(&core, &mut s, &mut txn, "CREATE SEQUENCE zz");
    tx_must(&core, &mut s, &mut txn, "ALTER TABLE t ADD COLUMN z BIGINT");
    tx_must(
        &core,
        &mut s,
        &mut txn,
        "CREATE OR REPLACE VIEW v AS SELECT id, n, z FROM t",
    );
    tx_must(&core, &mut s, &mut txn, "COMMIT");
    assert!(matches!(
        auto_obs(&core, "alice", "SELECT z FROM v"),
        Obs::Ok(_)
    ));
}

#[test]
fn failed_precheck_returns_before_the_ddl_mark_and_rolls_back_to_savepoint() {
    for (bad, code) in [
        ("CREATE OR REPLACE VIEW v AS SELECT id FROM t", "42P16"),
        ("CREATE OR REPLACE VIEW v AS SELECT id, n FROM v", "42P17"),
    ] {
        let (core, _g) = new_core(&format!("sql3819-rewind-{code}"));
        auto_ok_as(&core, "alice", CREATE_T);
        auto_ok_as(&core, "alice", BASE_V);
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_must(&core, &mut s, &mut txn, "BEGIN");
        tx_must(&core, &mut s, &mut txn, "CREATE SEQUENCE zz");
        tx_must(&core, &mut s, &mut txn, "ALTER TABLE t ADD COLUMN z BIGINT");
        tx_must(&core, &mut s, &mut txn, "SAVEPOINT sp");
        match tx_as(&core, "alice", &mut s, &mut txn, bad) {
            Obs::Err(got, _) => assert_eq!(got, code),
            o => panic!("{o:?}"),
        }
        assert_eq!(txn.status(), TransactionStatus::Failed);
        tx_must(&core, &mut s, &mut txn, "ROLLBACK TO sp");
        assert_eq!(txn.status(), TransactionStatus::InTransaction);
        tx_must(
            &core,
            &mut s,
            &mut txn,
            "CREATE OR REPLACE VIEW v AS SELECT id, n, z FROM t",
        );
        tx_must(&core, &mut s, &mut txn, "COMMIT");
        assert!(matches!(
            auto_obs(&core, "alice", "SELECT z FROM v"),
            Obs::Ok(_)
        ));
        assert!(matches!(
            auto_obs(&core, "alice", "DROP SEQUENCE zz"),
            Obs::Ok(_)
        ));
    }
}

#[test]
fn rollback_to_restores_the_old_definition() {
    let (core, _g) = new_core("sql3819-rollback-to");
    auto_ok_as(&core, "alice", CREATE_T);
    auto_ok_as(&core, "alice", BASE_V);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_must(&core, &mut s, &mut txn, "BEGIN");
    tx_must(&core, &mut s, &mut txn, "CREATE SEQUENCE zz");
    tx_must(&core, &mut s, &mut txn, "ALTER TABLE t ADD COLUMN z BIGINT");
    tx_must(&core, &mut s, &mut txn, "SAVEPOINT sp");
    tx_must(
        &core,
        &mut s,
        &mut txn,
        "CREATE OR REPLACE VIEW v AS SELECT id, n, z FROM t",
    );
    tx_must(&core, &mut s, &mut txn, "ROLLBACK TO sp");
    tx_must(&core, &mut s, &mut txn, "COMMIT");
    assert!(matches!(
        auto_obs(&core, "alice", "SELECT z FROM v"),
        Obs::Err("42703", _)
    ));
    assert!(matches!(
        auto_obs(&core, "alice", "DROP SEQUENCE zz"),
        Obs::Ok(_)
    ));
}

/// 同じ Tx で消した名前の OR REPLACE は新規作成になり、後続の読み取りは厳格側（`0A000`）に倒れる。
// tracked: #3693
#[test]
fn drop_then_replace_same_name() {
    let (core, _g) = new_core("sql3819-drop-replace");
    auto_ok_as(&core, "alice", CREATE_T);
    auto_ok_as(&core, "alice", BASE_V);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_must(&core, &mut s, &mut txn, "BEGIN");
    tx_must(&core, &mut s, &mut txn, "DROP VIEW v");
    tx_must(
        &core,
        &mut s,
        &mut txn,
        "CREATE OR REPLACE VIEW v AS SELECT id FROM t",
    );
    match tx_as(&core, "alice", &mut s, &mut txn, "SELECT id FROM v") {
        Obs::Err(code, _) => assert_eq!(code, "0A000"),
        o => panic!("{o:?}"),
    }
    let _ = tx_as(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    let mut txn = core.new_session_transaction();
    tx_must(&core, &mut s, &mut txn, "BEGIN");
    tx_must(&core, &mut s, &mut txn, "DROP VIEW v");
    tx_must(
        &core,
        &mut s,
        &mut txn,
        "CREATE OR REPLACE VIEW v AS SELECT id FROM t",
    );
    tx_must(&core, &mut s, &mut txn, "COMMIT");
    auto_ok_as(&core, "alice", "SELECT id FROM v");
    assert!(matches!(
        auto_obs(&core, "alice", "SELECT n FROM v"),
        Obs::Err("42703", _)
    ));
}

/// 残る拒否は固定文言の `0A000` で、名前を含まない。
// tracked: #3713, #3693, #3826
#[test]
fn remaining_rejections_are_fixed_messages() {
    let forms: [(&[&str], &str); 5] = [
        // 関数の後（#3713）
        (
            &["CREATE FUNCTION f1() RETURNS integer LANGUAGE sql AS $$ SELECT 1 $$"],
            "CREATE OR REPLACE VIEW v AS SELECT id, n FROM t",
        ),
        // 置換済みのビューの 2 回目（#3693）
        (
            &["CREATE OR REPLACE VIEW v AS SELECT id, n FROM t"],
            "CREATE OR REPLACE VIEW v AS SELECT id, n FROM t",
        ),
        // 本文が同じ Tx で作ったビューを指す（#3826）
        (
            &["CREATE VIEW base1 AS SELECT id, n FROM t"],
            "CREATE OR REPLACE VIEW v AS SELECT id, n FROM base1",
        ),
        // 本文が確定済みのビューを指す（#3826）
        (
            &["CREATE SEQUENCE zz"],
            "CREATE OR REPLACE VIEW fresh AS SELECT id, n FROM v",
        ),
        // 旧定義の本文がビューを指す（#3826）
        (
            &["CREATE SEQUENCE zz"],
            "CREATE OR REPLACE VIEW w2 AS SELECT id, n FROM t",
        ),
    ];
    for (i, (setups, form)) in forms.iter().enumerate() {
        let (_c, _g, obs) = target(&format!("sql3819-rej{i}"), setups, form, false);
        let Obs::Err(code, msg) = obs else {
            panic!("{form} must be rejected")
        };
        assert_eq!(code, "0A000", "{form}");
        assert!(msg.contains("not supported"), "{msg}");
        for name in ["base1", "f1", "fresh", "w2"] {
            assert!(!msg.contains(name), "{msg}");
        }
    }
}

/// 3 テナント: 他テナントの行・SCHEMA・同名オブジェクトの有無で alice の置換の成否と文言が変わらない。
/// 未コミットの定義は同じテナントの別セッションと他テナントから見えない。
#[test]
fn other_tenants_do_not_affect_the_replace_and_uncommitted_definition_is_invisible() {
    let run = |with_others: bool, label: &str| {
        let (core, g) = new_core(label);
        auto_ok_as(&core, "alice", CREATE_T);
        auto_ok_as(&core, "alice", BASE_V);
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
        auto_ok_as(&core, "alice", "INSERT INTO t (id, n) VALUES (1, 1)");
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_must(&core, &mut s, &mut txn, "BEGIN");
        tx_must(&core, &mut s, &mut txn, "ALTER TABLE t ADD COLUMN z BIGINT");
        let bad = tx_as(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "CREATE OR REPLACE VIEW v AS SELECT id FROM t",
        );
        tx_must(&core, &mut s, &mut txn, "ROLLBACK");
        let mut txn = core.new_session_transaction();
        tx_must(&core, &mut s, &mut txn, "BEGIN");
        tx_must(&core, &mut s, &mut txn, "ALTER TABLE t ADD COLUMN z BIGINT");
        let a = tx_as(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "CREATE OR REPLACE VIEW v AS SELECT id, n, z FROM t",
        );
        let same_tenant = auto_obs(&core, "alice", "SELECT z FROM v");
        let other = auto_obs(&core, "bob", "SELECT z FROM v");
        tx_must(&core, &mut s, &mut txn, "COMMIT");
        let after = auto_obs(&core, "alice", "SELECT z FROM v");
        let bob_after = auto_obs(&core, "bob", "SELECT z FROM v");
        let rows = match core.execute_sql(&ctx("alice"), "SELECT id FROM v") {
            Ok(r) => r.rows.len(),
            Err(e) => panic!("{e:?}"),
        };
        drop(g);
        (bad, a, same_tenant, other, after, bob_after, rows)
    };
    let with = run(true, "sql3819-ten-a");
    let without = run(false, "sql3819-ten-b");
    assert!(matches!(&with.0, Obs::Err("42P16", _)));
    assert_eq!(with.0, without.0);
    assert_eq!(with.1, Obs::Ok("CREATE VIEW"));
    assert_eq!(with.1, without.1);
    assert!(matches!(&with.2, Obs::Err("42703", _)));
    assert_eq!(with.2, without.2);
    assert!(matches!(&with.3, Obs::Err("42703", _)));
    assert_eq!(with.3, without.3);
    assert_eq!(with.4, without.4);
    assert!(matches!(&with.4, Obs::Ok(_)));
    assert_eq!(with.5, without.5);
    // alice の行だけが見える（他テナントの行を含まない）。
    assert_eq!(with.6, 1);
    assert_eq!(with.6, without.6);
}
