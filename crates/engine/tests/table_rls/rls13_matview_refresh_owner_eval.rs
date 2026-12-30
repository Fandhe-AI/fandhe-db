//! `REFRESH MATERIALIZED VIEW` の本文を、実行者ではなく matview の所有者で評価することの結合テスト（RLS-13・TABLE-42・
//! SQL-40 のポインタ。Issue #4665。設計記録: `docs/design/role-privilege-model.md` の「matview の REFRESH」節）。
//!
//! 世界（[`world`]）は、`TO <ロール>` の許可・制限ポリシーを
//! 持つ基表 `docs`（id 1〜4）を、`own` は 1・2、`oth` は 2〜4、`mnt` は 4 だけ見えるように作る。matview は基表を
//! 直接・VIEW 経由・別の matview 経由で読む。実行者（所有者・`MAINTAIN` 保持者・初期ロール相当）を替えても、中身は
//! 所有者に見える行と一致しなければならない。
//!
//! 期待値は「matview の所有者に適用されるポリシーで見える行」で、PostgreSQL 17 と同じになるのは、基表の所有者が別のロールで、
//! 本文が基表を直接（または基表を直接読む matview を）読む形だけ。`postgres:17.11` での実測では、[`world`] と同じく基表と
//! VIEW の所有者も `own` のとき、`own` の matview は `1,2,3,4`（基表の所有者には行ポリシーが効かない。本実装は `1,2`）、
//! VIEW を読む matview の所有者を `oth` にすると `1,2,3,4`（VIEW の下の表は VIEW の所有者で判定する。本実装は `2,3,4`）に
//! なる。どちらも matview に限らない既存の差で、記録先は `docs/design/role-privilege-model.md` の「matview の REFRESH」節。
//!
//! 認可の可否は `rls12_matview_refresh_authz` が受け持つ。

use std::time::Duration;

use engine::core::{EngineCore, MaterializationJobLimits, RestoredMatview};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::LedgerMode;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::matview_jobs::drain_materialization_jobs;
use crate::temp_db::{unique_db_path, CleanupGuard};

/// ロール ID は新しい DB での作成順（1 始まり）で決まる。
pub(crate) const OWN: u64 = 1;
pub(crate) const OTH: u64 = 2;
pub(crate) const MNT: u64 = 3;
pub(crate) const MEM: u64 = 4;
pub(crate) const NOI: u64 = 5;
pub(crate) const PLAIN: u64 = 6;
pub(crate) const ROLES: [&str; 6] = ["own", "oth", "mnt", "mem", "noi", "plain"];

pub(crate) fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// `injected` のテナントの文脈を実体化の対象にした core（空なら注入なし）。
pub(crate) fn new_core(label: &str, injected: &[&str]) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    (open_core(&path, injected), guard)
}

pub(crate) fn open_core(path: &std::path::Path, injected: &[&str]) -> EngineCore {
    let storage = Storage::open(path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_ledger_mode(LedgerMode::CompareOnlyWithoutLedger);
    if injected.is_empty() {
        core
    } else {
        // 失敗したジョブを待たずに流しきるため、再試行 0 回・待ち 0 にする。
        let limits =
            MaterializationJobLimits::new(usize::MAX, Duration::from_secs(60), 0, Duration::ZERO)
                .expect("limits");
        core.with_materialization_contexts(injected.iter().map(|t| ctx(t)).collect())
            .with_materialization_job_limits(limits)
    }
}

/// 未束縛で DDL 権限だけを持つセッション（カタログが正でないテナントの運用者）。
pub(crate) fn operator(tenant: &str) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant(tenant));
    s.allow_ddl();
    s
}

/// ロール `id` に束縛したセッション。`ddl` が真なら DDL 権限あり。
pub(crate) fn bound(tenant: &str, id: u64, ddl: bool) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant(tenant));
    s.bind_role_ids(id, id);
    if ddl {
        s.allow_ddl();
    }
    s
}

pub(crate) fn run(
    core: &EngineCore,
    tenant: &str,
    s: &mut SessionState,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
}

pub(crate) fn ok(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) {
    if let Err(e) = run(core, tenant, s, sql) {
        panic!("{sql}: {} {e}", e.wire_code());
    }
}

