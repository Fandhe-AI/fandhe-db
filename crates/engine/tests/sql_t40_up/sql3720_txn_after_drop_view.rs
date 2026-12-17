//! 明示トランザクションで `DROP VIEW` した後の参照の受理（SQL-80、Issue #3720。設計記録:
//! `docs/design/explicit-transaction.md` の「#3720 の実装記録」）の結合テスト。
//!
//! `EngineCore::execute_sql_in_txn` で、`DROP VIEW` の後の SELECT・DML・TRUNCATE が、DDL を積まない Tx
//! （自動コミットで `DROP VIEW` 済み）と同じ結果・SQLSTATE になること、`IF EXISTS` の no-op が印を立てないこと、
//! `RESTRICT`・`CASCADE`、COMMIT・ROLLBACK、3 テナントで越境しないことを固定する。matview を道連れにした
//! CASCADE は固定文言の `0A000` のまま。

use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use engine::catalog::ddl_export::SchemaDdlScope;
use engine::core::{EngineCore, ParsedSql};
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

/// 自動コミットで 1 文実行する（準備用）。
fn setup(core: &EngineCore, tenant: &str, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn tx<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), session, txn, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx(core, tenant, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn tx_code<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> &'static str {
    tx(core, tenant, session, txn, sql)
        .expect_err(sql)
        .wire_code()
}

fn tx_rows<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> usize {
    match tx_ok(core, tenant, session, txn, sql) {
        SqlOutcome::Query(result) => result.rows.len(),
        other => panic!("expected Query, got {other:?}"),
    }
}

/// 別セッション（自動コミット）からの SELECT。`Ok(行数)`／`Err(wire_code)`。
fn read_rows(core: &EngineCore, tenant: &str, sql: &str) -> Result<usize, &'static str> {
    match core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql) {
        Ok(SqlOutcome::Query(result)) => Ok(result.rows.len()),
        Ok(other) => panic!("expected Query, got {other:?}"),
        Err(e) => Err(e.wire_code()),
    }
}

fn ins(table: &str, tenant: &str, id: u64) -> String {
    format!(
        "INSERT INTO {table} (id, body) VALUES ({id}, 'x') USING OPERATION_ID 'op-{table}-{tenant}-{id}'"
    )
}

/// t・u を作り、alice・bob・carol がそれぞれ 2 行ずつ（id = 10,11 / 20,21 / 30,31）を持つ状態にする。
fn seed(core: &EngineCore) {
    for table in ["t", "u"] {
        setup(
            core,
            "alice",
            &format!("CREATE TABLE {table} (id BIGINT PRIMARY KEY, body TEXT)"),
        );
        for (tenant, base) in [("alice", 10u64), ("bob", 20), ("carol", 30)] {
            for i in 0..2 {
                setup(core, tenant, &ins(table, tenant, base + i));
            }
        }
    }
}

fn begin<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) {
    assert_eq!(
        tx_ok(core, tenant, session, txn, "BEGIN"),
        SqlOutcome::Begin
    );
}

/// 1 文を新しい Tx で実行した結果を `Ok(行数または影響行数)`／`Err(wire_code)` に要約し、Tx は ROLLBACK で閉じる。
fn probe(core: &EngineCore, tenant: &str, pre: &[&str], sql: &str) -> Result<u64, &'static str> {
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(core, tenant, &mut session, &mut txn);
    for p in pre {
        tx_ok(core, tenant, &mut session, &mut txn, p);
    }
    let r = match tx(core, tenant, &mut session, &mut txn, sql) {
        Ok(SqlOutcome::Query(q)) => Ok(q.rows.len() as u64),
        Ok(SqlOutcome::Update(u)) => Ok(u.rows_affected),
        Ok(SqlOutcome::Delete(d)) => Ok(d.rows_affected),
        Ok(SqlOutcome::Returning(r)) => Ok(r.rows_affected),
        Ok(_) => Ok(0),
        Err(e) => Err(e.wire_code()),
    };
    let _ = tx(core, tenant, &mut session, &mut txn, "ROLLBACK");
    r
}

const STMTS: &[&str] = &[
    "SELECT id FROM v",
    "SELECT id FROM public.v",
    "SELECT COUNT(*) FROM v",
    "SELECT a.id FROM v a JOIN u b ON a.id = b.id",
    "SELECT id FROM u UNION SELECT id FROM v",
    "SELECT id FROM (SELECT id FROM v) s",
    "WITH c AS (SELECT id FROM v) SELECT id FROM c",
    "INSERT INTO v (id, body) VALUES (99, 'x')",
    "INSERT INTO v (id, body) SELECT id, body FROM u",
    "INSERT INTO u (id, body) SELECT id, body FROM v",
    "UPDATE v SET body = 'y' WHERE id = 10",
    "DELETE FROM v WHERE id = 10",
    "TRUNCATE v",
    "SELECT id FROM u",
    "UPDATE u SET body = 'y' WHERE id = 10",
    "DELETE FROM u WHERE id = 10",
    "TRUNCATE u",
];

fn diff_against_autocommit(view_sql: &str, label: &str) {
    // 基準: 自動コミットで DROP VIEW 済みの DB 上の、DDL なしの Tx。
    let (base, _g1) = new_core(&format!("sql3720-base-{label}"));
    seed(&base);
    setup(&base, "alice", view_sql);
    setup(&base, "alice", "DROP VIEW v");
    // 検証: 同じ fixture で、Tx 内の DROP VIEW の後。
    let (core, _g2) = new_core(&format!("sql3720-txn-{label}"));
    seed(&core);
    setup(&core, "alice", view_sql);
    for sql in STMTS {
        let expect = probe(&base, "alice", &[], sql);
        let got = probe(&core, "alice", &["DROP VIEW v"], sql);
        assert_eq!(got, expect, "{label}: {sql}");
    }
}

#[test]
fn after_drop_view_matches_autocommit_for_auto_updatable_view() {
    diff_against_autocommit("CREATE VIEW v AS SELECT id, body FROM t", "upd");
}

#[test]
fn after_drop_view_matches_autocommit_for_non_updatable_view() {
    diff_against_autocommit("CREATE VIEW v AS SELECT COUNT(*) AS id FROM t", "agg");
}

#[test]
fn dropped_view_is_undefined_table_qualified_or_not() {
    let (core, _g) = new_core("sql3720-42p01");
    seed(&core);
    setup(&core, "alice", "CREATE VIEW v AS SELECT id, body FROM t");
    for sql in ["SELECT id FROM v", "SELECT id FROM public.v", "TRUNCATE v"] {
        assert_eq!(
            probe(&core, "alice", &["DROP VIEW v"], sql),
            Err("42P01"),
            "{sql}"
        );
    }
}

#[test]
fn if_exists_noop_does_not_close_the_transaction() {
    let (core, _g) = new_core("sql3720-noop");
    seed(&core);
    setup(&core, "alice", "CREATE VIEW w AS SELECT id FROM t");
    for sql in [
        "SELECT id FROM u",
        "SELECT id FROM w",
        "UPDATE u SET body = 'z' WHERE id = 10",
    ] {
        let expect = probe(&core, "alice", &[], sql);
        let got = probe(&core, "alice", &["DROP VIEW IF EXISTS nothere"], sql);
        assert_eq!(got, expect, "{sql}");
    }
}

#[test]
fn restrict_fails_and_cascade_removes_dependents() {
    let (core, _g) = new_core("sql3720-cascade");
    seed(&core);
    setup(&core, "alice", "CREATE VIEW v AS SELECT id, body FROM t");
    setup(&core, "alice", "CREATE VIEW dep AS SELECT id FROM v");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, "alice", &mut session, &mut txn);
    assert_eq!(
        tx_code(&core, "alice", &mut session, &mut txn, "DROP VIEW v"),
        "2BP01"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    for sql in ["SELECT id FROM dep", "SELECT id FROM v"] {
        assert_eq!(
            probe(&core, "alice", &["DROP VIEW v CASCADE"], sql),
            Err("42P01"),
            "{sql}"
        );
    }
    assert_eq!(
        probe(&core, "alice", &["DROP VIEW v CASCADE"], "SELECT id FROM u"),
        Ok(2)
    );
}

