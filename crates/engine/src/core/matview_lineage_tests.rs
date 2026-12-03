//! matview の世代・版（Issue #3936・TABLE-42 のポインタ）の、3 テナント（alice・bob・carol）での非観測と非開示の
//! 単体テスト。世代のカウンタは全テナント共通で他テナントの CREATE でも進むが、実行者の応答・文言・読み取り結果は
//! 変わらず、値が利用者へ出る経路（エラー文言・`EXPLAIN`・読み取り結果）に現れないことを固定する。

use crate::catalog::materialized::lineage::{
    read_lineage_in, MatviewLineage, MATVIEW_GENERATION_COUNTER_TABLE,
};
use crate::catalog::{ColumnDef, ColumnType, TableSchema};
use crate::core::EngineCore;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::ReadableDatabase;

fn tenant(name: &str) -> PolicyContext {
    PolicyContext::with_visibilities(name, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn new_core(tag: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(tag);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("body", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(vec![tenant("alice"), tenant("bob"), tenant("carol")]);
    (core, guard)
}

fn run(core: &EngineCore, who: &str, sql: &str) -> String {
    let mut session = SessionState::default();
    session.allow_ddl();
    match core.execute_sql_in_session(&tenant(who), &mut session, sql) {
        Ok(o) => format!("ok {o:?}"),
        Err(e) => format!("err {} {e}", e.wire_code()),
    }
}

fn lineage(core: &EngineCore, name: &str) -> MatviewLineage {
    let rt = core.storage.db().begin_read().expect("read");
    read_lineage_in(&rt, name)
        .expect("lineage")
        .expect("definition")
}

/// alice が観測できる結果の一式（応答・読み取り・未実体化の文言・`EXPLAIN`）。
fn alice_observations(core: &EngineCore) -> Vec<String> {
    vec![
        run(
            core,
            "alice",
            "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs",
        ),
        run(core, "alice", "SELECT * FROM mv"),
        run(
            core,
            "alice",
            "CREATE MATERIALIZED VIEW mv_empty AS SELECT body FROM docs WITH NO DATA",
        ),
        run(core, "alice", "SELECT * FROM mv_empty"),
        run(
            core,
            "alice",
            "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs",
        ),
        run(core, "alice", "EXPLAIN SELECT * FROM mv"),
    ]
}

/// 場面 A（alice だけが CREATE）と場面 B（bob・carol が先に CREATE してカウンタを進める）で、alice の
/// 観測が一致する。内部の世代だけが異なる。
#[test]
fn other_tenants_creates_do_not_change_what_alice_observes() {
    let (core_a, _ga) = new_core("lineage-3t-a");
    let obs_a = alice_observations(&core_a);

    let (core_b, _gb) = new_core("lineage-3t-b");
    for (who, name) in [
        ("bob", "bob_mv1"),
        ("carol", "carol_mv1"),
        ("bob", "bob_mv2"),
    ] {
        let out = run(
            &core_b,
            who,
            &format!("CREATE MATERIALIZED VIEW {name} AS SELECT body FROM docs"),
        );
        assert!(out.starts_with("ok"), "{who}: {out}");
    }
    let obs_b = alice_observations(&core_b);

    assert_eq!(obs_a, obs_b);
    assert_ne!(
        lineage(&core_a, "mv").generation,
        lineage(&core_b, "mv").generation,
        "the shared counter advanced"
    );
}

/// カウンタを特徴的な値へ進めてから CREATE しても、その値の 10 進表記はどの出力にも現れない。
#[test]
fn generation_values_are_not_disclosed_to_users() {
    let (core, _g) = new_core("lineage-disclosure");
    let w = core.storage.db().begin_write().expect("write");
    {
        let mut t = w
            .open_table(MATVIEW_GENERATION_COUNTER_TABLE)
            .expect("counter");
        t.insert("next_generation", 987_654_321u64).expect("insert");
    }
    w.commit().expect("commit");
    let mut outputs = alice_observations(&core);
    outputs.push(run(&core, "alice", "SELECT * FROM matview_nonexistent"));
    assert_eq!(lineage(&core, "mv").generation, 987_654_321);
    for out in &outputs {
        assert!(!out.contains("987654321"), "{out}");
        assert!(!out.contains("987654322"), "{out}");
    }
}
