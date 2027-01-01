//! 明示 Tx で列を DROP した後に同名の列を ADD しても、旧列の列 ACL が新しい列に効かないこと
//! （SQL-80 のポインタ、Issue #4208。設計記録: `docs/design/explicit-transaction.md` の「#4208 の実装記録」）。
//!
//! 所有者（運用者権限つきの束縛ロール `ra`・ID 1）が DDL を積み、ACL の対象 `rb`（ID 2）が同じ Tx で後続文を流す。
//! 基準は、同じ DDL を autocommit で確定させた世界で `rb` が新しい Tx で流した応答。

use std::sync::Arc;

use engine::core::{EngineCore, PreparedSql};
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;

use crate::sql3737_common::copy_in;
use crate::sql3737_txn_update_delete_triggers::{auto, ctx, ddl_session_for, new_core, tx};
use crate::sql3782_common::tag;
use crate::temp_db::CleanupGuard;

/// 後続文を流す入口。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    /// 簡易クエリ。
    Simple,
    /// 拡張クエリ。DDL の後に Parse する。
    ExtAfter,
    /// 拡張クエリ。DDL の前に Parse した文を DDL の後に Bind・Execute する。
    ExtBefore,
    /// 拡張クエリの Describe（DDL の後に Parse）だけ。
    Describe,
    /// 簡易クエリの `COPY ... TO STDOUT`。
    Copy,
}

const ROUTES: [Route; 5] = [
    Route::Simple,
    Route::ExtAfter,
    Route::ExtBefore,
    Route::Describe,
    Route::Copy,
];

/// DDL を積んだ Tx の後続文が、主体に依らないゲートで返す固定文言の `0A000`。
const CLOSED: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";
/// 権限・ポリシー・ロール・トリガの DDL と同居した Tx の後続文が返す固定文言の `0A000`（Issue #3316 の閉じ方）。
const CLOSED_GUARDED: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet";
/// SCHEMA の DDL と同居した Tx の後続文が返す固定文言の `0A000`（Issue #3315 の閉じ方）。
const CLOSED_SCHEMA: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet";
const DENIED: &str = "42501: permission denied for relation";
/// DDL の前に Parse した文を、列の型が変わった後に再利用したときの固定文言（名前・存在を含まない）。
const CACHED_PLAN: &str = "0A000: feature not supported: cached plan must not change result type or parameter types; re-prepare the statement";
const DROP: &str = "ALTER TABLE @T@ DROP COLUMN a";
const ADD: &str = "ALTER TABLE @T@ ADD COLUMN a INTEGER DEFAULT 7";
const RENAME: &str = "ALTER TABLE @T@ RENAME COLUMN a TO b";

/// 検査する DDL の列。
const SCENARIOS: &[(&str, &[&str])] = &[
    ("drop_add", &[DROP, ADD]),
    (
        "drop_add_multiple",
        &["ALTER TABLE @T@ DROP COLUMN a, ADD COLUMN a INTEGER DEFAULT 7"],
    ),
    ("drop_only", &[DROP]),
    ("rename_add", &[RENAME, ADD]),
    (
        "drop_add_rename",
        &[DROP, ADD, "ALTER TABLE @T@ RENAME COLUMN a TO c"],
    ),
    (
        "rename_drop_add",
        &[
            RENAME,
            "ALTER TABLE @T@ DROP COLUMN b",
            "ALTER TABLE @T@ ADD COLUMN b INTEGER DEFAULT 7",
        ],
    ),
    ("drop_add_drop_add", &[DROP, ADD, DROP, ADD]),
    // ACL の読み取り元を write txn へ切り替えられない DDL との同居（切り替えられない形は固定文言の `0A000` で閉じる）。
    ("drop_add_empty_schema", &[DROP, ADD, "CREATE SCHEMA s2"]),
    (
        "function_ddl_drop",
        &[
            "CREATE FUNCTION one() RETURNS BIGINT LANGUAGE sql AS $$ SELECT 1 $$",
            DROP,
        ],
    ),
];

/// テナントごとの `(ra, rb)` のロール ID（ロールは全テナントで通し番号。alice の後に bob・carol の順に作る）。
fn role_ids(tenant: &str) -> (u64, u64) {
    match tenant {
        "alice" => (1, 2),
        "bob" => (3, 4),
        _ => (5, 6),
    }
}