#[test]
fn drop_table_cascade_removed_view_dml_is_undefined_table() {
    let (core, _g) = new_core("sql3720-tcascade");
    seed(&core);
    setup(&core, "alice", "CREATE VIEW v AS SELECT id, body FROM t");
    for sql in [
        "INSERT INTO v (id, body) VALUES (99, 'x')",
        "UPDATE v SET body = 'y' WHERE id = 10",
        "DELETE FROM v WHERE id = 10",
        "TRUNCATE v",
    ] {
        assert_eq!(
            probe(&core, "alice", &["DROP TABLE t CASCADE"], sql),
            Err("42P01"),
            "{sql}"
        );
    }
}

#[test]
fn cascade_removing_matview_is_accepted() {
    let (core, _g) = new_core("sql3720-matview");
    seed(&core);
    setup(&core, "alice", "CREATE VIEW v AS SELECT id, body FROM t");
    setup(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM v",
    );
    assert_eq!(
        probe(&core, "alice", &["DROP VIEW v CASCADE"], "SELECT id FROM u"),
        Ok(2)
    );
    assert_eq!(
        probe(
            &core,
            "alice",
            &["DROP VIEW v CASCADE"],
            "SELECT id FROM mv"
        ),
        Err("42P01")
    );
}

#[test]
fn commit_and_rollback_restore_expected_state() {
    let (core, _g) = new_core("sql3720-commit");
    seed(&core);
    setup(&core, "alice", "CREATE VIEW v AS SELECT id, body FROM t");
    // ROLLBACK 後は元のビューが Tx 内外・別セッション・他テナントで見える（キャッシュ汚染なし）。
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP VIEW v");
    assert_eq!(
        tx_code(&core, "alice", &mut session, &mut txn, "SELECT id FROM v"),
        "42P01"
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(
            read_rows(&core, tenant, "SELECT id FROM v"),
            Ok(2),
            "{tenant}"
        );
    }
    assert_eq!(probe(&core, "alice", &[], "SELECT id FROM v"), Ok(2));
    // COMMIT 後は全テナントで 42P01。
    let mut txn = core.new_session_transaction();
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP VIEW v");
    assert_eq!(
        tx_rows(&core, "alice", &mut session, &mut txn, "SELECT id FROM u"),
        2
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "COMMIT");
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(
            read_rows(&core, tenant, "SELECT id FROM v"),
            Err("42P01"),
            "{tenant}"
        );
    }
}

#[test]
fn rollback_to_savepoint_before_and_after_drop_view() {
    let (core, _g) = new_core("sql3720-savepoint");
    seed(&core);
    setup(&core, "alice", "CREATE VIEW v AS SELECT id, body FROM t");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "SAVEPOINT s");
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP VIEW v");
    assert_eq!(
        tx_code(&core, "alice", &mut session, &mut txn, "SELECT id FROM v"),
        "42P01"
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK TO s");
    assert_eq!(
        tx_rows(&core, "alice", &mut session, &mut txn, "SELECT id FROM v"),
        2
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP VIEW v");
    tx_ok(&core, "alice", &mut session, &mut txn, "SAVEPOINT s2");
    assert_eq!(
        tx_rows(&core, "alice", &mut session, &mut txn, "SELECT id FROM u"),
        2
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK TO s2");
    assert_eq!(
        tx_code(&core, "alice", &mut session, &mut txn, "SELECT id FROM v"),
        "42P01"
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
}

#[test]
fn three_tenants_see_identical_responses() {
    let (core, _g) = new_core("sql3720-tenants");
    seed(&core);
    setup(&core, "alice", "CREATE VIEW v AS SELECT id, body FROM t");
    for sql in STMTS {
        let a = probe(&core, "alice", &["DROP VIEW v"], sql);
        for tenant in ["bob", "carol"] {
            // 他テナントも同じ DDL 権限で同じ文を流す。応答の形（成功・SQLSTATE）はテナントで変わらない。
            let r = probe(&core, tenant, &["DROP VIEW IF EXISTS v"], sql);
            assert_eq!(r.is_ok(), a.is_ok(), "{tenant}: {sql}");
            if let (Err(x), Err(y)) = (&a, &r) {
                assert_eq!(x, y, "{tenant}: {sql}");
            }
        }
    }
}

// ---------------------------------------------------------------------
// 応答の要約・セッション・差分の観測（追加分）
// ---------------------------------------------------------------------

/// 1 文の応答の要約。成功は結果・件数、失敗は `wire_code` と `client_message`（文言まで比較する）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Resp {
    Rows(String),
    Affected(u64),
    Done(String),
    Err(&'static str, String),
}

fn summarize(r: Result<SqlOutcome, SqlSurfaceError>) -> Resp {
    match r {
        Ok(SqlOutcome::Query(q)) => Resp::Rows(format!(
            "{:?}",
            q.rows
                .iter()
                .map(|r| format!("{:?}", r.cells))
                .collect::<Vec<_>>()
        )),
        Ok(SqlOutcome::Update(u)) => Resp::Affected(u.rows_affected),
        Ok(SqlOutcome::Delete(d)) => Resp::Affected(d.rows_affected),
        Ok(SqlOutcome::Returning(r)) => Resp::Affected(r.rows_affected),
        Ok(o) => Resp::Done(format!("{o:?}")),
        Err(e) => Resp::Err(e.wire_code(), e.client_message()),
    }
}

/// Tx を張るセッションの主体。`role` が `Some` なら現在ロールを束縛する（ACL の検査が有効になる）。
#[derive(Clone, Copy)]
struct Who {
    tenant: &'static str,
    role: Option<u64>,
    /// 真なら `allow_ddl` を付けず、ACL の検査が有効な主体にする。
    acl_only: bool,
}

const OPERATOR: Who = Who {
    tenant: "alice",
    role: None,
    acl_only: false,
};

fn session_of(who: Who) -> SessionState {
    let mut s = SessionState::default();
    if !who.acl_only {
        s.allow_ddl();
    }
    if let Some(r) = who.role {
        s.bind_role_ids(r, r);
    }
    assert!(s.bind_resolution_tenant(who.tenant));
    s
}

/// 自動コミットで 1 文（準備用。失敗は panic）。
fn auto_as(core: &EngineCore, who: Who, sql: &str) {
    core.execute_sql_in_session(&ctx(who.tenant), &mut session_of(who), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// 自動コミットで 1 文（応答を要約して返す）。
fn auto_resp(core: &EngineCore, who: Who, sql: &str) -> Resp {
    summarize(core.execute_sql_in_session(&ctx(who.tenant), &mut session_of(who), sql))
}

/// 1 つの観測。新しい Tx（BEGIN → `pre` → `sql` →（成功時だけ）`follow` → ROLLBACK）の応答。
/// `sess_pre` は BEGIN の前に同じセッションで自動コミット実行する（セッション内の関数の定義用）。
/// `ext` が `Some(parse_before)` なら `sql` を拡張クエリの経路（Parse → Bind → Describe → Execute）で流す。
/// `parse_before` が真なら `pre` の前に Parse する（DDL 前に Parse した文）。
struct Obs<'a> {
    who: Who,
    sess_pre: &'a [&'a str],
    pre: &'a [&'a str],
    sql: &'a str,
    follow: Option<&'a str>,
    ext: Option<bool>,
}

fn obs<'a>(who: Who, pre: &'a [&'a str], sql: &'a str) -> Obs<'a> {
    Obs {
        who,
        sess_pre: &[],
        pre,
        sql,
        follow: None,
        ext: None,
    }
}

fn run_obs(core: &EngineCore, o: &Obs<'_>) -> (Resp, Option<Resp>) {
    let mut session = session_of(o.who);
    for p in o.sess_pre {
        core.execute_sql_in_session(&ctx(o.who.tenant), &mut session, p)
            .unwrap_or_else(|e| panic!("{p}: {e:?}"));
    }
    let mut txn = core.new_session_transaction();
    let c = ctx(o.who.tenant);
    assert_eq!(
        summarize(core.execute_sql_in_txn(&c, &mut session, &mut txn, "BEGIN")),
        Resp::Done("Begin".to_string())
    );
    let parse = |session: &SessionState, txn: &SessionTransaction<'_>| {
        core.parse_sql_prepared_with_declared_in_txn(session, txn, o.sql, &[])
            .map(Arc::new)
    };
    let mut prepared = match o.ext {
        Some(true) => Some(parse(&session, &txn)),
        _ => None,
    };
    for p in o.pre {
        let r = summarize(core.execute_sql_in_txn(&c, &mut session, &mut txn, p));
        if let Resp::Err(..) = r {
            let _ = core.execute_sql_in_txn(&c, &mut session, &mut txn, "ROLLBACK");
            return (r, None);
        }
    }
    if o.ext == Some(false) {
        prepared = Some(parse(&session, &txn));
    }
    let first = match &prepared {
        None => summarize(core.execute_sql_in_txn(&c, &mut session, &mut txn, o.sql)),
        Some(Err(e)) => Resp::Err(e.wire_code(), e.client_message()),
        Some(Ok(p)) => summarize((|| {
            let refreshed = core.refresh_prepared_in_txn(&session, &txn, p)?;
            let parsed: ParsedSql = core.bind_refreshed_in_txn(&session, &txn, &refreshed, &[])?;
            core.describe_parsed_in_txn(&session, &txn, &parsed)?;
            core.execute_prepared_in_txn(&c, &mut session, &mut txn, &refreshed, &parsed)
        })()),
    };
    let second =
        match (o.follow, &first) {
            (Some(f), r) if !matches!(r, Resp::Err(..)) => Some(summarize(
                core.execute_sql_in_txn(&c, &mut session, &mut txn, f),
            )),
            _ => None,
        };
    let _ = core.execute_sql_in_txn(&c, &mut session, &mut txn, "ROLLBACK");
    (first, second)
}