/// 失敗した文の `<SQLSTATE>: <文言>`。成功なら `ok`。
pub(crate) fn code(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> String {
    match run(core, tenant, s, sql) {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

pub(crate) fn tx<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    match core.execute_sql_in_txn(&ctx(tenant), s, txn, sql) {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// `SELECT id FROM <rel>` の結果（昇順の `1,2` の形）。失敗は `<SQLSTATE>`。
pub(crate) fn ids(core: &EngineCore, tenant: &str, s: &mut SessionState, rel: &str) -> String {
    let sql = format!("SELECT id FROM {rel} ORDER BY id");
    match run(core, tenant, s, &sql) {
        Ok(SqlOutcome::Query(r)) => r
            .rows
            .iter()
            .map(|row| match row.cells.first() {
                Some(engine::sql::exec::Cell::Integer(n)) => n.to_string(),
                Some(engine::sql::exec::Cell::SignedInteger(n)) => n.to_string(),
                other => panic!("unexpected cell {other:?}"),
            })
            .collect::<Vec<_>>()
            .join(","),
        Ok(o) => panic!("expected a query result, got {o:?}"),
        Err(e) => e.wire_code().to_string(),
    }
}

/// 中身を誰の権限にもよらず読むための、行ポリシーの無い matview の読み手（matview 自身に RLS は無い）。
pub(crate) fn content(core: &EngineCore, tenant: &str, mv: &str) -> String {
    ids(core, tenant, &mut operator(tenant), mv)
}

/// テナント `t` のロールと、ポリシー付きの基表・各経路の matview を作る（matview の所有者は `own`）。
pub(crate) fn world(core: &EngineCore, t: &str) {
    let mut op = operator(t);
    for r in ROLES {
        ok(core, t, &mut op, &format!("CREATE ROLE {r}"));
    }
    let mut own = bound(t, OWN, true);
    for sql in [
        "GRANT own TO mem",
        "GRANT own TO noi WITH INHERIT FALSE",
        "CREATE TABLE docs (id BIGINT PRIMARY KEY, v TEXT)",
        "INSERT INTO docs (id, v) VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd')",
        "GRANT SELECT ON docs TO PUBLIC",
        "CREATE POLICY p_own ON docs TO own USING (id <= 2)",
        "CREATE POLICY p_oth ON docs TO oth USING (true)",
        "CREATE POLICY r_oth ON docs AS RESTRICTIVE TO oth USING (id >= 2)",
        "CREATE POLICY p_mnt ON docs TO mnt USING (id = 4)",
        "ALTER TABLE docs ENABLE ROW LEVEL SECURITY",
        "CREATE VIEW v AS SELECT id FROM docs",
        "GRANT SELECT ON v TO PUBLIC",
        "CREATE MATERIALIZED VIEW m_direct AS SELECT id FROM docs",
        "CREATE MATERIALIZED VIEW m_view AS SELECT id FROM v",
        "CREATE MATERIALIZED VIEW m_nested AS SELECT id FROM m_direct",
        "CREATE UNIQUE INDEX m_direct_u ON m_direct (id)",
        "GRANT SELECT, MAINTAIN ON m_direct TO mnt",
        "GRANT SELECT, MAINTAIN ON m_view TO mnt",
        "GRANT SELECT, MAINTAIN ON m_nested TO mnt",
    ] {
        ok(core, t, &mut own, sql);
    }
}

/// 初期ロールの全権限を持つセッション（`--users` の初期ロール相当。`ddl` は別軸）。
pub(crate) fn initial_role(tenant: &str, id: u64, ddl: bool) -> SessionState {
    let mut s = bound(tenant, id, ddl);
    s.grant_bootstrap_all_privileges();
    s
}

/// 誰が REFRESH しても、中身は所有者に見える行（基表の直接・VIEW 経由・matview 経由）。
#[test]
fn refresh_stores_the_rows_visible_to_the_owner() {
    let (core, _g) = new_core("rls13-refresh-owner", &[]);
    world(&core, "t1");
    for mv in ["m_direct", "m_view", "m_nested"] {
        assert_eq!(content(&core, "t1", mv), "1,2", "{mv} after create");
    }
    let executors: [(&str, SessionState); 4] = [
        ("owner", bound("t1", OWN, true)),
        ("maintain", bound("t1", MNT, true)),
        ("initial role", initial_role("t1", OTH, true)),
        ("unbound operator", operator("t1")),
    ];
    for (who, mut s) in executors {
        for mv in ["m_direct", "m_view", "m_nested"] {
            for form in ["", "CONCURRENTLY "] {
                if !form.is_empty() && mv != "m_direct" {
                    continue;
                }
                let sql = format!("REFRESH MATERIALIZED VIEW {form}{mv}");
                ok(&core, "t1", &mut s, &sql);
                assert_eq!(content(&core, "t1", mv), "1,2", "{who}: {sql}");
            }
        }
    }
}

/// 制限（RESTRICTIVE）ポリシーも所有者で判定し、`OWNER TO` の後は新しい所有者で評価する。
#[test]
fn refresh_follows_owner_changes_and_restrictive_policies() {
    let (core, _g) = new_core("rls13-refresh-owner-change", &[]);
    world(&core, "t1");
    let mut own = bound("t1", OWN, true);
    for mv in ["m_direct", "m_view"] {
        ok(
            &core,
            "t1",
            &mut own,
            &format!("ALTER MATERIALIZED VIEW {mv} OWNER TO oth"),
        );
        assert_eq!(content(&core, "t1", mv), "1,2", "OWNER TO keeps the rows");
        let mut mnt = bound("t1", MNT, true);
        ok(
            &core,
            "t1",
            &mut mnt,
            &format!("REFRESH MATERIALIZED VIEW {mv}"),
        );
        assert_eq!(content(&core, "t1", mv), "2,3,4", "{mv}");
    }
}

/// 明示 Tx の REFRESH も所有者で評価し、Tx の後続の文と次の文は実行者のロールへ戻っている。
#[test]
fn refresh_in_a_transaction_restores_the_executor_role() {
    let (core, _g) = new_core("rls13-refresh-owner-tx", &[]);
    world(&core, "t1");
    let mut s = bound("t1", MNT, true);
    let mut t = core.new_session_transaction();
    for sql in ["BEGIN", "REFRESH MATERIALIZED VIEW m_direct", "COMMIT"] {
        assert_eq!(tx(&core, "t1", &mut s, &mut t, sql), "ok", "{sql}");
    }
    assert_eq!(content(&core, "t1", "m_direct"), "1,2");
    // 成功の後も失敗の後も、基表は実行者（`mnt`）に見える行だけを返す。
    assert_eq!(ids(&core, "t1", &mut s, "docs"), "4");
    ok(
        &core,
        "t1",
        &mut bound("t1", OWN, true),
        "REVOKE SELECT ON docs FROM PUBLIC",
    );
    assert!(code(&core, "t1", &mut s, "REFRESH MATERIALIZED VIEW nosuch").starts_with("42P01"));
    ok(
        &core,
        "t1",
        &mut bound("t1", OWN, true),
        "GRANT SELECT ON docs TO mnt",
    );
    assert_eq!(ids(&core, "t1", &mut s, "docs"), "4");
}

/// 別テナントの所有者は互いに影響しない。他文脈の実体化ジョブは、その文脈のテナントの所有者行で評価し、所有者行の無い
/// 文脈はロール無しで評価する（名前付きロール宛のポリシーがあれば実体化されない＝`55000`。広い行を書かない）。
#[test]
fn jobs_evaluate_as_the_owner_recorded_for_their_own_tenant() {
    let (core, _g) = new_core("rls13-refresh-owner-job", &["t1", "t2", "t3"]);
    for t in ["t2", "t3"] {
        let mut op = operator(t);
        for r in ["own2", "oth2"] {
            ok(&core, t, &mut op, &format!("CREATE ROLE {r}_{t}"));
        }
    }
    // t2 のロールは 1・2、t3 は 3・4。
    let mut c1 = operator("t1");
    ok(&core, "t1", &mut c1, "CREATE ROLE r1");
    let mut r1 = bound("t1", 5, true);
    ok(
        &core,
        "t1",
        &mut r1,
        "CREATE TABLE docs (id BIGINT PRIMARY KEY, v TEXT)",
    );
    for t in ["t1", "t2", "t3"] {
        ok(
            &core,
            t,
            &mut operator(t),
            "INSERT INTO docs (id, v) VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        );
    }
    for (role, t) in [(1, "t2"), (3, "t3")] {
        let mut s = bound(t, role, true);
        ok(&core, t, &mut s, "GRANT SELECT ON docs TO PUBLIC");
        for sql in [
            format!("CREATE POLICY p1 ON docs TO own2_{t} USING (id = 1)"),
            format!("CREATE POLICY p2 ON docs TO oth2_{t} USING (id = 2)"),
            "ALTER TABLE docs ENABLE ROW LEVEL SECURITY".to_string(),
        ] {
            ok(&core, t, &mut s, &sql);
        }
    }
    ok(
        &core,
        "t1",
        &mut r1,
        "CREATE MATERIALIZED VIEW m AS SELECT id FROM docs",
    );
    // t2 だけ所有者を記録する。
    ok(
        &core,
        "t2",
        &mut bound("t2", 1, true),
        "ALTER MATERIALIZED VIEW m OWNER TO oth2_t2",
    );
    ok(&core, "t1", &mut r1, "REFRESH MATERIALIZED VIEW m");
    drain_materialization_jobs(&core);
    assert_eq!(content(&core, "t1", "m"), "1,2,3");
    assert_eq!(content(&core, "t2", "m"), "2");
    assert_eq!(content(&core, "t3", "m"), "55000");
}

/// 所有者が本文の relation の `SELECT` を失ったら、`MAINTAIN` 保持者・初期ロール・未束縛の運用者のどれが実行しても
/// `42501` で旧実体が残る。列単位の付与で足り、`WITH NO DATA` は検査しない（PostgreSQL 17 と同じ）。
#[test]
fn refresh_requires_the_owner_to_hold_select_on_the_sources() {
    let (core, _g) = new_core("rls13-refresh-owner-select", &[]);
    world(&core, "t1");
    // 基表の所有者を替えて、`own` の `SELECT` の根拠を付与だけにする。
    let mut op = bound("t1", OTH, true);
    op.grant_bootstrap_all_privileges();
    ok(
        &core,
        "t1",
        &mut bound("t1", OWN, true),
        "REVOKE SELECT ON docs FROM PUBLIC",
    );
    ok(&core, "t1", &mut op, "ALTER TABLE docs OWNER TO plain");
    let executors = || {
        [
            ("maintain", bound("t1", MNT, true)),
            ("initial role", initial_role("t1", OTH, true)),
            ("unbound operator", operator("t1")),
        ]
    };
    for (who, mut s) in executors() {
        let got = code(&core, "t1", &mut s, "REFRESH MATERIALIZED VIEW m_direct");
        assert_eq!(got, "42501: permission denied for relation", "{who}");
        assert_eq!(content(&core, "t1", "m_direct"), "1,2", "{who}: kept");
    }
    ok(&core, "t1", &mut op, "GRANT SELECT (id) ON docs TO own");
    for (who, mut s) in executors() {
        ok(&core, "t1", &mut s, "REFRESH MATERIALIZED VIEW m_direct");
        assert_eq!(content(&core, "t1", "m_direct"), "1,2", "{who}");
    }
    ok(&core, "t1", &mut op, "REVOKE SELECT (id) ON docs FROM own");
    ok(
        &core,
        "t1",
        &mut bound("t1", MNT, true),
        "REFRESH MATERIALIZED VIEW m_direct WITH NO DATA",
    );
    assert_eq!(content(&core, "t1", "m_direct"), "55000");
}

/// 復元専用の入口は所有者で評価し、所有者の `SELECT` の検査だけを省く。`REFRESH` 以外の文は受け付けず、同じ状態の
/// 通常の入口（未束縛・DDL 権限あり）は `42501` のまま（省略は復元だけに閉じる）。
#[test]
fn only_the_restore_entry_skips_the_owner_select_check() {
    let (core, _g) = new_core("rls13-refresh-restore", &[]);
    world(&core, "t1");
    let mut op = bound("t1", OTH, true);
    op.grant_bootstrap_all_privileges();
    ok(
        &core,
        "t1",
        &mut bound("t1", OWN, true),
        "REVOKE SELECT ON docs FROM PUBLIC",
    );
    ok(&core, "t1", &mut op, "ALTER TABLE docs OWNER TO plain");
    let refresh = "REFRESH MATERIALIZED VIEW m_direct";
    assert!(code(&core, "t1", &mut operator("t1"), refresh).starts_with("42501"));
    assert_eq!(
        core.restore_refresh_materialized_view(&ctx("t1"), refresh)
            .expect("restore entry"),
        RestoredMatview::Populated
    );
    // 行ポリシーは所有者として適用される（全行にはならない）。
    assert_eq!(content(&core, "t1", "m_direct"), "1,2");
    // 直後の通常の入口へ省略が残らない。
    assert!(code(&core, "t1", &mut operator("t1"), refresh).starts_with("42501"));
    for sql in [
        "DROP TABLE docs",
        "SELECT id FROM docs",
        "CREATE TABLE z (id BIGINT)",
        "BEGIN",
    ] {
        let e = core
            .restore_refresh_materialized_view(&ctx("t1"), sql)
            .expect_err(sql);
        assert_eq!(e.wire_code(), "42601", "{sql}");
    }
}

/// 実体化を待っている文脈を残して DB を開き直しても、再開したジョブはその文脈のテナントの所有者で評価する。
#[test]
fn resumed_jobs_evaluate_as_the_owner_after_a_restart() {
    let path = unique_db_path("rls13-refresh-owner-resume");
    let _g = CleanupGuard(path.clone());
    let injected = ["t1", "t2"];
    {
        let core = open_core(&path, &injected);
        ok(&core, "t1", &mut operator("t1"), "CREATE ROLE r1");
        for r in ["a2", "b2"] {
            ok(
                &core,
                "t2",
                &mut operator("t2"),
                &format!("CREATE ROLE {r}"),
            );
        }
        let mut r1 = bound("t1", 1, true);
        ok(
            &core,
            "t1",
            &mut r1,
            "CREATE TABLE docs (id BIGINT PRIMARY KEY)",
        );
        let mut a2 = bound("t2", 2, true);
        for sql in [
            "INSERT INTO docs (id) VALUES (1), (2), (3)",
            "GRANT SELECT ON docs TO PUBLIC",
            "CREATE POLICY p1 ON docs TO a2 USING (id = 1)",
            "CREATE POLICY p2 ON docs TO b2 USING (id = 2)",
            "ALTER TABLE docs ENABLE ROW LEVEL SECURITY",
        ] {
            ok(&core, "t2", &mut a2, sql);
        }
        ok(
            &core,
            "t1",
            &mut r1,
            "CREATE MATERIALIZED VIEW m AS SELECT id FROM docs",
        );
        ok(
            &core,
            "t2",
            &mut a2,
            "ALTER MATERIALIZED VIEW m OWNER TO b2",
        );
        assert_eq!(content(&core, "t2", "m"), "55000");
    }
    let core = open_core(&path, &injected);
    assert_eq!(content(&core, "t2", "m"), "55000");
    core.request_materialization_resume();
    drain_materialization_jobs(&core);
    assert_eq!(content(&core, "t2", "m"), "2");
}

/// 復元専用の入口は、評価するロールが決まらない matview（所有者の記録なし・`TO <ロール>` のポリシーあり）と、それを読む
/// matview を、推測で評価せず中身なしのまま残して知らせる（Issue #4666）。中身がすでにあれば、中身なしとは報告せずに
/// 失敗し、中身も変えない。ポリシーの無い表だけを読む matview は、所有者の記録が無くても従来どおり作り直す。
// intentional: docs/design/logical-dump.md
#[test]
fn restore_leaves_matviews_without_a_known_role_unpopulated() {
    let (core, _g) = new_core("rls13-restore-ownerless", &[]);
    let mut op = operator("t1");
    for sql in [
        "CREATE ROLE r",
        "CREATE TABLE docs (id BIGINT PRIMARY KEY)",
        "CREATE TABLE plain (id BIGINT PRIMARY KEY)",
        "INSERT INTO docs (id) VALUES (1), (2)",
        "INSERT INTO plain (id) VALUES (7)",
        "CREATE MATERIALIZED VIEW had AS SELECT id FROM docs",
        "CREATE MATERIALIZED VIEW direct AS SELECT id FROM docs WITH NO DATA",
        "CREATE MATERIALIZED VIEW nested AS SELECT id FROM direct WITH NO DATA",
        "CREATE MATERIALIZED VIEW open AS SELECT id FROM plain WITH NO DATA",
        "CREATE POLICY p ON docs TO r USING (id = 1)",
        "ALTER TABLE docs ENABLE ROW LEVEL SECURITY",
    ] {
        ok(&core, "t1", &mut op, sql);
    }
    let restore = |mv: &str| {
        core.restore_refresh_materialized_view(
            &ctx("t1"),
            &format!("REFRESH MATERIALIZED VIEW {mv}"),
        )
        .map_err(|e| e.wire_code())
    };
    assert_eq!(
        restore("direct"),
        Ok(RestoredMatview::EvaluationRoleUnknown)
    );
    assert_eq!(restore("nested"), Ok(RestoredMatview::SourceNotPopulated));
    assert_eq!(restore("open"), Ok(RestoredMatview::Populated));
    assert_eq!(restore("had"), Err("0A000"));
    for (mv, want) in [
        ("direct", "55000"),
        ("nested", "55000"),
        ("open", "7"),
        ("had", "1,2"),
    ] {
        assert_eq!(content(&core, "t1", mv), want, "{mv}");
    }
    // 所有者を記録すれば（DDL 権限のあるロールで行う）、その所有者に見える行で作れる。
    ok(
        &core,
        "t1",
        &mut bound("t1", 1, true),
        "ALTER MATERIALIZED VIEW direct OWNER TO r",
    );
    assert_eq!(restore("direct"), Ok(RestoredMatview::Populated));
    assert_eq!(restore("nested"), Ok(RestoredMatview::Populated));
    assert_eq!(content(&core, "t1", "direct"), "1");
    assert_eq!(content(&core, "t1", "nested"), "1");
}
