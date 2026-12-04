//! 世代の導入前の DB を開いたときの matview の実体の帰属（open 時の一方向の移行。TABLE-42・Issue #3938）を、
//! SQL の production 経路（`EngineCore::execute_sql_in_session`）と alice・bob・carol の 3 テナントで検証する
//! クレート内テスト。旧形式の DB は `catalog::materialized::test_support::revert_to_legacy_layout` で作り、
//! いったん閉じて開き直す（移行は open で走る）。
//!
//! 固定すること:
//! - 開き直した後、全文脈が移行前と同じ行を読める（各自の分だけ。他テナントの行は混ざらない）
//! - 旧レイアウトの行表・メタは書き直されない（物理名・件数が変わらない）
//! - 帰属後の `REFRESH` は世代つきのレイアウトへ書き、旧レイアウトと記録を消す。DROP 後の同名の再作成は旧実体を読まない
//! - 論理ダンプは、実体を持つテナントにだけ `REFRESH` を出す（復元後の実体化が欠落しない）

use std::convert::Infallible;

use super::EngineCore;
use crate::catalog::ddl_export::{LogicalDumpItem, SchemaDdlScope, TableDataFormat};
use crate::catalog::materialized::test_support::{
    lineage_of, revert_to_legacy_layout, revert_to_pre_keyed_layout,
};
use crate::catalog::{ColumnDef, ColumnType, TableSchema};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::recovery::required_op_id::OperationId;
use crate::row_codec::Value;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::{ReadableDatabase as _, TableHandle as _};

const MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";
const TENANTS: [&str; 3] = ["alice", "bob", "carol"];

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn seed(storage: &Storage, tenant: &str, id: u64, body: &str) {
    crate::tenant::insert_typed_row(
        storage,
        "docs",
        &ctx(tenant),
        id,
        Visibility::Private,
        &[
            Value::Vector(vec![id as f32, 0.0]),
            Value::Text("ja".to_string()),
            Value::Text(body.to_string()),
        ],
        &OperationId::parse(&format!("seed-{id}")).expect("operation id"),
    )
    .expect("seed row");
}

fn core_over(storage: Storage) -> EngineCore {
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(TENANTS.map(ctx).to_vec())
}

fn run(core: &EngineCore, tenant: &str, sql: &str) -> String {
    let mut session = SessionState::default();
    session.allow_ddl();
    match core.execute_sql_in_session(&ctx(tenant), &mut session, sql) {
        Ok(o) => format!("ok {o:?}"),
        Err(e) => format!("err {} {e}", e.wire_code()),
    }
}

fn run_ok(core: &EngineCore, tenant: &str, sql: &str) {
    let out = run(core, tenant, sql);
    assert!(out.starts_with("ok"), "{sql}: {out}");
}

fn read_all(core: &EngineCore) -> [String; 3] {
    TENANTS.map(|t| run(core, t, "SELECT body FROM mv"))
}

fn tables(core: &EngineCore) -> Vec<String> {
    let rt = core.storage.db().begin_read().expect("read");
    rt.list_tables()
        .expect("list")
        .map(|t| t.name().to_string())
        .filter(|n| n.starts_with("matview_"))
        .collect()
}

/// 基表の作り方。`Api` は `Storage::create_table`（暗黙の `id`。論理ダンプは拒否する）、`Sql` は SQL の `CREATE TABLE`。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Base {
    Api,
    Sql,
}

/// 3 テナントが実体を持つ matview を作り、旧形式へ戻して閉じる。移行前の読み取り結果（各自の行）を返す。
fn legacy_database(label: &str, base: Base) -> (std::path::PathBuf, CleanupGuard, [String; 3]) {
    legacy_database_in(label, base, false, false)
}