const OWN: Who = Who {
    tenant: "alice",
    role: Some(1),
    acl_only: false,
};
const RR: Who = Who {
    tenant: "alice",
    role: Some(2),
    acl_only: false,
};
/// ACL の主体（ID 2。DDL 権限なし）。`session_of` と違い `allow_ddl` を付けず、権限の検査が有効になる。
const ACL: Who = Who {
    tenant: "alice",
    role: Some(2),
    acl_only: true,
};
const BOB: Who = Who {
    tenant: "bob",
    role: None,
    acl_only: false,
};

fn dump_of(core: &EngineCore, tenant: &str) -> Vec<String> {
    let mut out = Vec::new();
    core.export_schema_ddl(&SchemaDdlScope::shared_and_tenant(tenant), |st| {
        out.push(st.sql.to_string());
        Ok::<(), std::convert::Infallible>(())
    })
    .expect("dump");
    out
}

fn acl_world(label: &str, variant: &str, drop_first: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    for sql in ["CREATE ROLE own", "CREATE ROLE r"] {
        auto_as(&core, OPERATOR, sql);
    }
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
        "GRANT SELECT ON u TO r",
        "INSERT INTO t (id, body) VALUES (10, 'x') USING OPERATION_ID 'op-t-10'",
        "INSERT INTO t (id, body) VALUES (11, 'x') USING OPERATION_ID 'op-t-11'",
        "INSERT INTO u (id, body) VALUES (1, 'x') USING OPERATION_ID 'op-u-1'",
    ] {
        auto_as(&core, OWN, sql);
    }
    let setup: Vec<&str> = match variant {
        "granted" => vec![
            "CREATE VIEW v AS SELECT id, body FROM t",
            "GRANT SELECT, INSERT, UPDATE, DELETE ON v TO r",
        ],
        "ungranted" => vec!["CREATE VIEW v AS SELECT id, body FROM t"],
        "rls" => vec![
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY t_sel ON t FOR SELECT USING (id > 10)",
            "CREATE VIEW v AS SELECT id, body FROM t",
            "GRANT SELECT ON v TO r",
        ],
        _ => panic!("variant"),
    };
    for sql in setup {
        auto_as(&core, OWN, sql);
    }
    if drop_first {
        auto_as(&core, OWN, "DROP VIEW v");
    }
    (core, g)
}

fn txn_script(core: &EngineCore, who: Who, qs: &[&str]) -> Vec<Resp> {
    let mut s = session_of(who);
    let mut txn = core.new_session_transaction();
    let c = ctx(who.tenant);
    qs.iter()
        .map(|q| summarize(core.execute_sql_in_txn(&c, &mut s, &mut txn, q)))
        .collect()
}

// ---------------------------------------------------------------------
// 観測の期待値の補助
// ---------------------------------------------------------------------

fn id_rows(ids: &[i64]) -> Resp {
    Resp::Rows(format!(
        "{:?}",
        ids.iter()
            .map(|n| format!("[SignedInteger({n})]"))
            .collect::<Vec<_>>()
    ))
}

fn undefined_v() -> Resp {
    Resp::Err("42P01", "undefined table: v".to_string())
}

const DML: &[&str] = &[
    "SELECT id FROM v",
    "INSERT INTO v (id, body) VALUES (99, 'x')",
    "UPDATE v SET body = 'y' WHERE id = 11",
    "DELETE FROM v WHERE id = 11",
    "TRUNCATE v",
];

// ---------------------------------------------------------------------
// 受入基準 2: search_path の後順位の同名
// ---------------------------------------------------------------------

/// 確定済みの `s.v`（id 7・8・9）と `public.v`（ビュー。基表 `t`）がある DB。
fn path_world(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    seed(&core);
    setup(&core, "alice", "CREATE SCHEMA s");
    setup(
        &core,
        "alice",
        "CREATE TABLE s.v (id BIGINT PRIMARY KEY, body TEXT)",
    );
    for i in [7u64, 8, 9] {
        setup(
            &core,
            "alice",
            &format!("INSERT INTO s.v (id, body) VALUES ({i}, 'x') USING OPERATION_ID 'op-sv-{i}'"),
        );
    }
    setup(
        &core,
        "alice",
        "CREATE VIEW public.v AS SELECT id, body FROM t",
    );
    (core, g)
}

