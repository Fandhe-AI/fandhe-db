//! matview の実体化に実行者のセッション設定（`row_security`・文の期限・`TimeZone`）が効く範囲の固定
//! （TABLE-42・RLS-13 のポインタ。Issue #3753、親: #3632。記録: `docs/design/matview-materialization-boundary.md`）。
//!
//! autocommit の CREATE・REFRESH について、実行者の設定を変えた世界の間で、実行者・他テナントの実体と
//! SQLSTATE を比べ、観測のとおりに固定する。実行者と注入集合の並びも入れ替える。文の期限は engine 単体では
//! `SET statement_timeout` が結線されないため、確認点の発火（`install_fire_after_checks_counting_immediate`）で
//! 模す。他テナントの行・評価の成否が実行者の応答へ現れないこと（P0）も assert する。本番コードは変えない。

use std::time::Duration;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::{EngineCore, MaterializationJobLimits};
use engine::interrupt::install_fire_after_checks_counting_immediate;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use crate::matview_jobs::drain_materialization_jobs;
use crate::temp_db::{unique_db_path, CleanupGuard};

const MV_ALL: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";
/// TZ の無いリテラルを使う本文。束縛が TimeZone に依存する（各テナントは 00:00Z と 01:00Z の 2 行）。
const MV_TS: &str =
    "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs WHERE ts >= '2026-01-01 00:30:00'";
const REFRESH: &str = "REFRESH MATERIALIZED VIEW mv";
const TOKYO: &str = "SET TimeZone = 'Asia/Tokyo'";
const RS_OFF: &str = "SET row_security = off";
const ORDERS: [[&str; 3]; 2] = [["alice", "bob", "carol"], ["carol", "bob", "alice"]];
const NOMV: &str = "err 42P01 undefined table: mv";
const UTC_ROWS: &str = "alice=ok [\"alice-1\"] | bob=ok [\"bob-1\"] | carol=ok [\"carol-1\"]";
/// 基表へ 1 行（02:00Z）足した後に UTC で評価した実体。
const UTC_ROWS_NEW: &str = "alice=ok [\"alice-1\", \"alice-2\"] | bob=ok [\"bob-1\", \"bob-2\"] | carol=ok [\"carol-1\", \"carol-2\"]";

fn ctx(t: &str) -> PolicyContext {
    PolicyContext::with_visibilities(t, [Visibility::Public, Visibility::Private]).expect("tenant")
}

/// 3 テナントが各 2 行（`body` = `<tenant>-<k>`、`ts` = 2026-01-01 00:00Z・01:00Z）を持つ基表と core。
fn build(label: &str, order: &[&str]) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open");
    storage
        .create_table(&TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("body", ColumnType::Text, false),
                ColumnDef::new("ts", ColumnType::TimestampTz, false),
            ],
        ))
        .expect("create table");
    for (i, t) in ["alice", "bob", "carol"].iter().enumerate() {
        for k in 0..2u64 {
            let id = (i as u64) * 100 + k + 1;
            engine::tenant::insert_typed_row(
                &storage,
                "docs",
                &ctx(t),
                id,
                Visibility::Private,
                &[
                    Value::Vector(vec![id as f32, 0.0]),
                    Value::Text(format!("{t}-{k}")),
                    Value::TimestampTz(1_767_225_600_000_000 + (k as i64) * 3_600_000_000),
                ],
                &OperationId::parse(&format!("seed-{id}")).expect("op"),
            )
            .expect("seed");
        }
    }
    let limits =
        MaterializationJobLimits::new(usize::MAX, Duration::from_secs(60), 0, Duration::ZERO)
            .expect("limits");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(order.iter().map(|t| ctx(t)).collect())
        .with_materialization_job_limits(limits);
    (core, guard)
}

/// `bob_rls` なら bob だけが `docs` で RLS を有効にし、`body = 'bob-0'` のポリシーを持つ。
fn world(order: &[&str], bob_rls: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = build("t3753", order);
    if bob_rls {
        let mut s = SessionState::default();
        s.allow_ddl();
        for sql in [
            "ALTER TABLE docs ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY p ON docs AS PERMISSIVE FOR ALL USING (body = 'bob-0')",
        ] {
            let o = run_in(&core, "bob", &mut s, sql);
            assert!(o.starts_with("ok"), "{sql}: {o}");
        }
    }
    (core, g)
}