/// `pre_keyed` が真なら main の形（定義は v2 のまま・実体は旧レイアウト）、偽なら定義も v1 の形。`change_log` が
/// 真なら、最初に変更ログを有効にした DB（以後の open は移行を書かない）。
fn legacy_database_in(
    label: &str,
    base: Base,
    pre_keyed: bool,
    change_log: bool,
) -> (std::path::PathBuf, CleanupGuard, [String; 3]) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let mut storage = Storage::open(&path).expect("open storage");
    if change_log {
        storage.enable_change_log().expect("enable change log");
    }
    if base == Base::Api {
        storage
            .create_table(&TableSchema::new(
                "docs",
                vec![
                    ColumnDef::new("embedding", ColumnType::Vector(2), false),
                    ColumnDef::new("lang", ColumnType::Text, false),
                    ColumnDef::new("body", ColumnType::Text, false),
                ],
            ))
            .expect("create table");
        seed(&storage, "alice", 1, "a1");
        seed(&storage, "bob", 2, "b1");
        seed(&storage, "carol", 3, "c1");
    }
    let core = core_over(storage);
    if base == Base::Sql {
        run_ok(
            &core,
            "alice",
            "CREATE TABLE docs (id BIGINT PRIMARY KEY, body TEXT)",
        );
        for (who, id, body) in [("alice", 1, "a1"), ("bob", 2, "b1"), ("carol", 3, "c1")] {
            run_ok(
                &core,
                who,
                &format!("INSERT INTO docs (id, body) VALUES ({id}, '{body}')"),
            );
        }
    }
    run_ok(&core, "alice", MV);
    // 他文脈の実体は commit 後のジョブが書く（Issue #3944）。流しきってから旧レイアウトへ戻す。
    core.drain_materialization_jobs_for_test(10_000);
    let before = read_all(&core);
    let rows: Vec<(PolicyContext, [Vec<Value>; 1])> =
        [("alice", "a1"), ("bob", "b1"), ("carol", "c1")]
            .iter()
            .map(|(t, b)| (ctx(t), [vec![Value::Text((*b).to_string())]]))
            .collect();
    let entries: Vec<(&PolicyContext, &[Vec<Value>])> =
        rows.iter().map(|(c, r)| (c, &r[..])).collect();
    if pre_keyed {
        revert_to_pre_keyed_layout(&core.storage, "mv", &entries);
    } else {
        revert_to_legacy_layout(&core.storage, "mv", &entries);
    }
    // どちらの形も、移行前から旧レイアウトを読み取り専用で読める。
    assert_eq!(read_all(&core), before);
    drop(core);
    (path, guard, before)
}

#[test]
fn reopening_a_pre_generation_database_keeps_every_tenant_reading_its_own_rows() {
    let (path, _g, before) = legacy_database("mig-read", Base::Api);
    assert!(before[0].contains("a1") && before[1].contains("b1") && before[2].contains("c1"));
    let core = core_over(Storage::open(&path).expect("reopen"));
    let after = read_all(&core);
    assert_eq!(after, before);
    let [a, b, c] = after;
    assert!(!a.contains("b1") && !a.contains("c1"), "{a}");
    assert!(!b.contains("a1") && !b.contains("c1"), "{b}");
    assert!(!c.contains("a1") && !c.contains("b1"), "{c}");
    // 旧レイアウトの物理名はそのまま残り、新しい世代の行表は作られない（行・メタを書き直さない）。
    // 旧形式へ戻す前の世代の行表は部品が消さないので残るが、移行で払い出した世代とは別。
    let generation = lineage_of(&core.storage, "mv").generation;
    assert!(generation != 0);
    let names = tables(&core);
    assert!(names.contains(&"matview_rows/mv".to_string()), "{names:?}");
    assert!(
        !names.contains(&format!("matview_rows/mv/{generation}")),
        "{names:?}"
    );
    // 2 度目の open は何も変えない（冪等）。
    drop(core);
    let core = core_over(Storage::open(&path).expect("reopen again"));
    assert_eq!(lineage_of(&core.storage, "mv").generation, generation);
    assert_eq!(read_all(&core), before);
}