/// `DROP VIEW v` の後、`search_path = public, s` の未修飾 `v` が後順位の `s.v` へ解決される。DDL を積まない
/// （自動コミットで DROP 済みの）世界と応答が一致し、`s.v` への書き込みが `t`（ビューの基表）へ及ばない。
/// 簡易クエリと、DROP の後に Parse した拡張クエリ・DROP の前に Parse した拡張クエリで固定する。
#[test]
fn unqualified_name_resolves_to_a_later_schema_after_drop_view() {
    let (base, _g1) = path_world("sql3720-path-base");
    setup(&base, "alice", "DROP VIEW public.v");
    let (core, _g2) = path_world("sql3720-path-txn");
    let sp = "SET search_path TO public, s";
    let cases: [(&str, Resp, Resp); 5] = [
        ("SELECT id FROM v", id_rows(&[7, 8, 9]), id_rows(&[7, 8, 9])),
        (
            "INSERT INTO v (id, body) VALUES (99, 'x')",
            Resp::Done("Insert(InsertOutcome { rows_affected: 1, incremental: None })".into()),
            id_rows(&[7, 8, 9, 99]),
        ),
        (
            "UPDATE v SET body = 'y' WHERE id = 7",
            Resp::Affected(1),
            id_rows(&[7, 8, 9]),
        ),
        (
            "DELETE FROM v WHERE id = 7",
            Resp::Affected(1),
            id_rows(&[8, 9]),
        ),
        (
            "TRUNCATE v",
            Resp::Done("Truncate(TruncateOutcome { cascaded: [] })".into()),
            id_rows(&[]),
        ),
    ];
    for (sql, first, after) in cases {
        for ext in [None, Some(false)] {
            let pre_b = [sp];
            let pre_t = [sp, "DROP VIEW v"];
            let mut ob = obs(OPERATOR, &pre_b, sql);
            ob.follow = Some("SELECT id FROM s.v");
            ob.ext = ext;
            let mut ot = obs(OPERATOR, &pre_t, sql);
            ot.follow = Some("SELECT id FROM s.v");
            ot.ext = ext;
            let got = run_obs(&core, &ot);
            assert_eq!(got, run_obs(&base, &ob), "{sql} ext={ext:?}");
            assert_eq!(
                got,
                (first.clone(), Some(after.clone())),
                "{sql} ext={ext:?}"
            );
            // 基表 `t` は変わらない（`s.v` だけが対象）。
            ot.follow = Some("SELECT id FROM t");
            assert_eq!(
                run_obs(&core, &ot),
                (first.clone(), Some(id_rows(&[10, 11]))),
                "{sql} ext={ext:?}"
            );
        }
        // DROP の前に Parse した拡張クエリ。
        let pre_t = [sp, "DROP VIEW v"];
        let mut o = obs(OPERATOR, &pre_t, sql);
        o.follow = Some("SELECT id FROM s.v");
        o.ext = Some(true);
        assert_eq!(
            run_obs(&core, &o),
            (first, Some(after)),
            "{sql} parse-before"
        );
    }
}

/// 後順位に同名が無い（`search_path` が既定）ときは、5 種の文とも `42P01`（`s.v` へは解決しない）。
#[test]
fn unqualified_name_is_undefined_when_no_later_schema_has_it() {
    let (core, _g) = path_world("sql3720-path-none");
    for sql in DML {
        for ext in [None, Some(false), Some(true)] {
            let pre = ["DROP VIEW v"];
            let mut o = obs(OPERATOR, &pre, sql);
            o.ext = ext;
            assert_eq!(run_obs(&core, &o), (undefined_v(), None), "{sql} {ext:?}");
        }
    }
    // 修飾した `s.v` は影響を受けない。
    let pre = ["DROP VIEW v"];
    assert_eq!(
        run_obs(&core, &obs(OPERATOR, &pre, "SELECT id FROM s.v")),
        (id_rows(&[7, 8, 9]), None)
    );
}

/// Issue #3754: DROP の前に Parse した `TRUNCATE <ビュー>` は、種別エラーを Parse で確定せず、Bind・Execute の時点の
/// カタログで判定する。DROP の後は `42P01`（DDL なしの世界と一致）、DROP の巻き戻し後・DROP なしは `42809`
/// （簡易クエリと同じ文言）で、どの場合も基表の行は残る。
#[test]
fn truncate_parsed_before_drop_view_is_decided_by_the_catalog_at_execute() {
    let (core, _g) = path_world("sql3754-defer");
    let rows_t = || auto_resp(&core, OPERATOR, "SELECT id FROM t");
    let before = rows_t();
    for sql in [
        "TRUNCATE v",
        "TRUNCATE public.v",
        "TRUNCATE t, v",
        "TRUNCATE v, t",
    ] {
        // DROP を確定させた世界（自動コミットで DROP 済み → DDL なしの Tx）。
        let (base, _gb) = path_world("sql3754-defer-base");
        setup(&base, "alice", "DROP VIEW public.v");
        let dropped = run_obs(&base, &obs(OPERATOR, &[], sql));
        assert_eq!(dropped.0, undefined_v(), "{sql}");
        let pre = ["DROP VIEW v"];
        let mut o = obs(OPERATOR, &pre, sql);
        o.ext = Some(true);
        assert_eq!(run_obs(&core, &o), dropped, "{sql} drop");
        // ビューが残る世界（DROP なし・DROP を巻き戻した後）の拒否は簡易クエリと同じ。
        let live = run_obs(&core, &obs(OPERATOR, &[], sql));
        assert!(
            matches!(&live.0, Resp::Err(c, _) if *c == "42809"),
            "{sql}: {live:?}"
        );
        for pre in [
            &[][..],
            &["SAVEPOINT sp", "DROP VIEW v", "ROLLBACK TO sp"][..],
        ] {
            let mut o = obs(OPERATOR, pre, sql);
            o.ext = Some(true);
            assert_eq!(run_obs(&core, &o), live, "{sql} {pre:?}");
        }
        assert_eq!(rows_t(), before, "{sql}: base table must stay intact");
    }
    // 3 テナント: bob・carol の応答（SQLSTATE・文言）は alice と同じで、他テナントの行・定義の有無で変わらない。
    for tenant in ["bob", "carol"] {
        let who = Who {
            tenant,
            role: None,
            acl_only: false,
        };
        let pre = ["DROP VIEW v"];
        let mut o = obs(who, &pre, "TRUNCATE v");
        o.ext = Some(true);
        let mut a = obs(OPERATOR, &pre, "TRUNCATE v");
        a.ext = Some(true);
        let got = run_obs(&core, &o);
        assert_eq!(got, run_obs(&core, &a), "{tenant}");
        // 値そのもの（SQLSTATE・文言）も固定する。DROP 確定後の世界と同じ `42P01`。
        assert_eq!(got.0, undefined_v(), "{tenant}");
    }
    assert_eq!(
        rows_t(),
        before,
        "other tenants must not change the base table"
    );
}

/// Issue #3754 の追補: 同じ Tx で `DROP VIEW v` → `CREATE TABLE v` した後の `TRUNCATE v` は、名前が消える DDL の後の
/// TRUNCATE として従来どおり固定文言の `0A000` で拒否される。古いビューの定義を見た `42809` には
/// ならない。簡易・拡張（Parse が DROP の前後）のどれでも同じ。
// tracked: #4335
#[test]
fn truncate_after_drop_view_and_create_table_is_rejected_with_0a000_not_42809() {
    let (core, _g) = path_world("sql3754-recreate");
    let pre = [
        "DROP VIEW v",
        "CREATE TABLE v (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO v (id, body) VALUES (1, 'x')",
    ];
    let expect = Resp::Err(
        "0A000",
        "not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet"
            .to_string(),
    );
    for ext in [None, Some(false), Some(true)] {
        let mut o = obs(OPERATOR, &pre, "TRUNCATE v");
        o.ext = ext;
        assert_eq!(run_obs(&core, &o).0, expect, "ext={ext:?}");
    }
}

/// 同じ名前の一時表と永続ビューが共存するとき、`TRUNCATE <名前>` は一時表を空にし、`42809` にならない。
#[test]
fn truncate_prefers_a_temp_table_over_a_same_named_view() {
    let (core, _g) = path_world("sql3754-temp");
    let sess_pre = ["CREATE TEMP TABLE v (id BIGINT PRIMARY KEY, body TEXT)"];
    let pre = ["INSERT INTO v (id, body) VALUES (1, 'x')"];
    for ext in [None, Some(false), Some(true)] {
        let mut o = obs(OPERATOR, &pre, "TRUNCATE v");
        o.sess_pre = &sess_pre;
        o.ext = ext;
        o.follow = Some("SELECT id FROM v");
        let (first, follow) = run_obs(&core, &o);
        assert!(!matches!(first, Resp::Err(..)), "ext={ext:?}: {first:?}");
        assert_eq!(follow, Some(id_rows(&[])), "ext={ext:?}");
    }
}