/// SQL 中の表名の置き場（`@T@`）を実際の表名へ置き換える（同じ DDL・probe を `t` と `s.t` の両方へ使う）。
fn fill(sql: &str, table: &str) -> String {
    sql.replace("@T@", table)
}

fn owner_for(tenant: &str) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant(tenant));
    let (ra, _) = role_ids(tenant);
    s.bind_role_ids(ra, ra);
    s.allow_ddl();
    s
}

fn subject_for(tenant: &str) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant(tenant));
    let (_, rb) = role_ids(tenant);
    s.bind_role_ids(rb, rb);
    s
}

/// 1 テナント分の初期化（権限の DDL は運用者権限つきのロールが流す）。`t` は alice が作る共有の名前で、bob・carol は自分の行と、
/// 自分の表（`bob_t`・`carol_t`。同名のロール `rb` への列の付与つき）を持つ。
fn setup_tenant(core: &EngineCore, tenant: &str, row_a: i64) {
    let mut s = ddl_session_for(tenant);
    let mut own = owner_for(tenant);
    auto(core, tenant, &mut s, "CREATE ROLE ra");
    auto(core, tenant, &mut s, "CREATE ROLE rb");
    let table = if tenant == "alice" {
        "t".to_string()
    } else {
        format!("{tenant}_t")
    };
    auto(
        core,
        tenant,
        &mut s,
        &format!("CREATE TABLE {table} (id INTEGER PRIMARY KEY, a INTEGER, v INTEGER)"),
    );
    auto(
        core,
        tenant,
        &mut s,
        &format!(
            "INSERT INTO {table} (id, a, v) VALUES (1, {row_a}, {})",
            row_a * 10
        ),
    );
    auto(
        core,
        tenant,
        &mut own,
        &format!("GRANT SELECT (a), UPDATE (a), INSERT (a) ON {table} TO rb"),
    );
    if tenant != "alice" {
        // 共有の表 `t` にも自分の行を持つ（alice の応答に現れない）。
        let id = if tenant == "bob" { 2 } else { 3 };
        auto(
            core,
            tenant,
            &mut s,
            &format!(
                "INSERT INTO t (id, a, v) VALUES ({id}, {row_a}, {})",
                row_a * 10
            ),
        );
    }
    // `SET ROLE rb` を許す（単一セッションの経路。`ra` が `rb` のメンバー）。
    auto(core, tenant, &mut own, "GRANT rb TO ra");
}

/// 基準の世界（`ddl` を autocommit で確定済み）と、DDL を Tx に積む世界。`others` は bob・carol も同じ形の表を持つ。
struct World {
    oracle: EngineCore,
    stacked: EngineCore,
    _guards: [CleanupGuard; 2],
}

impl World {
    fn new(label: &str, ddl: &[&str], others: bool) -> Self {
        let (oracle, g1) = new_core(&format!("sql4208-{label}-o"));
        let (stacked, g2) = new_core(&format!("sql4208-{label}-s"));
        for core in [&oracle, &stacked] {
            setup_tenant(core, "alice", 10);
            if others {
                // 他テナントの行・ロール・表・列の付与（値は alice と異なる）。
                setup_tenant(core, "bob", 21);
                setup_tenant(core, "carol", 31);
            }
        }
        let mut s = owner_for("alice");
        for d in ddl {
            auto(&oracle, "alice", &mut s, &fill(d, "t"));
        }
        Self {
            oracle,
            stacked,
            _guards: [g1, g2],
        }
    }
}