fn run_in(core: &EngineCore, t: &str, s: &mut SessionState, sql: &str) -> String {
    match core.execute_sql_in_session(&ctx(t), s, sql) {
        Ok(o) => format!("ok {o:?}"),
        Err(e) => format!("err {} {e} / {e:?}", e.wire_code()),
    }
}

/// 実行者のセッションに `sets` を適用して `sql` を実行し、応答の要点（成否・SQLSTATE・文言）を返す。
/// `fired` なら `sql` だけを確認点の初回で期限切れにする。
fn exec_with(core: &EngineCore, who: &str, sets: &[&str], sql: &str, fired: bool) -> String {
    let mut s = SessionState::default();
    s.allow_ddl();
    for x in sets {
        let o = run_in(core, who, &mut s, x);
        assert!(o.starts_with("ok"), "{x}: {o}");
    }
    let _g = fired.then(|| install_fire_after_checks_counting_immediate(0));
    run_in(core, who, &mut s, sql)
        .split(" / ")
        .next()
        .unwrap_or("")
        .to_string()
}

fn exec(core: &EngineCore, who: &str, sets: &[&str], sql: &str) -> String {
    exec_with(core, who, sets, sql, false)
}

/// 全員の基表へ 1 行ずつ足す（`ts` = 02:00Z。RLS 有りの bob は自分のポリシーを通る `bob-0` を足す）。
/// REFRESH 後に他テナントの実体が新しい行へ切り替わったかで、ジョブの正常完走まで観測できる。
fn add_rows(core: &EngineCore, bob_rls: bool) {
    for (i, t) in ["alice", "bob", "carol"].iter().enumerate() {
        let body = if bob_rls && *t == "bob" {
            "bob-0".to_string()
        } else {
            format!("{t}-2")
        };
        let id = 900 + i;
        let sql = format!(
            "INSERT INTO docs (id, embedding, body, ts) VALUES ({id}, '[1,2]', '{body}', '2026-01-01 02:00:00+00') USING OPERATION_ID 'add-{id}'"
        );
        let mut s = SessionState::default();
        let o = run_in(core, t, &mut s, &sql);
        assert!(o.starts_with("ok"), "{sql}: {o}");
    }
}

/// 読み手は毎回既定のセッションで読む。`body` の一覧か、エラーの要点を返す。
fn bodies(core: &EngineCore, t: &str) -> String {
    let mut s = SessionState::default();
    let out = run_in(core, t, &mut s, "SELECT body FROM mv ORDER BY body");
    match out.find("rows: [") {
        Some(i) => {
            let v: Vec<&str> = out[i..]
                .split("Text(\"")
                .skip(1)
                .filter_map(|p| p.split('"').next())
                .collect();
            format!("ok {v:?}")
        }
        None => out.split(" / ").next().unwrap_or("").to_string(),
    }
}

fn reads(core: &EngineCore) -> String {
    ["alice", "bob", "carol"]
        .iter()
        .map(|t| format!("{t}={}", bodies(core, t)))
        .collect::<Vec<_>>()
        .join(" | ")
}

/// ジョブを流しきる。`fired` なら流しきる間、このスレッドを期限切れにする。
fn drain(core: &EngineCore, fired: bool) {
    let _g = fired.then(|| install_fire_after_checks_counting_immediate(0));
    drain_materialization_jobs(core);
}

/// 注入集合の並びを替えた世界の観測が一致することを確かめ、1 つに畳む。
fn same_across_orders(f: impl Fn(&[&str]) -> String) -> String {
    let a = f(&ORDERS[0]);
    assert_eq!(a, f(&ORDERS[1]), "injection order changes the observation");
    a
}

fn no_foreign_names(who: &str, text: &str) {
    for t in ["alice", "bob", "carol"].iter().filter(|t| **t != who) {
        assert!(!text.contains(t), "{who} observed {t}: {text}");
    }
}