/// Issue #3754 の追補: 別の DDL を積んだ Tx での `TRUNCATE <確定済みのビュー>` は、簡易・拡張（DDL の前後に Parse）の
/// どれでも `42809`（#3754 の前と同じ。繰り延べがビューの展開の印を立てて `0A000` にしない）。同じ Tx で作ったビューへの
/// `TRUNCATE` は、どの経路も書き込みへ届かず `42P01`。いずれも基表の行は残る。
#[test]
fn truncate_a_view_in_a_tx_with_other_ddl_never_reaches_the_write() {
    let (core, _g) = path_world("sql3754-otherddl");
    let rows = auto_resp(&core, OPERATOR, "SELECT id FROM t");
    let wrong = Resp::Err("42809", "wrong object type: v".to_string());
    let pre_a = ["CREATE TABLE x (id int)"];
    for ext in [None, Some(false), Some(true)] {
        let mut o = obs(OPERATOR, &pre_a, "TRUNCATE v");
        o.ext = ext;
        assert_eq!(run_obs(&core, &o).0, wrong, "a ext={ext:?}");
    }
    let pre_b = ["CREATE VIEW nv AS SELECT id, body FROM t"];
    for ext in [None, Some(false), Some(true)] {
        let mut o = obs(OPERATOR, &pre_b, "TRUNCATE nv");
        o.ext = ext;
        let expect = Resp::Err("42P01", "undefined table: nv".to_string());
        assert_eq!(run_obs(&core, &o).0, expect, "b ext={ext:?}");
    }
    assert_eq!(auto_resp(&core, OPERATOR, "SELECT id FROM t"), rows);
}

/// 所有者ロール `own`（ID 1）がビュー `public.v` と後順位の SCHEMA `s` の表 `s.v` を持ち、ACL の主体 `r`（ID 2）には
/// `s.v` の TRUNCATE（`granted`）または SELECT だけを与える世界。`drop_first` なら `public.v` を先に確定して消す。
fn truncate_acl_world(label: &str, granted: bool, drop_first: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    for sql in ["CREATE ROLE own", "CREATE ROLE r"] {
        auto_as(&core, OPERATOR, sql);
    }
    let grant = if granted { "TRUNCATE" } else { "SELECT" };
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO t (id, body) VALUES (10, 'x') USING OPERATION_ID 'op-t-10'",
        "CREATE SCHEMA s",
        "GRANT USAGE ON SCHEMA s TO r",
        "CREATE TABLE s.v (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO s.v (id, body) VALUES (7, 'x') USING OPERATION_ID 'op-sv-7'",
        &format!("GRANT {grant} ON s.v TO r"),
        "CREATE VIEW public.v AS SELECT id, body FROM t",
        "GRANT SELECT ON public.v TO r",
    ] {
        auto_as(&core, OWN, sql);
    }
    if drop_first {
        auto_as(&core, OWN, "DROP VIEW public.v");
    }
    (core, g)
}

/// Issue #3754 の追補: ACL の主体（DDL 権限なし）の `TRUNCATE <ビュー>` は、繰り延べで Parse を通しても、ビューには
/// TRUNCATE 権限を要求せず権限の有無に依らず `42809`。表に解決された名前（後順位の `s.v`）だけ TRUNCATE 権限が効き、
/// 未 GRANT は `42501`。ビューの有無・ACL でビューの応答が分かれない。
#[test]
fn truncate_privilege_is_required_only_for_a_name_that_resolves_to_a_table() {
    let sp = ["SET search_path TO public, s"];
    for granted in [true, false] {
        let (live, _g) = truncate_acl_world(&format!("sql3754-acl-{granted}"), granted, false);
        let (gone, _g2) = truncate_acl_world(&format!("sql3754-acl-gone-{granted}"), granted, true);
        let wrong = Resp::Err("42809", "wrong object type: v".to_string());
        let table = |core: &EngineCore, ext: Option<bool>, sql: &str| {
            let mut o = obs(ACL, &[], sql);
            o.sess_pre = &sp;
            o.ext = ext;
            run_obs(core, &o).0
        };
        for ext in [None, Some(false), Some(true)] {
            // ビューが解決される世界は権限に依らず `42809`。
            assert_eq!(
                table(&live, ext, "TRUNCATE v"),
                wrong,
                "granted={granted} ext={ext:?}"
            );
            // 表へ解決される世界（ビューが消えている）と、表の直接指定は TRUNCATE 権限が効く。
            for (core, sql) in [(&gone, "TRUNCATE v"), (&live, "TRUNCATE s.v")] {
                let r = table(core, ext, sql);
                if granted {
                    assert!(!matches!(r, Resp::Err(..)), "{sql} ext={ext:?}: {r:?}");
                } else {
                    assert!(
                        matches!(&r, Resp::Err(c, _) if *c == "42501"),
                        "{sql} ext={ext:?}: {r:?}"
                    );
                }
            }
        }
    }
}

// ---------------------------------------------------------------------
// 受入基準 4: ACL・ポリシー・所有者・トリガ
// ---------------------------------------------------------------------

/// ロール束縛のセッションが、権限の有無（GRANT 済み・未 GRANT・行ポリシー付きの基表）で差が出ない同一の
/// 応答（`42P01`・同じ文言）を得る。DDL を積まない世界（自動コミットで DROP 済み）とも一致し、COMMIT 後の
/// 論理ダンプ（権限・所有者・ポリシーの宣言）も自動コミットの世界と一致する。DROP 前は陽性対照を取る。
#[test]
fn bound_roles_get_identical_responses_whatever_the_acl_was() {
    let mut per_variant: Vec<Vec<Resp>> = Vec::new();
    for (variant, control) in [
        ("granted", id_rows(&[10, 11])),
        ("ungranted", id_rows(&[10, 11])),
        ("rls", id_rows(&[11])),
    ] {
        let (live, _g0) = acl_world(&format!("sql3720-acl-live-{variant}"), variant, false);
        for who in [OWN, RR] {
            assert_eq!(
                run_obs(&live, &obs(who, &[], "SELECT id FROM v")),
                (control.clone(), None),
                "{variant}: positive control"
            );
        }
        let (base, _g1) = acl_world(&format!("sql3720-acl-base-{variant}"), variant, true);
        let (core, _g2) = acl_world(&format!("sql3720-acl-txn-{variant}"), variant, false);
        let mut seen = Vec::new();
        for who in [OWN, RR] {
            for sql in DML {
                let pre = ["DROP VIEW v"];
                let got = run_obs(&core, &obs(who, &pre, sql));
                assert_eq!(got, run_obs(&base, &obs(who, &[], sql)), "{variant} {sql}");
                assert_eq!(got, (undefined_v(), None), "{variant} {:?} {sql}", who.role);
                seen.push(got.0);
            }
        }
        per_variant.push(seen);
        let r = txn_script(&core, OWN, &["BEGIN", "DROP VIEW v", "COMMIT"]);
        assert_eq!(r[2], Resp::Done("Commit".into()), "{variant}");
        assert_eq!(
            dump_of(&core, "alice"),
            dump_of(&base, "alice"),
            "{variant}"
        );
        for who in [OWN, RR] {
            assert_eq!(
                auto_resp(&core, who, "SELECT id FROM v"),
                undefined_v(),
                "{variant}"
            );
        }
    }
    assert_eq!(per_variant[0], per_variant[1]);
    assert_eq!(per_variant[0], per_variant[2]);
}

/// ロール束縛のセッションの拡張クエリは、DDL を積んだ Tx で消したビューの行を返さない（拒否か `42P01`）。
/// 権限の有無で応答が変わらない。
#[test]
fn bound_role_extended_queries_never_return_rows_of_a_dropped_view() {
    let mut seen: Vec<Vec<Resp>> = Vec::new();
    for variant in ["granted", "ungranted", "rls"] {
        let (core, _g) = acl_world(&format!("sql3720-aclext-{variant}"), variant, false);
        let mut v = Vec::new();
        for who in [OWN, RR] {
            for parse_before in [true, false] {
                for sql in [
                    "SELECT id FROM v",
                    "INSERT INTO v (id, body) VALUES (99, 'x')",
                ] {
                    let pre = ["DROP VIEW v"];
                    let mut o = obs(who, &pre, sql);
                    o.ext = Some(parse_before);
                    let (r, _) = run_obs(&core, &o);
                    assert!(matches!(r, Resp::Err(..)), "{variant} {sql}: {r:?}");
                    v.push(r);
                }
            }
        }
        seen.push(v);
    }
    assert_eq!(seen[0], seen[1]);
    assert_eq!(seen[0], seen[2]);
}

