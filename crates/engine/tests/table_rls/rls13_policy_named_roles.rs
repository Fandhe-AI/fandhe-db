//! `CREATE POLICY ... TO <名前付きロール>` の解決・適用・`DROP ROLE` の依存の結合テスト（RLS-13・RLS-12、SQL-39 の
//! ポインタ。Issue #4371。設計記録: `docs/design/row-security-policy-composition.md`）。
//!
//! 期待値は `postgres:17` の使い捨てコンテナでの照合結果（同設計記録の「`TO` の名前付きロール」節）。主体は
//! 非所有者・`NOBYPASSRLS` のロール。ロール ID は新しい DB での作成順（1 始まり）で決まる。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::LedgerMode;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const ADM: u64 = 1;
const GRP: u64 = 2;
const MI: u64 = 3;
const MN: u64 = 4;
const OTH: u64 = 5;
const TOP: u64 = 6;
const SO: u64 = 7;

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_ledger_mode(LedgerMode::CompareOnlyWithoutLedger),
        guard,
    )
}

/// ロール ID `id` に束縛したセッション。`ddl` が真なら DDL 権限あり（運用者）。
fn bound(tenant: &str, id: u64, ddl: bool) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant(tenant));
    s.bind_role_ids(id, id);
    if ddl {
        s.allow_ddl();
    }
    s
}

fn run(
    core: &EngineCore,
    tenant: &str,
    s: &mut SessionState,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
}

fn ok(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> SqlOutcome {
    run(core, tenant, s, sql).unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()))
}