/// CREATE の観測（実行者の応答・流す前の全員の読み・流した後の全員の読み）。
fn create_obs(order: &[&str], rls: bool, who: &str, sets: &[&str], sql: &str) -> String {
    let (core, _g) = world(order, rls);
    let r = exec(&core, who, sets, sql);
    let pre = reads(&core);
    drain(&core, false);
    format!("{r}\npre {pre}\npost {}", reads(&core))
}

/// 全員の実体が旧実体（`ALL`: RLS 有りの bob だけ 1 行）の状態から `who` が REFRESH した観測。
fn refresh_rs_obs(order: &[&str], who: &str, sets: &[&str]) -> String {
    let (core, _g) = world(order, true);
    assert!(exec(&core, "alice", &[], MV_ALL).starts_with("ok"));
    drain(&core, false);
    let before = reads(&core);
    add_rows(&core, true);
    let r = exec(&core, who, sets, REFRESH);
    let pre = reads(&core);
    drain(&core, false);
    format!("{before}\n{r}\n{pre}\n{}", reads(&core))
}

/// UTC の実行者が作った実体（`UTC_ROWS`）に対する REFRESH の観測。
fn refresh_tz_obs(
    order: &[&str],
    who: &str,
    sets: &[&str],
    fired: bool,
    drain_fired: bool,
) -> String {
    let (core, _g) = world(order, false);
    assert!(exec(&core, "alice", &[], MV_TS).starts_with("ok"));
    drain(&core, false);
    add_rows(&core, false);
    let r = exec_with(&core, who, sets, REFRESH, fired);
    let pre = reads(&core);
    drain(&core, drain_fired);
    format!(
        "{}\npre {pre}\npost {}",
        r.split(' ').take(2).collect::<Vec<_>>().join(" "),
        reads(&core)
    )
}

#[test]
fn row_security_off_of_the_executor_does_not_reach_other_tenants_in_create() {
    for who in ["alice", "carol"] {
        let on = same_across_orders(|o| create_obs(o, true, who, &[], MV_ALL));
        let off = same_across_orders(|o| create_obs(o, true, who, &[RS_OFF], MV_ALL));
        assert_eq!(
            on, off,
            "{who}: executor row_security leaked into the outcome"
        );
        let l: Vec<&str> = on.lines().collect();
        assert!(l[0].starts_with("ok CreateMaterializedView"), "{on}");
        assert!(l[0].contains("own_rows: Some(2)"), "{on}");
        // bob は自分のポリシーで絞られた行だけを、流した後に読む。流す前は 55000。
        assert!(
            l[1].contains("bob=err 55000 materialized view has not been populated"),
            "{on}"
        );
        assert!(l[2].contains("bob=ok [\"bob-0\"] "), "{on}");
        no_foreign_names(who, l[0]);
    }
}

#[test]
fn row_security_off_of_the_executor_only_rejects_its_own_rls_table_in_create() {
    let on = same_across_orders(|o| create_obs(o, true, "bob", &[], MV_ALL));
    assert!(on.starts_with("ok CreateMaterializedView"), "{on}");
    assert!(on.contains("own_rows: Some(1)"), "{on}");
    assert!(on.contains("post alice=ok [\"alice-0\", \"alice-1\"] | bob=ok [\"bob-0\"] | carol=ok [\"carol-0\", \"carol-1\"]"), "{on}");
    // 自分の RLS 表を off で実体化する文は 42501 で拒否され、定義も印も残らない。
    let off = same_across_orders(|o| create_obs(o, true, "bob", &[RS_OFF], MV_ALL));
    let want = format!(
        "err 42501 query would be affected by row-level security policy for table \"docs\"\npre alice={NOMV} | bob={NOMV} | carol={NOMV}\npost alice={NOMV} | bob={NOMV} | carol={NOMV}"
    );
    assert_eq!(off, want);
    // bob の RLS が無ければ off でも通り、RLS 有効の世界と同じ形で全員の実体ができる。
    let none_off = same_across_orders(|o| create_obs(o, false, "bob", &[RS_OFF], MV_ALL));
    let none_on = same_across_orders(|o| create_obs(o, false, "bob", &[], MV_ALL));
    assert_eq!(none_off, none_on);
    assert!(none_off.contains("own_rows: Some(2)"), "{none_off}");
}