/// 権限・行ポリシー・INSTEAD OF トリガを持てるのは SCHEMA 配下のビューだけで、その `DROP VIEW` は Tx 内でも受理する
/// （Issue #4020）。SCHEMA 配下の DROP は厳格側の印（`schema_relations_dropped`）を立てるため、後続の `SELECT` は
/// 固定文言の `0A000` で閉じる（受け皿は #3693）。ROLLBACK 後は元のビュー・権限・トリガのまま、COMMIT 後は
/// 自動コミットで DROP した世界と一致する（ロール別の応答）。
#[test]
// tracked: #4338
fn schema_scoped_views_with_acl_policy_or_trigger_can_be_dropped_in_a_transaction() {
    for variant in ["granted", "rls", "trigger"] {
        let mut worlds = Vec::new();
        for kind in ["base", "rollback", "commit"] {
            let (core, g) = new_core(&format!("sql3720-schema-{variant}-{kind}"));
            for sql in ["CREATE ROLE own", "CREATE ROLE r"] {
                auto_as(&core, OPERATOR, sql);
            }
            let mut setup_sql = vec![
                "CREATE SCHEMA s",
                "GRANT USAGE ON SCHEMA s TO r",
                "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
                "INSERT INTO s.t (id, body) VALUES (10, 'x') USING OPERATION_ID 'op-st-10'",
                "INSERT INTO s.t (id, body) VALUES (11, 'x') USING OPERATION_ID 'op-st-11'",
                "CREATE VIEW s.v AS SELECT id, body FROM s.t",
                "GRANT SELECT ON s.v TO r",
            ];
            match variant {
                "rls" => setup_sql.extend([
                    "ALTER TABLE s.t ENABLE ROW LEVEL SECURITY",
                    "CREATE POLICY t_sel ON s.t FOR SELECT USING (id > 10)",
                ]),
                "trigger" => setup_sql.extend([
                    "CREATE FUNCTION f_io() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$",
                    "CREATE TRIGGER g_i INSTEAD OF INSERT ON s.v FOR EACH ROW EXECUTE FUNCTION f_io()",
                ]),
                _ => {}
            }
            for sql in setup_sql {
                auto_as(&core, OWN, sql);
            }
            let before = auto_resp(&core, RR, "SELECT id FROM s.v");
            assert!(matches!(before, Resp::Rows(_)), "{variant}: {before:?}");
            match kind {
                "base" => {
                    auto_as(&core, OWN, "DROP VIEW s.v");
                }
                "rollback" => {
                    let r = txn_script(
                        &core,
                        OWN,
                        &["BEGIN", "DROP VIEW s.v", "SELECT id FROM s.v", "ROLLBACK"],
                    );
                    assert!(matches!(r[1], Resp::Done(_)), "{variant}: {:?}", r[1]);
                    assert!(
                        matches!(r[2], Resp::Err("0A000", _)),
                        "{variant}: {:?}",
                        r[2]
                    );
                    assert_eq!(
                        auto_resp(&core, RR, "SELECT id FROM s.v"),
                        before,
                        "{variant}"
                    );
                }
                _ => {
                    let r = txn_script(&core, OWN, &["BEGIN", "DROP VIEW s.v", "COMMIT"]);
                    assert_eq!(r[2], Resp::Done("Commit".into()), "{variant}");
                }
            }
            let after = (
                auto_resp(&core, RR, "SELECT id FROM s.v"),
                auto_resp(&core, OWN, "SELECT id FROM s.v"),
            );
            worlds.push((kind, after));
            drop(g);
        }
        assert_eq!(worlds[0].1, worlds[2].1, "{variant}: commit == autocommit");
        assert!(matches!(worlds[0].1 .0, Resp::Err("42P01", _)), "{variant}");
    }
}

/// 消したビュー名を同じ Tx の中で取り直す形（表・ビュー・索引・SEQUENCE）は厳格側で、COMMIT 後の状態
/// （論理ダンプ・ロール別の応答）が自動コミットで同じ順に実行した世界と一致する。旧ビューの GRANT・所有者が
/// 新しいオブジェクトへ付いていない（GRANT 済みのロール `r` の応答が自動コミットの世界と同じ）。
#[test]
// tracked: #4335
fn retaking_a_dropped_view_name_is_strict_and_leaves_no_old_acl_after_commit() {
    for (label, create) in [
        ("table", "CREATE TABLE v (id BIGINT PRIMARY KEY, body TEXT)"),
        ("view", "CREATE VIEW v AS SELECT id FROM u"),
        ("index", "CREATE INDEX v ON t (body)"),
        ("seq", "CREATE SEQUENCE v"),
    ] {
        let (base, _g1) = acl_world(&format!("sql3720-rt-base-{label}"), "granted", true);
        auto_as(&base, OWN, create);
        let (core, _g2) = acl_world(&format!("sql3720-rt-txn-{label}"), "granted", false);
        let pre = ["DROP VIEW v", create];
        let (r, _) = run_obs(&core, &obs(OWN, &pre, "SELECT id FROM u"));
        if matches!(label, "view" | "index") {
            // 消したビューの名前のビュー・索引としての作り直しは Issue #3784 で受理した（`sql3784_acl.rs`）。
            assert_eq!(r, id_rows(&[1]), "{label}");
        } else {
            assert!(matches!(r, Resp::Err("0A000", _)), "{label}: {r:?}");
        }
        let script = txn_script(&core, OWN, &["BEGIN", "DROP VIEW v", create, "COMMIT"]);
        assert_eq!(script[3], Resp::Done("Commit".into()), "{label}");
        assert_eq!(dump_of(&core, "alice"), dump_of(&base, "alice"), "{label}");
        for who in [OWN, RR] {
            for q in [
                "SELECT id FROM v",
                "INSERT INTO v (id, body) VALUES (98, 'x')",
            ] {
                assert_eq!(
                    auto_resp(&core, who, q),
                    auto_resp(&base, who, q),
                    "{label} {:?} {q}",
                    who.role
                );
            }
        }
    }
    // 別名の索引・表の作成は厳格側へ倒さない（`CREATE INDEX` の取り直し判定が `false` の側）。
    let (core, _g) = acl_world("sql3720-rt-fresh", "granted", false);
    for create in [
        "CREATE INDEX i2 ON t (body)",
        "CREATE TABLE fresh (id BIGINT PRIMARY KEY)",
    ] {
        let pre = ["DROP VIEW v", create];
        assert_eq!(
            run_obs(&core, &obs(OWN, &pre, "SELECT id FROM u")),
            (id_rows(&[1]), None),
            "{create}"
        );
    }
}