fn err(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> SqlSurfaceError {
    match run(core, tenant, s, sql) {
        Ok(o) => panic!("{sql} must fail, got {o:?}"),
        Err(e) => e,
    }
}

/// `SELECT id FROM docs ORDER BY id` の結果（`1,2` の形）。失敗は `<SQLSTATE>`。
fn ids(core: &EngineCore, tenant: &str, s: &mut SessionState) -> String {
    ids_of(core, tenant, s, "docs")
}

fn ids_of(core: &EngineCore, tenant: &str, s: &mut SessionState, table: &str) -> String {
    match run(
        core,
        tenant,
        s,
        &format!("SELECT id FROM {table} ORDER BY id"),
    ) {
        Ok(SqlOutcome::Query(r)) => r
            .rows
            .iter()
            .map(|row| match &row.cells[0] {
                engine::sql::exec::Cell::Integer(n) => n.to_string(),
                engine::sql::exec::Cell::SignedInteger(n) => n.to_string(),
                other => panic!("unexpected cell {other:?}"),
            })
            .collect::<Vec<_>>()
            .join(","),
        Ok(o) => panic!("expected a query result, got {o:?}"),
        Err(e) => e.wire_code().to_string(),
    }
}

fn list(ns: &[i64]) -> String {
    ns.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
}

/// テナント `t` の世界: `adm`（ID 1・所有者）・`grp`・`mi`（`grp` を INHERIT で継承）・`mn`（`grp` を
/// NOINHERIT で付与）・`oth`・`top`（`mi` を継承）・`so`（`grp` を `SET` のみで付与）。
fn world(core: &EngineCore, t: &str) -> SessionState {
    let mut op = SessionState::default();
    assert!(op.bind_resolution_tenant(t));
    op.allow_ddl();
    for r in ["adm", "grp", "mi", "mn", "oth", "top", "so"] {
        ok(core, t, &mut op, &format!("CREATE ROLE {r}"));
    }
    let mut adm = bound(t, ADM, true);
    for sql in [
        "GRANT grp TO mi",
        "GRANT grp TO mn WITH INHERIT FALSE",
        "GRANT mi TO top",
        "GRANT grp TO so WITH INHERIT FALSE, SET TRUE",
        "CREATE TABLE docs (id BIGINT PRIMARY KEY, v TEXT)",
        "INSERT INTO docs (id, v) VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd')",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON docs TO PUBLIC",
        "CREATE POLICY pp ON docs TO grp USING (id <= 2)",
        "CREATE POLICY pr ON docs AS RESTRICTIVE TO oth USING (id >= 2)",
        "CREATE POLICY pw ON docs FOR INSERT TO grp WITH CHECK (id < 100)",
        "ALTER TABLE docs ENABLE ROW LEVEL SECURITY",
    ] {
        ok(core, t, &mut adm, sql);
    }
    adm
}

/// 適用は現在ロール（継承込み）にだけ効く。読み取り・UPDATE・INSERT の WITH CHECK・RESTRICTIVE を PG 17 と照合。
#[test]
fn policies_apply_to_the_current_role_with_inheritance() {
    let (core, _g) = new_core("rls13-named-apply");
    let mut adm = world(&core, "t1");
    for (who, want) in [
        (GRP, vec![1, 2]),
        (MI, vec![1, 2]),
        (TOP, vec![1, 2]),
        (MN, vec![]),
        (OTH, vec![]),
    ] {
        let mut s = bound("t1", who, false);
        assert_eq!(ids(&core, "t1", &mut s), list(&want), "role {who}");
    }
    // NOINHERIT の付与は `SET ROLE` の前は効かず、後は効く。
    let mut so = bound("t1", SO, false);
    assert_eq!(ids(&core, "t1", &mut so), list(&[]));
    ok(&core, "t1", &mut so, "SET ROLE grp");
    assert_eq!(ids(&core, "t1", &mut so), list(&[1, 2]));
    ok(&core, "t1", &mut so, "RESET ROLE");
    assert_eq!(ids(&core, "t1", &mut so), list(&[]));

    let mut mi = bound("t1", MI, false);
    assert!(matches!(
        ok(&core, "t1", &mut mi, "UPDATE docs SET v = 'x' WHERE id = 1"),
        SqlOutcome::Update(o) if o.rows_affected == 1
    ));
    ok(
        &core,
        "t1",
        &mut mi,
        "INSERT INTO docs (id, v) VALUES (5, 'e')",
    );
    assert_eq!(
        err(
            &core,
            "t1",
            &mut mi,
            "INSERT INTO docs (id, v) VALUES (500, 'z')"
        )
        .wire_code(),
        "42501"
    );
    let mut mn = bound("t1", MN, false);
    assert_eq!(
        err(
            &core,
            "t1",
            &mut mn,
            "INSERT INTO docs (id, v) VALUES (6, 'f')"
        )
        .wire_code(),
        "42501"
    );

    // PERMISSIVE を足すと RESTRICTIVE と合成される（`oth` は 2 以上の行だけ）。
    ok(
        &core,
        "t1",
        &mut adm,
        "CREATE POLICY pp2 ON docs TO oth USING (true)",
    );
    let mut oth = bound("t1", OTH, false);
    assert_eq!(ids(&core, "t1", &mut oth), list(&[2, 3, 4, 5]));
    // 付与の取り消しは次の文から効く。
    ok(&core, "t1", &mut adm, "REVOKE grp FROM mi");
    let mut mi = bound("t1", MI, false);
    assert_eq!(ids(&core, "t1", &mut mi), list(&[]));
}

/// ロール未束縛で名前付きロール宛のポリシーが該当する文は、固定文言の `0A000` で拒否する（名前を含めない）。
// intentional: docs/design/row-security-policy-composition.md
#[test]
fn unbound_session_is_rejected_with_a_fixed_message() {
    let (core, _g) = new_core("rls13-named-unbound");
    let _adm = world(&core, "t1");
    let mut un = SessionState::default();
    assert!(un.bind_resolution_tenant("t1"));
    for sql in [
        "SELECT id FROM docs",
        "INSERT INTO docs (id, v) VALUES (9, 'z')",
        "UPDATE docs SET v = 'x' WHERE id = 1",
    ] {
        let e = err(&core, "t1", &mut un, sql);
        assert_eq!(e.wire_code(), "0A000", "{sql}");
        assert_eq!(
            e.to_string(),
            "feature not supported: row-level security policies for named roles require a bound role",
            "{sql}"
        );
    }
}

/// 不在の名前と他テナントにだけ在る名前は同じ応答で、何も残さない。`CURRENT_USER` 系は束縛中のロールへ解決される。
#[test]
fn unknown_and_cross_tenant_roles_are_rejected_without_side_effects() {
    let (core, _g) = new_core("rls13-named-missing");
    let mut adm1 = world(&core, "t1");
    let mut op2 = SessionState::default();
    assert!(op2.bind_resolution_tenant("t2"));
    op2.allow_ddl();
    ok(&core, "t2", &mut op2, "CREATE ROLE only_t2");
    let absent = err(
        &core,
        "t1",
        &mut adm1,
        "CREATE POLICY pz ON docs TO nobody USING (true)",
    );
    let cross = err(
        &core,
        "t1",
        &mut adm1,
        "CREATE POLICY pz ON docs TO only_t2 USING (true)",
    );
    assert_eq!(absent.wire_code(), "42704");
    assert_eq!(cross.wire_code(), "42704");
    assert_eq!(
        absent.to_string().replace("nobody", "X"),
        cross.to_string().replace("only_t2", "X")
    );
    let e = err(&core, "t1", &mut adm1, "ALTER POLICY pp ON docs TO only_t2");
    assert_eq!(e.wire_code(), "42704");
    // 何も保存していない: 同名で作り直せ、`pp` は元の `grp` 宛のまま。
    ok(
        &core,
        "t1",
        &mut adm1,
        "CREATE POLICY pz ON docs TO oth USING (true)",
    );
    let mut grp = bound("t1", GRP, false);
    assert_eq!(ids(&core, "t1", &mut grp), list(&[1, 2]));

    // `CURRENT_USER` は束縛中のロール（`grp`）へ解決され、保存後に `SET ROLE` しても変わらない。
    ok(
        &core,
        "t1",
        &mut adm1,
        "CREATE POLICY pc ON docs AS RESTRICTIVE TO CURRENT_USER USING (id <> 1)",
    );
    let mut grp = bound("t1", GRP, false);
    assert_eq!(ids(&core, "t1", &mut grp), list(&[1, 2]));
    let mut un = SessionState::default();
    assert!(un.bind_resolution_tenant("t1"));
    un.allow_ddl();
    assert_eq!(
        err(
            &core,
            "t1",
            &mut un,
            "CREATE POLICY pu ON docs TO CURRENT_USER"
        )
        .wire_code(),
        "42501"
    );
    assert_eq!(
        err(
            &core,
            "t1",
            &mut un,
            "CREATE POLICY pu ON docs TO SESSION_USER"
        )
        .wire_code(),
        "42501"
    );
}

/// 対象ロールを参照するポリシーがある間の `DROP ROLE` は `2BP01`（autocommit・明示 Tx とも）。消した後は成功。
#[test]
fn drop_role_is_blocked_by_dependent_policies() {
    let (core, _g) = new_core("rls13-named-drop");
    let mut adm = world(&core, "t1");
    let e = err(&core, "t1", &mut adm, "DROP ROLE oth");
    assert_eq!(e.wire_code(), "2BP01");
    assert!(!e.to_string().contains("pr"), "{e}");
    let mut txn = core.new_session_transaction();
    ok_tx(&core, &mut adm, &mut txn, "BEGIN");
    let got = core
        .execute_sql_in_txn(&ctx("t1"), &mut adm, &mut txn, "DROP ROLE oth")
        .expect_err("tx");
    assert_eq!(got.wire_code(), "2BP01");
    ok_tx(&core, &mut adm, &mut txn, "ROLLBACK");
    let mut o = SessionState::default();
    assert!(o.bind_resolution_tenant("t1"));
    o.allow_ddl();
    ok(&core, "t1", &mut adm, "DROP POLICY pr ON docs");
    ok(&core, "t1", &mut o, "DROP ROLE oth");
    // 改名しても `TO` は ID を指すため追随する。
    let mut un = SessionState::default();
    assert!(un.bind_resolution_tenant("t1"));
    un.allow_ddl();
    ok(&core, "t1", &mut un, "ALTER ROLE grp RENAME TO grp2");
    let mut mi = bound("t1", MI, false);
    assert_eq!(ids(&core, "t1", &mut mi), list(&[1, 2]));
}

fn ok_tx<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'a>,
    sql: &str,
) {
    core.execute_sql_in_txn(&ctx("t1"), s, txn, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
}

/// 3 テナントに同名のロール・ポリシーを作っても、結果にもエラー文言にも他テナントの行・名前が出ない。
#[test]
fn three_tenants_stay_isolated() {
    let (core, _g) = new_core("rls13-named-tenants");
    let _a = world(&core, "t1");
    // ロール ID は DB 全体で作成順に続く（t2: 8〜）。t2・t3 は `grp` だけを持つ。
    let mut next_id = 8;
    for (t, tbl, rows) in [("t2", "d2", [11, 12]), ("t3", "d3", [21, 22])] {
        let mut op = SessionState::default();
        assert!(op.bind_resolution_tenant(t));
        op.allow_ddl();
        for r in ["adm", "grp"] {
            ok(&core, t, &mut op, &format!("CREATE ROLE {r}"));
        }
        let mut adm = bound(t, next_id, true);
        for sql in [
            format!("CREATE TABLE {tbl} (id BIGINT PRIMARY KEY, v TEXT)"),
            format!(
                "INSERT INTO {tbl} (id, v) VALUES ({}, 'x'), ({}, 'y')",
                rows[0], rows[1]
            ),
            format!("GRANT SELECT ON {tbl} TO PUBLIC"),
            format!("CREATE POLICY pp ON {tbl} TO grp USING (id = {})", rows[0]),
            format!("ALTER TABLE {tbl} ENABLE ROW LEVEL SECURITY"),
        ] {
            ok(&core, t, &mut adm, &sql);
        }
        let mut grp = bound(t, next_id + 1, false);
        assert_eq!(ids_of(&core, t, &mut grp, tbl), rows[0].to_string(), "{t}");
        // 自テナントのポリシーが指さないロール（`adm`）には、行が 1 件も見えない。
        let mut other = bound(t, next_id, false);
        assert_eq!(ids_of(&core, t, &mut other, tbl), "", "{t}");
        // 他テナントのロール ID を束縛しても、t1 の `docs` のポリシーを突破して行を読めない。
        assert_ne!(ids_of(&core, t, &mut grp, "docs"), list(&[1, 2]), "{t}");
        next_id += 2;
    }
    let mut g1 = bound("t1", GRP, false);
    assert_eq!(ids(&core, "t1", &mut g1), list(&[1, 2]));
    // 他テナントの表名・ポリシー名・ロール ID は、エラー文言に現れない（文言は利用者が書いた名前だけを含む）。
    let mut adm1 = bound("t1", ADM, true);
    let e = err(
        &core,
        "t1",
        &mut adm1,
        "CREATE POLICY pz ON docs TO ghost USING (true)",
    );
    assert_eq!(e.to_string(), "role \"ghost\" does not exist");
}

/// 同じ明示 Tx で作ったロールも `TO` に解決でき、ROLLBACK すると保存も残らない。COMMIT 後は適用される。
#[test]
fn role_created_in_the_same_transaction_resolves_and_rolls_back() {
    let (core, _g) = new_core("rls13-named-txn");
    let mut adm = world(&core, "t1");
    let mut txn = core.new_session_transaction();
    ok_tx(&core, &mut adm, &mut txn, "BEGIN");
    ok_tx(&core, &mut adm, &mut txn, "CREATE ROLE fresh");
    ok_tx(
        &core,
        &mut adm,
        &mut txn,
        "CREATE POLICY pf ON docs TO fresh USING (true)",
    );
    ok_tx(&core, &mut adm, &mut txn, "ROLLBACK");
    // 巻き戻した後は、ロールもポリシーも無い。
    let e = err(
        &core,
        "t1",
        &mut adm,
        "CREATE POLICY pf ON docs TO fresh USING (true)",
    );
    assert_eq!(e.wire_code(), "42704");
    let mut txn = core.new_session_transaction();
    ok_tx(&core, &mut adm, &mut txn, "BEGIN");
    ok_tx(&core, &mut adm, &mut txn, "CREATE ROLE fresh");
    ok_tx(
        &core,
        &mut adm,
        &mut txn,
        "CREATE POLICY pf ON docs TO fresh USING (true)",
    );
    ok_tx(&core, &mut adm, &mut txn, "COMMIT");
    ok(&core, "t1", &mut adm, "DROP POLICY pf ON docs");
}