#[test]
fn refresh_after_migration_moves_to_the_generation_layout_and_drops_the_legacy_one() {
    let (path, _g, _) = legacy_database("mig-refresh", Base::Api);
    let core = core_over(Storage::open(&path).expect("reopen"));
    run_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
    let generation = lineage_of(&core.storage, "mv").generation;
    let names = tables(&core);
    assert!(
        names.contains(&format!("matview_rows/mv/{generation}")),
        "{names:?}"
    );
    // 他文脈は旧実体（旧レイアウト）を残したまま印を打ち直され、実行者の文の中では消されない（#3943）。
    assert!(names.contains(&"matview_rows/mv".to_string()), "{names:?}");
    let [a, b, c] = read_all(&core);
    assert!(a.contains("a1") && !a.contains("b1"), "{a}");
    assert!(b.contains("b1") && c.contains("c1"), "{b} {c}");
    // 他文脈の実体化ジョブを流しきると、最後の旧メタを消した txn が旧行表と帰属の記録を後始末する。
    core.drain_materialization_jobs_for_test(10_000);
    let names = tables(&core);
    assert!(!names.contains(&"matview_rows/mv".to_string()), "{names:?}");
    // 旧行表と帰属の記録の後始末の後に、旧レイアウト・帰属の記録に関する報告が残らない。報告されうるのは、
    // 旧形式へ戻す前の世代の行表（fixture が残す別世代の行表）の孤児だけ。
    let report = core
        .storage
        .verify_integrity(&crate::storage::integrity::IntegrityOptions::default())
        .expect("verify");
    assert!(
        report
            .findings
            .iter()
            .all(|f| f.kind.code() == "orphan_row_store"),
        "{:?}",
        report.findings
    );
    let [a, b, c] = read_all(&core);
    assert!(a.contains("a1") && !a.contains("b1"), "{a}");
    assert!(b.contains("b1") && c.contains("c1"), "{b} {c}");
    // DROP 後の同名の再作成（WITH NO DATA）は、どのテナントにも実体を見せない。
    run_ok(&core, "alice", "DROP MATERIALIZED VIEW mv");
    run_ok(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs WITH NO DATA",
    );
    assert!(read_all(&core).iter().all(|o| o.starts_with("err 55000")));
}

#[test]
fn drop_after_migration_keeps_the_attribution_covered_by_a_cleanup_request() {
    let (path, _g, _) = legacy_database("mig-drop", Base::Api);
    let core = core_over(Storage::open(&path).expect("reopen"));
    assert!(tables(&core).contains(&"matview_rows/mv".to_string()));
    run_ok(&core, "alice", "DROP MATERIALIZED VIEW mv");
    // 旧レイアウトと帰属の記録は DROP の txn で消さず、記録の世代の掃除要求が覆う（Issue #3947）。
    assert!(tables(&core).contains(&"matview_rows/mv".to_string()));
    let recorded = {
        let rt = core.storage.db().begin_read().expect("read");
        let table = rt
            .open_table(redb::TableDefinition::<&str, u64>::new(
                "matview_legacy_attributions",
            ))
            .expect("attribution table");
        let recorded = table.get("mv").expect("get").expect("recorded").value();
        recorded
    };
    let rt = core.storage.db().begin_read().expect("read");
    assert!(
        crate::catalog::materialized::cleanup_requests::cleanup_request_covers_in(
            &rt, "mv", recorded
        )
        .expect("covers")
    );
    drop(rt);
    // 作り直した定義（新しい世代）は、残った旧レイアウトを読まない。
    run_ok(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs WITH NO DATA",
    );
    assert!(read_all(&core).iter().all(|o| o.starts_with("err 55000")));
}

#[test]
fn the_logical_dump_emits_refresh_only_for_tenants_that_hold_an_entity() {
    let (path, _g, _) = legacy_database("mig-dump", Base::Sql);
    let core = core_over(Storage::open(&path).expect("reopen"));
    let dump = |tenant: &str| -> String {
        let mut out = String::new();
        core.export_logical_dump(
            &SchemaDdlScope::shared_and_tenant(tenant),
            TableDataFormat::Copy,
            |item| {
                if let LogicalDumpItem::Schema(st) = item {
                    out.push_str(st.sql);
                    out.push('\n');
                }
                Ok::<(), Infallible>(())
            },
        )
        .expect("dump");
        out
    };
    for who in TENANTS {
        assert!(
            dump(who).contains("REFRESH MATERIALIZED VIEW \"mv\""),
            "{who}"
        );
    }
    // 実体の無いテナントには出さない（他テナントの存在で変わらない）。
    assert!(!dump("dave").contains("REFRESH MATERIALIZED VIEW"));
}