/// UNIQUE／PRIMARY KEY の自動索引名が消したビュー名と一致する形。索引名（制約名）は関係の名前空間に載らず
/// 自動コミットでも衝突しないため、Tx でも受理のまま。COMMIT 後に旧ビューの GRANT が新しいオブジェクト名の
/// 参照に効かない（応答が自動コミットの世界と一致する）。SERIAL の暗黙 SEQUENCE 名の一致は別（下のテスト）。
#[test]
fn view_named_like_an_implicit_index_leaves_no_old_acl() {
    for (vname, table_sql) in [
        (
            "ux_pkey",
            "CREATE TABLE ux (id BIGINT PRIMARY KEY, body TEXT)",
        ),
        (
            "ux_body_key",
            "CREATE TABLE ux (id BIGINT, body TEXT UNIQUE)",
        ),
        ("ux_id_key", "CREATE TABLE ux (id BIGINT UNIQUE, body TEXT)"),
    ] {
        let mk = |l: &str| {
            let (core, g) = acl_world(l, "granted", false);
            auto_as(
                &core,
                OWN,
                &format!("CREATE VIEW {vname} AS SELECT id, body FROM u"),
            );
            auto_as(&core, OWN, &format!("GRANT SELECT, INSERT ON {vname} TO r"));
            (core, g)
        };
        let (live, _g0) = mk(&format!("sql3720-sr-live-{vname}"));
        assert!(
            matches!(auto_resp(&live, OWN, table_sql), Resp::Done(_)),
            "{vname}"
        );
        let (base, _g1) = mk(&format!("sql3720-sr-base-{vname}"));
        auto_as(&base, OWN, &format!("DROP VIEW {vname}"));
        auto_as(&base, OWN, table_sql);
        let (core, _g2) = mk(&format!("sql3720-sr-txn-{vname}"));
        let drop_sql = format!("DROP VIEW {vname}");
        let r = txn_script(
            &core,
            OWN,
            &["BEGIN", &drop_sql, table_sql, "SELECT id FROM u", "COMMIT"],
        );
        assert_eq!(
            r[2],
            Resp::Done("CreateTable(CreateTableOutcome)".into()),
            "{vname}"
        );
        assert_eq!(r[3], id_rows(&[1]), "{vname}");
        assert_eq!(r[4], Resp::Done("Commit".into()), "{vname}");
        for who in [OWN, RR] {
            let q = format!("SELECT id FROM {vname}");
            let got = auto_resp(&core, who, &q);
            assert_eq!(got, auto_resp(&base, who, &q), "{vname} {:?}", who.role);
            assert_eq!(got, Resp::Err("42P01", format!("undefined table: {vname}")));
        }
    }
}

/// SERIAL の暗黙 SEQUENCE 名が消したビュー名と一致する形（Issue #3741・#3785）。後続文は `recreated` で
/// write txn 側の ACL・解決を使って受理し、COMMIT 後は自動コミットの世界と一致する。旧ビューの GRANT が
/// 新しい表・SEQUENCE の参照に効かない。
#[test]
fn view_named_like_an_implicit_sequence_matches_the_autocommit_world_in_the_txn() {
    let vname = "sr_id_seq";
    let table_sql = "CREATE TABLE sr (id SERIAL PRIMARY KEY, body TEXT)";
    let mk = |l: &str| {
        let (core, g) = acl_world(l, "granted", false);
        auto_as(
            &core,
            OWN,
            &format!("CREATE VIEW {vname} AS SELECT id, body FROM u"),
        );
        auto_as(&core, OWN, &format!("GRANT SELECT, INSERT ON {vname} TO r"));
        (core, g)
    };
    let (base, _g1) = mk("sql3720-sq-base");
    auto_as(&base, OWN, &format!("DROP VIEW {vname}"));
    auto_as(&base, OWN, table_sql);
    let (core, _g2) = mk("sql3720-sq-txn");
    let drop_sql = format!("DROP VIEW {vname}");
    let r = txn_script(
        &core,
        OWN,
        &[
            "BEGIN",
            &drop_sql,
            table_sql,
            "SELECT id FROM u",
            "ROLLBACK",
        ],
    );
    assert_eq!(
        r[2],
        Resp::Done("CreateTable(CreateTableOutcome)".into()),
        "{vname}"
    );
    assert_eq!(r[3], id_rows(&[1]), "{vname}");
    let r = txn_script(&core, OWN, &["BEGIN", &drop_sql, table_sql, "COMMIT"]);
    assert_eq!(r[3], Resp::Done("Commit".into()), "{vname}");
    for who in [OWN, RR] {
        let q = format!("SELECT id FROM {vname}");
        let got = auto_resp(&core, who, &q);
        assert_eq!(got, auto_resp(&base, who, &q), "{vname} {:?}", who.role);
        assert_eq!(got, Resp::Err("42P01", format!("undefined table: {vname}")));
    }
}

// ---------------------------------------------------------------------
// 受入基準 6: 3 テナントと他接続
// ---------------------------------------------------------------------

fn tenant_world(label: &str, hidden: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    seed(&core);
    setup(&core, "alice", "CREATE VIEW v AS SELECT id, body FROM t");
    if hidden {
        for q in [
            "CREATE SCHEMA hidden",
            "CREATE TABLE hidden.t (id BIGINT PRIMARY KEY, body TEXT)",
            "CREATE VIEW hidden.v AS SELECT id, body FROM hidden.t",
        ] {
            auto_as(&core, BOB, q);
        }
    }
    (core, g)
}

/// alice の Tx が `DROP VIEW` を保持している間も、別接続（alice・bob・carol）の読みは待たずに従来の
/// ビューの行（各テナントの自分の行だけ）を返す。待ちが出たら timeout で失敗させる（報告対象）。
#[test]
fn other_connections_keep_reading_while_a_drop_view_is_pending() {
    let (core, _g) = tenant_world("sql3720-others", false);
    let mut s = session_of(OPERATOR);
    let mut txn = core.new_session_transaction();
    let c = ctx("alice");
    for q in ["BEGIN", "DROP VIEW v"] {
        assert!(matches!(
            summarize(core.execute_sql_in_txn(&c, &mut s, &mut txn, q)),
            Resp::Done(_)
        ));
    }
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|sc| {
        for tenant in ["alice", "bob", "carol"] {
            let tx = tx.clone();
            let core = &core;
            sc.spawn(move || {
                let who = Who {
                    tenant,
                    role: None,
                    acl_only: false,
                };
                let r = (
                    tenant,
                    auto_resp(core, who, "SELECT id FROM v"),
                    auto_resp(core, who, "SELECT id FROM t"),
                );
                tx.send(r).ok();
            });
        }
        drop(tx);
        let mut got = Vec::new();
        for _ in 0..3 {
            got.push(
                rx.recv_timeout(Duration::from_secs(20))
                    .expect("a read waited for the pending DROP VIEW writer"),
            );
        }
        got.sort_by_key(|g| g.0);
        let expect = [("alice", [10, 11]), ("bob", [20, 21]), ("carol", [30, 31])];
        for (g, (tenant, ids)) in got.iter().zip(expect) {
            assert_eq!(g.0, tenant);
            assert_eq!(g.1, id_rows(&ids), "{tenant}");
            assert_eq!(g.2, id_rows(&ids), "{tenant}");
        }
    });
    let _ = core.execute_sql_in_txn(&c, &mut s, &mut txn, "ROLLBACK");
}

/// 3 テナントそれぞれの Tx で `DROP VIEW` した後、失敗応答は文言まで同一で、成功応答は自分の行だけを含む。
/// 他テナントの SCHEMA の同名ビュー `hidden.v` の有無は、alice の応答に一切影響しない。
#[test]
fn responses_are_identical_across_tenants_and_blind_to_foreign_schema_objects() {
    let (core, _g) = tenant_world("sql3720-tenant-plain", false);
    let alice: Vec<(Resp, Option<Resp>)> = STMTS
        .iter()
        .map(|sql| run_obs(&core, &obs(OPERATOR, &["DROP VIEW v"], sql)))
        .collect();
    assert_eq!(alice[0], (undefined_v(), None));
    for (tenant, ids) in [("bob", [20, 21]), ("carol", [30, 31])] {
        let who = Who {
            tenant,
            role: None,
            acl_only: false,
        };
        for (sql, a) in STMTS.iter().zip(&alice) {
            let r = run_obs(&core, &obs(who, &["DROP VIEW v"], sql));
            if let Resp::Err(..) = a.0 {
                assert_eq!(&r, a, "{tenant}: {sql}");
            }
        }
        assert_eq!(
            run_obs(&core, &obs(who, &["DROP VIEW v"], "SELECT id FROM u")),
            (id_rows(&ids), None),
            "{tenant}"
        );
    }
    let (with_hidden, _g2) = tenant_world("sql3720-tenant-hidden", true);
    let extra = [
        "SELECT id FROM hidden.v",
        "DROP VIEW hidden.v",
        "SELECT id FROM hidden.t",
        "INSERT INTO hidden.v (id, body) VALUES (1, 'x')",
        "TRUNCATE hidden.v",
        "SET search_path TO hidden",
    ];
    for sql in STMTS.iter().chain(extra.iter()) {
        let pre = ["DROP VIEW v"];
        assert_eq!(
            run_obs(&with_hidden, &obs(OPERATOR, &pre, sql)),
            run_obs(&core, &obs(OPERATOR, &pre, sql)),
            "{sql}"
        );
    }
    assert_eq!(
        run_obs(
            &core,
            &obs(OPERATOR, &["DROP VIEW v"], "SELECT id FROM hidden.v")
        ),
        (
            Resp::Err("3F000", "schema does not exist: hidden".into()),
            None
        )
    );
}