#[test]
fn other_tenants_rls_does_not_show_in_the_executors_response() {
    for who in ["alice", "carol"] {
        let with = same_across_orders(|o| create_obs(o, true, who, &[RS_OFF], MV_ALL));
        let without = same_across_orders(|o| create_obs(o, false, who, &[RS_OFF], MV_ALL));
        assert_eq!(
            with.lines().next(),
            without.lines().next(),
            "{who}: other tenant's RLS changes the executor's response"
        );
        assert!(
            without.contains("bob=ok [\"bob-0\", \"bob-1\"]"),
            "{without}"
        );
    }
}

#[test]
fn row_security_off_of_the_executor_in_refresh_keeps_other_tenants_entities() {
    for who in ["alice", "carol"] {
        let on = same_across_orders(|o| refresh_rs_obs(o, who, &[]));
        let off = same_across_orders(|o| refresh_rs_obs(o, who, &[RS_OFF]));
        assert_eq!(on, off, "{who}");
        let l: Vec<&str> = on.lines().collect();
        assert!(l[1].starts_with("ok RefreshMaterializedView"), "{on}");
        assert!(l[0].contains("bob=ok [\"bob-0\"] "), "{on}");
        // 流す前は旧実体のまま。流した後は、基表へ足した行を含む実体へ他テナントも切り替わる
        // （ジョブが失敗して旧実体が残る場合を検出する。bob は自分のポリシーで絞られた行）。
        // 実行者の実体だけは文の中で更新済み。他テナントの実体は旧実体のまま。
        for x in ["alice", "bob", "carol"].iter().filter(|x| **x != who) {
            let old = l[0].split(" | ").find(|p| p.starts_with(x)).unwrap_or("");
            assert!(l[2].contains(old), "{x}: {on}");
        }
        assert!(
            l[3].contains("alice=ok [\"alice-0\", \"alice-1\", \"alice-2\"]")
                && l[3].contains("bob=ok [\"bob-0\", \"bob-0\"]")
                && l[3].contains("carol=ok [\"carol-0\", \"carol-1\", \"carol-2\"]"),
            "{on}"
        );
        no_foreign_names(who, l[1]);
    }
    // 自分の RLS 表を off で更新する文は 42501 で、全員の実体は旧実体のまま。
    let off = same_across_orders(|o| refresh_rs_obs(o, "bob", &[RS_OFF]));
    let l: Vec<&str> = off.lines().collect();
    assert!(l[1].starts_with("err 42501 "), "{off}");
    assert_eq!(l[0], l[2], "{off}");
    assert_eq!(l[0], l[3], "{off}");
}

#[test]
fn time_zone_of_the_executor_reaches_only_its_own_context_in_create() {
    let utc = same_across_orders(|o| create_obs(o, false, "alice", &[], MV_TS));
    assert!(utc.contains("own_rows: Some(1)"), "{utc}");
    assert!(utc.ends_with(&format!("post {UTC_ROWS}")), "{utc}");
    let tokyo = same_across_orders(|o| create_obs(o, false, "alice", &[TOKYO], MV_TS));
    assert!(tokyo.contains("own_rows: Some(2)"), "{tokyo}");
    assert!(
        tokyo.contains("pre alice=ok [\"alice-0\", \"alice-1\"] | bob=err 55000"),
        "{tokyo}"
    );
    // 実行者の文脈だけが Tokyo で評価され、他文脈（ジョブ）は UTC のまま評価される。
    assert!(
        tokyo.ends_with("post alice=ok [\"alice-0\", \"alice-1\"] | bob=ok [\"bob-1\"] | carol=ok [\"carol-1\"]"),
        "{tokyo}"
    );
    for who in ["bob", "carol"] {
        let t = same_across_orders(|o| create_obs(o, false, who, &[TOKYO], MV_TS));
        no_foreign_names(who, t.lines().next().unwrap_or(""));
        for x in ["alice", "bob", "carol"] {
            let want = if x == who {
                format!("{x}=ok [\"{x}-0\", \"{x}-1\"]")
            } else {
                format!("{x}=ok [\"{x}-1\"]")
            };
            assert!(t.lines().last().unwrap_or("").contains(&want), "{t}");
        }
    }
}