#[test]
fn reopening_a_database_with_versioned_definitions_and_legacy_entities_keeps_reads() {
    let (path, _g, before) = legacy_database_in("mig-prekeyed", Base::Api, true, false);
    assert!(before[0].contains("a1") && before[1].contains("b1") && before[2].contains("c1"));
    let core = core_over(Storage::open(&path).expect("reopen"));
    let after = read_all(&core);
    assert_eq!(after, before);
    let [a, b, c] = after;
    assert!(!a.contains("b1") && !a.contains("c1"), "{a}");
    assert!(!b.contains("a1") && !b.contains("c1"), "{b}");
    assert!(!c.contains("a1") && !c.contains("b1"), "{c}");
    assert!(tables(&core).contains(&"matview_rows/mv".to_string()));
    // 再度開いても変わらない。REFRESH は世代つきのレイアウトへ移る。
    drop(core);
    let core = core_over(Storage::open(&path).expect("reopen again"));
    assert_eq!(read_all(&core), before);
    run_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
    // 他文脈の旧実体は残る間も読める。ジョブを流しきると旧行表が消える（#3943）。
    assert!(tables(&core).contains(&"matview_rows/mv".to_string()));
    assert_eq!(read_all(&core), before);
    core.drain_materialization_jobs_for_test(10_000);
    assert!(!tables(&core).contains(&"matview_rows/mv".to_string()));
    assert_eq!(read_all(&core), before);
}

/// 変更ログを有効にした既存 DB を `enable_change_log` なしで開く（移行は書かれない）と、読み取りも論理ダンプの
/// `REFRESH` 判定も移行済みと同じ結果で、DB への書き込み（LSN の進み）は無い。
fn assert_readable_without_enabling_the_change_log(pre_keyed: bool, label: &str) {
    let (path, _g, before) = legacy_database_in(label, Base::Sql, pre_keyed, true);
    assert!(before[0].contains("a1") && before[1].contains("b1") && before[2].contains("c1"));
    let storage = Storage::open(&path).expect("reopen without enabling");
    let lsn = |s: &Storage| {
        let rt = s.db().begin_read().expect("read");
        crate::storage::current_generation_in_txn(&rt).expect("generation")
    };
    let before_lsn = lsn(&storage);
    let core = core_over(storage);
    assert_eq!(read_all(&core), before);
    let dump = |tenant: &str| -> String {
        let mut out = String::new();
        core.export_logical_dump(
            &SchemaDdlScope::shared_and_tenant(tenant),
            TableDataFormat::Copy,
            |item| {
                if let LogicalDumpItem::Schema(st) = item {
                    out.push_str(st.sql);
                    out.push('\n');
                }
                Ok::<(), Infallible>(())
            },
        )
        .expect("dump");
        out
    };
    for who in TENANTS {
        assert!(
            dump(who).contains("REFRESH MATERIALIZED VIEW \"mv\""),
            "{who}"
        );
    }
    assert!(!dump("dave").contains("REFRESH MATERIALIZED VIEW"));
    // 読み取りだけで、何も書いていない（LSN が進まず、帰属の記録も作られない）。
    assert_eq!(lsn(&core.storage), before_lsn);
    let rt = core.storage.db().begin_read().expect("read");
    assert!(!rt
        .list_tables()
        .expect("list")
        .any(|t| t.name() == "matview_legacy_attributions"));
}

#[test]
fn a_change_logged_database_opened_read_only_still_reads_version_one_definitions() {
    assert_readable_without_enabling_the_change_log(false, "mig-cl-v1");
}

#[test]
fn a_change_logged_database_opened_read_only_still_reads_versioned_definitions_with_legacy_entities(
) {
    assert_readable_without_enabling_the_change_log(true, "mig-cl-prekeyed");
}