// ---------------------------------------------------------------------
// 受入基準 5・その他: トリガ本体・ルーチン・カーソル・CASCADE
// ---------------------------------------------------------------------

/// 消したビューを読むトリガ本体・関数・DECLARE 済みカーソルは、古いビューの行を返さない。拒否は、DDL を積んだ
/// Tx の既存の許可リストの規則（ルーチン呼び出し・FETCH は `0A000`）。トリガ付き表の UPDATE／DELETE は自動コミットと一致する（#3737）。
/// FROM 付きの SELECT の選択リスト・WHERE の関数呼び出しは、自動コミットでも同じ拒否で応答が一致する。
#[test]
// intentional: docs/design/explicit-transaction.md
fn trigger_bodies_routines_and_cursors_never_read_the_dropped_view() {
    let (base, _g1) = acl_world("sql3720-rt-b", "granted", true);
    let (core, _g2) = acl_world("sql3720-rt-t", "granted", false);
    for c in [&base, &core] {
        for q in [
            "CREATE SCHEMA s",
            "CREATE TABLE audit (lv TEXT)",
            "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
            "INSERT INTO s.tt (id, body) VALUES (1, 'x') USING OPERATION_ID 'op-tt-1'",
            "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE n BIGINT; BEGIN SELECT COUNT(*) INTO n FROM v; RETURN NEW; END $$",
            "CREATE TRIGGER tg BEFORE UPDATE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            "CREATE TRIGGER tg2 BEFORE DELETE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
        ] {
            auto_as(c, OPERATOR, q);
        }
    }
    let pre = ["DROP VIEW v"];
    for sql in [
        "UPDATE s.tt SET body = 'z' WHERE id = 1",
        "DELETE FROM s.tt WHERE id = 1",
    ] {
        // Issue #3737: 両世界とも本体が消えたビューを読んで `42P01` になる（Tx は古い定義で通さない）。
        assert_eq!(
            run_obs(&base, &obs(OPERATOR, &[], sql)).0,
            undefined_v(),
            "{sql}"
        );
        assert_eq!(
            run_obs(&core, &obs(OPERATOR, &pre, sql)),
            run_obs(&base, &obs(OPERATOR, &[], sql)),
            "{sql}"
        );
    }
    // トリガの無いイベントの INSERT は一致する。
    let ins = "INSERT INTO s.tt (id, body) VALUES (2, 'x') USING OPERATION_ID 'op-tt-2'";
    assert_eq!(
        run_obs(&core, &obs(OPERATOR, &pre, ins)),
        run_obs(&base, &obs(OPERATOR, &[], ins))
    );
    // 関数（セッション内で定義）。
    let mut n = 0;
    for (sql, same) in [
        ("SELECT rf(1)", false),
        ("SELECT rf(1) FROM u", true),
        ("SELECT id, rf(id) FROM u", true),
        ("SELECT id FROM u WHERE rf(id) > 0", true),
    ] {
        n += 1;
        let def = format!(
            "CREATE FUNCTION rf{n}(x BIGINT) RETURNS BIGINT LANGUAGE sql AS $$ SELECT COUNT(*) FROM v $$"
        );
        let sess = [def.as_str()];
        let sql = sql.replace("rf(", &format!("rf{n}("));
        let mut ob = obs(OPERATOR, &[], &sql);
        ob.sess_pre = &sess;
        let mut ot = obs(OPERATOR, &pre, &sql);
        ot.sess_pre = &sess;
        let (b, t) = (run_obs(&base, &ob).0, run_obs(&core, &ot).0);
        assert!(matches!(t, Resp::Err(..)), "{sql}: {t:?}");
        if same {
            assert_eq!(b, t, "{sql}");
        } else {
            assert!(matches!(t, Resp::Err("0A000", _)), "{sql}: {t:?}");
        }
    }
    // DROP の前に DECLARE したカーソルの FETCH は、古い行を返さない。
    let cur = ["DECLARE c CURSOR FOR SELECT id FROM v", "DROP VIEW v"];
    let (r, _) = run_obs(&core, &obs(OPERATOR, &cur, "FETCH ALL FROM c"));
    assert!(matches!(r, Resp::Err("0A000", _)), "{r:?}");
    // DROP の後に生きている表で宣言したカーソルは受理し、オラクルと一致する。
    let live_pre = ["DROP VIEW v", "DECLARE c CURSOR FOR SELECT id FROM u"];
    let live_base = ["DECLARE c CURSOR FOR SELECT id FROM u"];
    let (t, b) = (
        run_obs(&core, &obs(OPERATOR, &live_pre, "FETCH ALL FROM c")),
        run_obs(&base, &obs(OPERATOR, &live_base, "FETCH ALL FROM c")),
    );
    assert!(
        matches!(&t.0, Resp::Done(d) if d.contains("Fetch(")),
        "{:?}",
        t.0
    );
    assert_eq!(t, b);
    // 消えたビューの宣言は両世界で 42P01。
    let gone_pre = ["DROP VIEW v"];
    let decl = "DECLARE c CURSOR FOR SELECT id FROM v";
    assert_eq!(
        run_obs(&core, &obs(OPERATOR, &gone_pre, decl)),
        run_obs(&base, &obs(OPERATOR, &[], decl))
    );
}

/// CASCADE: 依存ビューの連鎖は全部「無い」になり、matview が連鎖に入る形（直接・ビュー越し）も受理側。
/// `DROP VIEW` が連鎖で消すのはビューと matview だけ（外部キーは表の DROP だけ）。
#[test]
fn cascade_chains_are_dropped_and_matview_in_the_chain_is_accepted() {
    let (core, _g) = acl_world("sql3720-chain", "granted", false);
    auto_as(&core, OWN, "CREATE VIEW dep AS SELECT id FROM v");
    auto_as(&core, OWN, "CREATE VIEW dep2 AS SELECT id FROM dep");
    for sql in [
        "SELECT id FROM v",
        "SELECT id FROM dep",
        "SELECT id FROM dep2",
    ] {
        let pre = ["DROP VIEW v CASCADE"];
        let (r, _) = run_obs(&core, &obs(OPERATOR, &pre, sql));
        assert!(matches!(r, Resp::Err("42P01", _)), "{sql}: {r:?}");
    }
    let pre = ["DROP VIEW v CASCADE"];
    assert_eq!(
        run_obs(&core, &obs(OPERATOR, &pre, "SELECT id FROM u")),
        (id_rows(&[1]), None)
    );
    // matview が連鎖の末端（ビュー越し）にある形も受理する。
    auto_as(
        &core,
        OWN,
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM dep2",
    );
    for pre in [["DROP VIEW v CASCADE"], ["DROP VIEW dep CASCADE"]] {
        assert_eq!(
            run_obs(&core, &obs(OPERATOR, &pre, "SELECT id FROM u")),
            (id_rows(&[1]), None),
            "{pre:?}"
        );
        let (r, _) = run_obs(&core, &obs(OPERATOR, &pre, "SELECT id FROM mv"));
        assert!(matches!(r, Resp::Err("42P01", _)), "{pre:?}: {r:?}");
    }
}