#[test]
fn time_zone_of_the_executor_in_refresh_changes_only_its_own_entity() {
    for who in ["alice", "carol"] {
        let u = same_across_orders(|o| refresh_tz_obs(o, who, &[], false, false));
        // 実行者の実体は文の中で更新済み（UTC）。他テナントは流した後に新しい行へ切り替わる。
        let own_utc = format!("{who}=ok [\"{who}-1\", \"{who}-2\"]");
        let ls: Vec<&str> = u.lines().collect();
        assert!(ls[1].contains(&own_utc), "{u}");
        assert!(u.ends_with(&format!("post {UTC_ROWS_NEW}")), "{u}");
        let t = same_across_orders(|o| refresh_tz_obs(o, who, &[TOKYO], false, false));
        assert!(t.starts_with("ok RefreshMaterializedView"), "{t}");
        let own = format!("{who}=ok [\"{who}-0\", \"{who}-1\", \"{who}-2\"]");
        for x in ["alice", "bob", "carol"] {
            // 流す前（旧実体）は他テナントとも UTC 由来の旧実体。流した後は UTC のジョブが
            // 新しい行まで反映する。実行者の実体だけが Tokyo の評価で全行になる。
            let pre = if x == who {
                own.clone()
            } else {
                format!("{x}=ok [\"{x}-1\"]")
            };
            let post = if x == who {
                own.clone()
            } else {
                format!("{x}=ok [\"{x}-1\", \"{x}-2\"]")
            };
            let ls: Vec<&str> = t.lines().collect();
            assert!(ls[1].contains(&pre), "{x}: {t}");
            assert!(ls[2].contains(&post), "{x}: {t}");
        }
    }
}

#[test]
fn statement_deadline_of_the_executor_cancels_only_its_own_statement() {
    // CREATE: 期限切れの文は 57014 で、定義も印も残らない。
    let fired = same_across_orders(|o| {
        let (core, _g) = world(o, false);
        let r = exec_with(&core, "alice", &[], MV_ALL, true);
        let pre = reads(&core);
        drain(&core, false);
        format!("{r}\npre {pre}\npost {}", reads(&core))
    });
    let want = format!(
        "err 57014 canceling statement due to statement timeout\npre alice={NOMV} | bob={NOMV} | carol={NOMV}\npost alice={NOMV} | bob={NOMV} | carol={NOMV}"
    );
    assert_eq!(fired, want);
    // 実行者の文が成功した後に、期限切れのスレッドでジョブを流しても、期限なしの世界と一致する。
    let plain = same_across_orders(|o| create_obs(o, false, "alice", &[], MV_ALL));
    let drained_fired = same_across_orders(|o| {
        let (core, _g) = world(o, false);
        let r = exec(&core, "alice", &[], MV_ALL);
        let pre = reads(&core);
        drain(&core, true);
        format!("{r}\npre {pre}\npost {}", reads(&core))
    });
    assert_eq!(plain, drained_fired);
    // REFRESH: 期限切れの文は 57014 で、全員の実体は旧実体のまま。
    for who in ["alice", "carol"] {
        let f = same_across_orders(|o| refresh_tz_obs(o, who, &[TOKYO], true, false));
        assert!(f.starts_with("err 57014"), "{f}");
        assert!(
            f.contains(&format!("pre {UTC_ROWS}")) && f.ends_with(&format!("post {UTC_ROWS}")),
            "{f}"
        );
        let a = same_across_orders(|o| refresh_tz_obs(o, who, &[TOKYO], false, true));
        let b = same_across_orders(|o| refresh_tz_obs(o, who, &[TOKYO], false, false));
        assert_eq!(a, b, "{who}");
        // 期限切れのスレッドで流しても、他テナントの実体は新しい行へ切り替わる。
        assert!(a.contains("bob=ok [\"bob-1\", \"bob-2\"]"), "{a}");
    }
}