/// 後続文の種類。`Col` は 1 列の読み取り（`SELECT <col> FROM @T@`・`COPY @T@ (<col>) TO STDOUT`）、`Sql` は簡易クエリだけで流す文。
#[derive(Clone, Copy)]
enum Probe {
    Col(&'static str),
    Sql(&'static str),
}

const PROBES: &[Probe] = &[
    Probe::Col("a"),
    Probe::Col("b"),
    Probe::Col("c"),
    Probe::Col("v"),
    Probe::Col("id"),
    Probe::Sql("SELECT * FROM @T@"),
    Probe::Sql("SELECT id FROM @T@ WHERE a = 7"),
    Probe::Sql("UPDATE @T@ SET a = 1 WHERE id = 1"),
    Probe::Sql("INSERT INTO @T@ (id, a) VALUES (9, 3)"),
];

/// 1 本の Tx（所有者の `BEGIN`・`ddl`、`rb` の `probe`、`ROLLBACK`）での `rb` の応答。`ddl` が空なら基準の世界の観測。
/// `None` はその入口で流せない組（`COPY` で `Sql` など）。
fn observe(
    core: &EngineCore,
    tenant: &str,
    route: Route,
    ddl: &[&str],
    probe: Probe,
) -> Option<String> {
    observe_on(core, tenant, "t", route, ddl, probe)
}

/// [`observe`] の表名つき版。
fn observe_on(
    core: &EngineCore,
    tenant: &str,
    table: &str,
    route: Route,
    ddl: &[&str],
    probe: Probe,
) -> Option<String> {
    let (sql, col) = match probe {
        Probe::Col(c) => (
            if route == Route::Copy {
                format!("COPY @T@ ({c}) TO STDOUT")
            } else {
                format!("SELECT {c} FROM @T@")
            },
            Some(c),
        ),
        Probe::Sql(q) => (q.to_string(), None),
    };
    let sql = fill(&sql, table);
    if col.is_none() && route != Route::Simple {
        return None;
    }
    let mut owner = owner_for(tenant);
    let mut subject = subject_for(tenant);
    let mut t = core.new_session_transaction();
    step(core, tenant, &mut owner, &mut t, "BEGIN");
    // DDL の前の Parse が失敗する形（権限の無い列など）はその応答を観測値にする。
    let mut pre: Option<Arc<PreparedSql>> = None;
    let mut parse_failed: Option<String> = None;
    if route == Route::ExtBefore {
        match core.parse_sql_prepared_with_declared_in_txn(&subject, &t, &sql, &[]) {
            Ok(p) => pre = Some(Arc::new(p)),
            Err(e) => parse_failed = Some(format!("{}: {e}", e.wire_code())),
        }
    }
    for d in ddl {
        step(core, tenant, &mut owner, &mut t, &fill(d, table));
    }
    let out = match (parse_failed, route) {
        (Some(failed), _) => failed,
        (None, Route::Simple) => tag(&tx(core, tenant, &mut subject, &mut t, &sql)),
        (None, Route::ExtAfter) => ext_tag(core, tenant, &mut subject, &mut t, None, &sql, false),
        (None, Route::ExtBefore) => ext_tag(core, tenant, &mut subject, &mut t, pre, &sql, false),
        (None, Route::Describe) => ext_tag(core, tenant, &mut subject, &mut t, None, &sql, true),
        (None, Route::Copy) => copy_in(core, tenant, &mut subject, &mut t, &sql),
    };
    let _ = tx(core, tenant, &mut owner, &mut t, "ROLLBACK");
    Some(out)
}

fn step<'a>(
    core: &'a EngineCore,
    tenant: &str,
    who: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) {
    tx(core, tenant, who, t, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// 拡張クエリの Parse → Bind → Describe → Execute。`describe_only` は Describe の結果（列数）で止める。
fn ext_tag<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    pre: Option<Arc<PreparedSql>>,
    sql: &str,
    describe_only: bool,
) -> String {
    let r = (|| {
        let prepared = match pre {
            Some(p) => p,
            None => Arc::new(core.parse_sql_prepared_with_declared_in_txn(session, t, sql, &[])?),
        };
        let refreshed = core.refresh_prepared_in_txn(session, t, &prepared)?;
        let parsed = core.bind_refreshed_in_txn(session, t, &refreshed, &[])?;
        let meta = core.describe_parsed_in_txn(session, t, &parsed)?;
        if describe_only {
            return Ok(format!("ok describe {}", meta.map_or(0, |m| m.len())));
        }
        let o: SqlOutcome =
            core.execute_prepared_in_txn(&ctx(tenant), session, t, &refreshed, &parsed)?;
        Ok::<String, engine::sql::allowlist::SqlSurfaceError>(tag(&Ok(o)))
    })();
    match r {
        Ok(s) => s,
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// 基準と一致するか、固定文言の `0A000` で閉じていること。基準が成功でないのに成功を返す形（旧列の ACL が新しい列に効く fail-open）は
/// どちらにも当たらず失敗する。
///
/// DDL の前に Parse した文（`ExtBefore`）だけは、Bind の再解決が ACL の再検査より先に走る。旧付与で通った Parse の結果は使われず、
/// 列の型が変わると固定文言の `0A000`（`CACHED_PLAN`）、列が無くなると文自身が書いた列名の `42703` で拒否される（成功は返さない）。
fn assert_matches_or_closed(ctx: &str, oracle: &str, stacked: &str) {
    let before_ddl = ctx.contains("ExtBefore")
        && (stacked == CACHED_PLAN || stacked.starts_with("42703: column does not exist: "));
    assert!(
        stacked == oracle
            || [CLOSED, CLOSED_GUARDED, CLOSED_SCHEMA].contains(&stacked)
            || before_ddl,
        "{ctx}: oracle={oracle} stacked={stacked}"
    );
}

/// 全入口・全 DDL 列・全 probe で、DDL を積んだ Tx の `rb` の応答が基準の世界と一致するか固定文言の `0A000` になる。
#[test]
fn every_route_matches_the_committed_world_or_is_closed() {
    for (name, ddl) in SCENARIOS {
        let w = World::new(name, ddl, false);
        for route in ROUTES {
            for probe in PROBES {
                let Some(oracle) = observe(&w.oracle, "alice", route, &[], *probe) else {
                    continue;
                };
                let stacked = observe(&w.stacked, "alice", route, ddl, *probe).expect("same shape");
                assert_matches_or_closed(&format!("{name} {route:?}"), &oracle, &stacked);
            }
        }
    }
}

/// 絶対値の固定（P0）。旧列 `a` の付与は、DROP した後に同名で取り直した列にも改名後の列にも効かない。
/// 簡易クエリ・`COPY`・拡張クエリ・Describe は基準と同じ `42501`。DDL の前に Parse した文も同じ。
#[test]
fn old_column_grant_never_reaches_a_re_added_column() {
    for (name, ddl) in [
        ("drop_add", vec![DROP, ADD]),
        (
            "drop_add_multiple",
            vec!["ALTER TABLE @T@ DROP COLUMN a, ADD COLUMN a INTEGER DEFAULT 7"],
        ),
        ("drop_add_drop_add", vec![DROP, ADD, DROP, ADD]),
    ] {
        let w = World::new(&format!("abs-{name}"), &ddl, false);
        for (route, want) in [
            (Route::Simple, DENIED),
            (Route::Copy, DENIED),
            (Route::ExtAfter, DENIED),
            (Route::ExtBefore, DENIED),
            (Route::Describe, DENIED),
        ] {
            let got = observe(&w.stacked, "alice", route, &ddl, Probe::Col("a")).expect("col");
            assert_eq!(got, want, "{name} {route:?}");
        }
        for sql in [
            "UPDATE @T@ SET a = 1 WHERE id = 1",
            "INSERT INTO @T@ (id, a) VALUES (9, 3)",
            "SELECT * FROM @T@",
            "SELECT id FROM @T@ WHERE a = 7",
        ] {
            let got = observe(&w.stacked, "alice", Route::Simple, &ddl, Probe::Sql(sql));
            assert_eq!(got.as_deref(), Some(DENIED), "{name} {sql}");
        }
    }
}

/// 同じ Tx の所有者による `GRANT`・`REVOKE` と同居しても、旧付与は新しい列に効かず、新しい付与は効く。基準は同じ列を autocommit で流した世界。
#[test]
fn grants_in_the_same_txn_follow_the_new_column() {
    let cases: &[(&str, &[&str])] = &[
        (
            "grant_after_add",
            &[DROP, ADD, "GRANT SELECT (a) ON @T@ TO rb"],
        ),
        (
            "revoke_then_drop_add",
            &["REVOKE SELECT (a) ON @T@ FROM rb", DROP, ADD],
        ),
        (
            "grant_before_drop_add",
            &["GRANT SELECT (v) ON @T@ TO rb", DROP, ADD],
        ),
    ];
    for (name, ddl) in cases {
        // 基準は DDL を autocommit で確定させる。`GRANT`・`REVOKE` は運用者権限つきのロールが流す。
        let w = World::new(&format!("grants-{name}"), &[], false);
        let mut own = owner_for("alice");
        for d in *ddl {
            auto(&w.oracle, "alice", &mut own, &fill(d, "t"));
        }
        for route in [Route::Simple, Route::Copy, Route::ExtAfter, Route::Describe] {
            for probe in [Probe::Col("a"), Probe::Col("v")] {
                let oracle = observe(&w.oracle, "alice", route, &[], probe).expect("col");
                let stacked = observe(&w.stacked, "alice", route, ddl, probe).expect("col");
                // 権限の DDL と同居した Tx の拡張クエリは、確定済みカタログを読む既存の経路で拒否側へ倒れうる（`42501`）。成功を返さなければよい。
                let denied_ext =
                    route != Route::Simple && route != Route::Copy && stacked.starts_with("42501");
                if !denied_ext {
                    assert_matches_or_closed(&format!("{name} {route:?}"), &oracle, &stacked);
                }
            }
        }
    }
}

/// `ROLLBACK TO` が DROP の前・DROP と ADD の間・ADD の後のどこへ戻っても、`rb` の応答は戻った先の状態の基準の世界と一致する
/// （DDL の印も write txn の ACL も一緒に戻る）。
#[test]
fn rollback_to_restores_the_acl_source_at_each_position() {
    // 戻る位置ごとの基準の DDL（DROP の前・DROP と ADD の間・ADD の後）。
    let positions: [(&str, &[&str]); 3] = [
        ("before_drop", &[]),
        ("between", &[DROP]),
        ("after_add", &[DROP, ADD]),
    ];
    for (pos, (name, committed)) in positions.iter().enumerate() {
        let w = World::new(&format!("sp-{name}"), committed, false);
        for probe in [Probe::Col("a"), Probe::Col("v")] {
            for probe_first in [false, true] {
                let core = &w.stacked;
                let mut owner = owner_for("alice");
                let mut subject = subject_for("alice");
                let mut t = core.new_session_transaction();
                step(core, "alice", &mut owner, &mut t, "BEGIN");
                step(core, "alice", &mut owner, &mut t, "SAVEPOINT p0");
                step(core, "alice", &mut owner, &mut t, &fill(DROP, "t"));
                step(core, "alice", &mut owner, &mut t, "SAVEPOINT p1");
                step(core, "alice", &mut owner, &mut t, &fill(ADD, "t"));
                step(core, "alice", &mut owner, &mut t, "SAVEPOINT p2");
                if probe_first {
                    // 戻る前に一度読む（失敗した文で Tx が `Failed` になっても `ROLLBACK TO` で復帰できる）。
                    let Probe::Col(c) = probe else { unreachable!() };
                    let _ = tx(
                        core,
                        "alice",
                        &mut subject,
                        &mut t,
                        &format!("SELECT {c} FROM t"),
                    );
                }
                step(
                    core,
                    "alice",
                    &mut owner,
                    &mut t,
                    &format!("ROLLBACK TO p{pos}"),
                );
                let Probe::Col(c) = probe else { unreachable!() };
                let got = tag(&tx(
                    core,
                    "alice",
                    &mut subject,
                    &mut t,
                    &format!("SELECT {c} FROM t"),
                ));
                let _ = tx(core, "alice", &mut owner, &mut t, "ROLLBACK");
                let want = observe(&w.oracle, "alice", Route::Simple, &[], probe).expect("col");
                assert_eq!(got, want, "{name} {c} probe_first={probe_first}");
            }
        }
    }
}

/// 3 テナント（alice・bob・carol）。他テナントが同名のロール・列の付与つきの自分の表（列 `a` は DROP しない）を持つ世界でも、alice の応答は
/// alice だけの世界と完全に一致する。alice の Tx が確定・巻き戻しのどちらでも、bob・carol の観測は変わらない。
#[test]
fn other_tenants_neither_change_the_response_nor_are_changed() {
    let ddl = [DROP, ADD];
    let alone = World::new("tenants-alone", &ddl, false);
    let shared = World::new("tenants-shared", &ddl, true);
    for route in ROUTES {
        for probe in PROBES {
            let a = observe(&alone.stacked, "alice", route, &ddl, *probe);
            let b = observe(&shared.stacked, "alice", route, &ddl, *probe);
            assert_eq!(a, b, "{route:?}");
        }
    }
    // bob・carol の `rb` が自分の表を読む観測（alice の Tx の前後で同じ）。
    let observe_others = |core: &EngineCore| {
        ["bob", "carol"]
            .iter()
            .flat_map(|tn| {
                ["a", "v"].into_iter().map(move |c| {
                    let mut who = subject_for(tn);
                    let mut t = core.new_session_transaction();
                    step(core, tn, &mut owner_for(tn), &mut t, "BEGIN");
                    let r = tag(&tx(
                        core,
                        tn,
                        &mut who,
                        &mut t,
                        &format!("SELECT {c} FROM {tn}_t"),
                    ));
                    let _ = tx(core, tn, &mut owner_for(tn), &mut t, "ROLLBACK");
                    r
                })
            })
            .collect::<Vec<_>>()
    };
    let before = observe_others(&shared.stacked);
    // 他テナントの `rb` は自分の行だけを読める（alice の行・値は見えない）。
    assert_eq!(before[0], "ok SELECT 1 [21]", "{before:?}");
    assert_eq!(before[2], "ok SELECT 1 [31]", "{before:?}");
    assert!(before[1].starts_with("42501"), "{before:?}");
    // alice の Tx が巻き戻されても、他テナントの観測は変わらない。
    let mut owner = owner_for("alice");
    let mut t = shared.stacked.new_session_transaction();
    step(&shared.stacked, "alice", &mut owner, &mut t, "BEGIN");
    for d in ddl {
        step(&shared.stacked, "alice", &mut owner, &mut t, &fill(d, "t"));
    }
    step(&shared.stacked, "alice", &mut owner, &mut t, "ROLLBACK");
    assert_eq!(observe_others(&shared.stacked), before);
    // alice が DDL を確定させても、他テナントの表・付与は変わらず、DDL を autocommit で流した世界と一致する。
    let mut t = shared.stacked.new_session_transaction();
    step(&shared.stacked, "alice", &mut owner, &mut t, "BEGIN");
    for d in ddl {
        step(&shared.stacked, "alice", &mut owner, &mut t, &fill(d, "t"));
    }
    step(&shared.stacked, "alice", &mut owner, &mut t, "COMMIT");
    assert_eq!(observe_others(&shared.stacked), before);
    assert_eq!(observe_others(&shared.oracle), before);
    for core in [&shared.stacked, &shared.oracle] {
        let committed = observe(core, "alice", Route::Simple, &[], Probe::Col("a"));
        assert_eq!(committed.as_deref(), Some(DENIED));
    }
}

/// SCHEMA 配下の表（`s.t`）。全入口・全 DDL 列で、DROP した列の旧付与が同名で取り直した列にも効かない
/// （基準と一致するか、固定文言の `0A000` で閉じる）。
// tracked: #4355
#[test]
fn schema_scoped_table_matches_the_committed_world_or_is_closed() {
    let setup = [
        "CREATE ROLE ra",
        "CREATE ROLE rb",
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id INTEGER PRIMARY KEY, a INTEGER, v INTEGER)",
        "INSERT INTO s.t (id, a, v) VALUES (1, 10, 100)",
        "GRANT USAGE ON SCHEMA s TO rb",
        "GRANT SELECT (a), UPDATE (a), INSERT (a) ON s.t TO rb",
    ];
    for (name, ddl) in SCENARIOS {
        let (oracle, _g1) = new_core(&format!("sql4208-schema-{name}-o"));
        let (stacked, _g2) = new_core(&format!("sql4208-schema-{name}-s"));
        for core in [&oracle, &stacked] {
            let mut s = ddl_session_for("alice");
            let mut own = owner_for("alice");
            for q in setup {
                let who = if q.starts_with("GRANT") {
                    &mut own
                } else {
                    &mut s
                };
                auto(core, "alice", who, q);
            }
        }
        let mut own = owner_for("alice");
        for d in *ddl {
            auto(&oracle, "alice", &mut own, &fill(d, "s.t"));
        }
        for route in ROUTES {
            for probe in PROBES {
                let o = observe_on(&oracle, "alice", "s.t", route, &[], *probe);
                let Some(o) = o else { continue };
                let st = observe_on(&stacked, "alice", "s.t", route, ddl, *probe).expect("shape");
                assert_matches_or_closed(&format!("schema {name} {route:?}"), &o, &st);
            }
        }
    }
}

/// 単一セッションの経路。運用者が `SET ROLE rb` で ACL の対象になり、同じセッションで DDL と後続文を流す。運用者権限は
/// `SET ROLE` の間は外れる（Issue #4676）ので、旧付与が作り直した列に効きうるのは、DDL を積んでから切り替える形か、
/// 切り替えた後に一度戻って DDL を積む形だけ。どちらも、旧付与で成功しないことを固定する。
#[test]
fn single_session_with_set_role_never_applies_the_old_grant() {
    /// 1 セッションの明示 Tx。最後の 1 本より前は必ず通り、最後の 1 本の応答を返す。
    fn run(core: &EngineCore, extended: bool, steps: &[String]) -> String {
        let mut s = owner_for("alice");
        let mut t = core.new_session_transaction();
        let (last, head) = steps.split_last().expect("non-empty");
        for q in head {
            step(core, "alice", &mut s, &mut t, q);
        }
        let out = if extended {
            ext_tag(core, "alice", &mut s, &mut t, None, last, false)
        } else {
            tag(&tx(core, "alice", &mut s, &mut t, last))
        };
        let _ = tx(core, "alice", &mut s, &mut t, "ROLLBACK");
        out
    }
    let own = |q: &str| q.to_string();
    for (name, ddl) in SCENARIOS {
        let w = World::new(&format!("setrole-{name}"), ddl, false);
        let ddl: Vec<String> = ddl.iter().map(|d| fill(d, "t")).collect();
        for extended in [false, true] {
            // 切り替えた後は DDL を積めない。
            let steps = vec![own("SET ROLE rb"), own("BEGIN"), ddl[0].clone()];
            assert_eq!(
                run(&w.stacked, extended, &steps),
                "42501: permission denied",
                "{name} ext={extended}"
            );
        }
        for sql in [
            "SELECT a FROM t",
            "SELECT v FROM t",
            "SELECT * FROM t",
            "UPDATE t SET a = 1 WHERE id = 1",
            "INSERT INTO t (id, a) VALUES (9, 3)",
        ] {
            // 切り替えた後に戻って DDL を積み、切り替えた時点の SAVEPOINT へ戻る。DDL も取り消されているので、応答は
            // DDL の無い世界の `rb` と同じ（または固定文言で閉じる）。
            for (extended, route) in [(false, Route::Simple), (true, Route::ExtAfter)] {
                let mut steps = vec![
                    own("BEGIN"),
                    own("SET ROLE rb"),
                    own("SAVEPOINT a"),
                    own("RESET ROLE"),
                ];
                steps.extend(ddl.iter().cloned());
                steps.extend([own("ROLLBACK TO a"), own(sql)]);
                let got = run(&w.stacked, extended, &steps);
                let mut rb = subject_for("alice");
                let mut t = w.stacked.new_session_transaction();
                step(&w.stacked, "alice", &mut rb, &mut t, "BEGIN");
                let want = match route {
                    Route::Simple => tag(&tx(&w.stacked, "alice", &mut rb, &mut t, sql)),
                    _ => ext_tag(&w.stacked, "alice", &mut rb, &mut t, None, sql, false),
                };
                let _ = tx(&w.stacked, "alice", &mut rb, &mut t, "ROLLBACK");
                assert_matches_or_closed(&format!("{name} {route:?} undone {sql}"), &want, &got);
            }
            // DDL を積んだ後に切り替える形（Issue #4354）。旧付与は効かず、DDL を先に確定させた世界の `rb` と同じ
            // 応答になる（または固定文言で閉じる）。
            for (extended, route) in [(false, Route::Simple), (true, Route::ExtAfter)] {
                let mut steps = vec![own("BEGIN")];
                steps.extend(ddl.iter().cloned());
                steps.extend([own("SET ROLE rb"), own(sql)]);
                let got = run(&w.stacked, extended, &steps);
                let mut rb = subject_for("alice");
                let mut t = w.oracle.new_session_transaction();
                step(&w.oracle, "alice", &mut rb, &mut t, "BEGIN");
                let want = match route {
                    Route::Simple => tag(&tx(&w.oracle, "alice", &mut rb, &mut t, sql)),
                    _ => ext_tag(&w.oracle, "alice", &mut rb, &mut t, None, sql, false),
                };
                let _ = tx(&w.oracle, "alice", &mut rb, &mut t, "ROLLBACK");
                assert_matches_or_closed(&format!("{name} {route:?} switched {sql}"), &want, &got);
            }
            // 暗黙 Tx で DDL・切り替え・後続文を並べた形。基準は DDL を確定させた世界の `rb`。
            let mut all = ddl.clone();
            all.extend([own("SET ROLE rb"), own(sql)]);
            let refs: Vec<&str> = all.iter().map(String::as_str).collect();
            let mut s = owner_for("alice");
            let mut t = w.stacked.new_session_transaction();
            w.stacked
                .begin_implicit_transaction_for(&mut t, &s, &refs)
                .expect("begin implicit");
            let mut got = String::new();
            for q in &refs {
                let r = tx(&w.stacked, "alice", &mut s, &mut t, q);
                got = tag(&r);
                if r.is_err() {
                    break;
                }
            }
            t.abort_implicit();
            let mut rb = subject_for("alice");
            let mut t = w.oracle.new_session_transaction();
            step(&w.oracle, "alice", &mut rb, &mut t, "BEGIN");
            let want = tag(&tx(&w.oracle, "alice", &mut rb, &mut t, sql));
            let _ = tx(&w.oracle, "alice", &mut rb, &mut t, "ROLLBACK");
            assert_matches_or_closed(&format!("{name} implicit {sql}"), &want, &got);
        }
    }
}

/// 関数 DDL と同居した `DROP COLUMN` の後は、同名の列の `ADD COLUMN` も `rb` の読み取りも、DDL を先に確定させた世界と
/// 結果が一致する（ACL は write txn を読むため、旧付与が新しい列に効かない。Issue #4350）。
#[test]
fn function_ddl_with_drop_column_matches_the_committed_world() {
    let ddl = [
        "CREATE FUNCTION one() RETURNS BIGINT LANGUAGE sql AS $$ SELECT 1 $$",
        "ALTER TABLE t DROP COLUMN a",
    ];
    // 1 本目の Tx: 同名の列の再追加（DDL）。2 本目の Tx: `rb` の読み取り（失敗で Tx が中断するため分ける）。
    for (n, follow) in [fill(ADD, "t"), "SELECT a FROM t".to_string()]
        .into_iter()
        .enumerate()
    {
        let w = World::new(&format!("fn-drop-add-{n}"), &[], false);
        let mut owner = owner_for("alice");
        let mut subject = subject_for("alice");
        let core = &w.stacked;
        let mut t = core.new_session_transaction();
        step(core, "alice", &mut owner, &mut t, "BEGIN");
        for d in ddl {
            step(core, "alice", &mut owner, &mut t, d);
        }
        let reads = follow.starts_with("SELECT");
        let who = if reads { &mut subject } else { &mut owner };
        let got = tag(&tx(core, "alice", who, &mut t, &follow));
        // DDL を確定させた世界（オラクル）で同じ後続文を流す。
        let mut oowner = owner_for("alice");
        let mut ot = w.oracle.new_session_transaction();
        step(&w.oracle, "alice", &mut oowner, &mut ot, "BEGIN");
        for d in ddl {
            step(&w.oracle, "alice", &mut oowner, &mut ot, d);
        }
        step(&w.oracle, "alice", &mut oowner, &mut ot, "COMMIT");
        let mut ot = w.oracle.new_session_transaction();
        let owho = if reads { &mut subject } else { &mut oowner };
        let want = tag(&tx(&w.oracle, "alice", owho, &mut ot, &follow));
        if reads {
            assert!(got.starts_with("42501"), "{follow}: {got}");
        }
        assert_eq!(got, want, "{follow}");
        let _ = tx(core, "alice", &mut owner, &mut t, "ROLLBACK");
    }
}
