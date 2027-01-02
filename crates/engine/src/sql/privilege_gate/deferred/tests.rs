//! 実行の段で解析する問い合わせの収集と検査の単体テスト（SQL-40・RLS-12 のポインタ）。

use super::*;
use crate::core::EngineCore;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::lexer::tokenize;
use crate::storage::Visibility;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::ReadableDatabase;

const TENANT: &str = "t1";

fn session(role: Option<u64>, ddl: bool) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant(TENANT));
    if let Some(role) = role {
        s.bind_role_ids(role, role);
    }
    if ddl {
        s.allow_ddl();
    }
    s
}

/// 表 `a`・`b` とビュー `v`（`b` を読む）。ロール 1 は `a`・`v` だけ読める。
fn core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    );
    let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public]).expect("tenant");
    let run = |s: &mut SessionState, sql: &str| {
        core.execute_sql_in_session(&ctx, s, sql).expect(sql);
    };
    let mut op = session(None, true);
    run(&mut op, "CREATE ROLE reader");
    run(&mut op, "CREATE ROLE own");
    let mut own = session(Some(2), true);
    for sql in [
        "CREATE TABLE a (n BIGINT, m BIGINT)",
        "CREATE TABLE b (n BIGINT, m BIGINT)",
        "CREATE VIEW v AS SELECT n FROM b LIMIT 5",
        "GRANT SELECT ON a TO reader",
        "GRANT SELECT ON v TO reader",
    ] {
        run(&mut own, sql);
    }
    (core, guard)
}

fn names(core: &EngineCore, sql: &str) -> Vec<String> {
    let mut v = deferred_relation_names(
        core.storage_handle(),
        &SessionTempCatalog::default(),
        &tokenize(sql).expect("lex"),
        AclSource::Latest,
    )
    .expect("collect");
    v.sort();
    v
}

#[test]
fn spans_cover_every_query_the_top_level_parse_does_not_enter() {
    let spans = |sql: &str| {
        let tokens = tokenize(sql).expect("lex");
        query_spans(&tokens).len()
    };
    assert_eq!(spans("SELECT n FROM a WHERE n > (1 + 2)"), 0);
    assert_eq!(spans("SELECT n FROM a WHERE n IN (SELECT n FROM b)"), 1);
    assert_eq!(
        spans("SELECT n FROM a WHERE n IN (SELECT n FROM b WHERE n = (SELECT max(n) FROM a))"),
        2
    );
    assert_eq!(spans("DECLARE k CURSOR FOR SELECT n FROM b"), 1);
    // 入れ子の数には上限があり、並べた数にはない。
    let deep = |d: usize| format!("{}SELECT n FROM b{}", "(SELECT ".repeat(d), ")".repeat(d));
    assert_eq!(spans(&format!("SELECT {}", deep(32))), 32);
    assert_eq!(spans(&format!("SELECT {}", deep(5_000))), 32);
    let wide = vec!["(SELECT n FROM b)"; 100].join(", ");
    assert_eq!(spans(&format!("SELECT {wide}")), 100);
    assert_eq!(spans("INSERT INTO a (n) SELECT n FROM b"), 1);
}

#[test]
fn collection_follows_the_parser_and_not_the_spelling() {
    let (core, _g) = core("deferred-collect");
    for (sql, want) in [
        (
            "SELECT n FROM a WHERE n IN (SELECT n AS \"union\" FROM b)",
            vec!["b"],
        ),
        ("SELECT n FROM a WHERE n IN (SELECT n FROM v)", vec!["v"]),
        ("DECLARE k CURSOR FOR SELECT n FROM b", vec!["b"]),
        ("DELETE FROM a WHERE n IN (SELECT n FROM b)", vec!["b"]),
        // `WITH` の名前は、同じ名前の表があっても、見える位置では表ではない。
        (
            "WITH b AS (SELECT n FROM a) SELECT n FROM a WHERE n IN (SELECT n FROM b)",
            vec!["a"],
        ),
        // 解析できない本体は、文を拒否せず、何も足さない。
        ("SELECT n FROM a WHERE n IN (SELECT n FROM nosuch)", vec![]),
        ("SELECT n FROM a WHERE n IN (SELECT n FROM)", vec![]),
    ] {
        assert_eq!(names(&core, sql), want, "{sql}");
    }
}

#[test]
fn bodies_are_parsed_only_after_the_caller_may_read_them() {
    let (core, _g) = core("deferred-guard");
    let storage = core.storage_handle();
    let txn = storage.db().begin_read().expect("read");
    let limits = NestingLimits::default();
    let parse = |s: &SessionState, rights: ReadRights, sql: &str| {
        DeferredBodies::new(storage, &txn, TENANT, s, rights)
            .and_then(|b| b.parse(&tokenize(sql).expect("lex"), 1, limits))
            .map_or_else(|e| e.wire_code().to_string(), |_| "ok".to_string())
    };
    let denied = "42501";
    let reader = session(Some(1), false);
    for sql in [
        "SELECT n FROM b",
        "SELECT n AS \"union\" FROM b",
        "SELECT count(*) FROM b",
    ] {
        assert_eq!(parse(&reader, ReadRights::Caller, sql), denied, "{sql}");
        // 定義の本文・一時表のコアは、渡した引数だけで決まる。同じセッションのほかの口には影響しない。
        assert_eq!(parse(&reader, ReadRights::StoredDefinition, sql), "ok");
        assert_eq!(parse(&reader, ReadRights::SessionOwned, sql), "ok");
        assert_eq!(parse(&reader, ReadRights::Caller, sql), denied, "{sql}");
        assert_eq!(
            parse(&session(Some(2), true), ReadRights::Caller, sql),
            "ok"
        );
        // ロールを束縛しないセッションは、入口のゲートと同じく判定しない。ロール ID 0 は主体にならない。
        assert_eq!(parse(&session(None, false), ReadRights::Caller, sql), "ok");
        assert_eq!(
            parse(&session(Some(0), false), ReadRights::Caller, sql),
            denied
        );
    }
    for sql in ["SELECT n FROM a", "SELECT n FROM v"] {
        assert_eq!(parse(&reader, ReadRights::Caller, sql), "ok", "{sql}");
    }
}

#[test]
fn the_same_body_is_checked_once() {
    let (core, _g) = core("deferred-once");
    let storage = core.storage_handle();
    let txn = storage.db().begin_read().expect("read");
    let reader = session(Some(1), false);
    let bodies =
        DeferredBodies::new(storage, &txn, TENANT, &reader, ReadRights::Caller).expect("bodies");
    for sql in ["SELECT n FROM a", "SELECT m FROM a", "SELECT n FROM a"] {
        for _ in 0..3 {
            bodies
                .parse(&tokenize(sql).expect("lex"), 1, NestingLimits::default())
                .expect(sql);
        }
    }
    assert_eq!(bodies.passed.borrow().len(), 2);
}

/// 字句列が同じでも、展開したビューの定義が変われば、新しい本文を所有者の権限で判定し直す。
#[test]
fn the_same_body_is_checked_again_for_another_view_definition() {
    let (core, _g) = core("deferred-definition");
    let storage = core.storage_handle();
    let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public]).expect("tenant");
    let run = |sql: &str| {
        core.execute_sql_in_session(&ctx, &mut session(None, true), sql)
            .expect(sql);
    };
    // ビュー `v` の所有者には、`c` の権限が無い。
    run("CREATE TABLE c (n BIGINT, m BIGINT)");
    let txn = storage.db().begin_read().expect("read");
    let reader = session(Some(1), false);
    let bodies =
        DeferredBodies::new(storage, &txn, TENANT, &reader, ReadRights::Caller).expect("bodies");
    let parse = || {
        let tokens = tokenize("SELECT n FROM v").expect("lex");
        bodies
            .parse(&tokens, 1, NestingLimits::default())
            .map_or_else(|e| e.wire_code().to_string(), |_| "ok".to_string())
    };
    assert_eq!((parse(), parse()), ("ok".to_string(), "ok".to_string()));
    run("CREATE OR REPLACE VIEW v AS SELECT n FROM c LIMIT 5");
    assert_eq!(parse(), "42501");
}

/// 確定済みのスナップショットを読む文が展開したビューは、文の区間に残る。保存された定義の本文の中の部分クエリも同じ。
#[test]
fn expanded_views_are_left_for_the_check_after_the_writer() {
    use crate::sql::privilege_gate::writer_recheck::{
        executed_views_for_tests, StatementRole, WriterRecheckScope,
    };
    let (core, _g) = core("deferred-note");
    let storage = core.storage_handle();
    let txn = storage.db().begin_read().expect("read");
    let reader = session(Some(1), false);
    for (rights, want) in [
        (ReadRights::Caller, vec!["v"]),
        (ReadRights::StoredDefinition, vec!["v"]),
        (ReadRights::SessionOwned, vec![]),
    ] {
        let _scope = WriterRecheckScope::enter(StatementRole::unswitched());
        let bodies = DeferredBodies::new(storage, &txn, TENANT, &reader, rights).expect("bodies");
        for sql in ["SELECT n FROM a", "SELECT n FROM v", "SELECT n FROM v"] {
            bodies
                .parse(&tokenize(sql).expect("lex"), 1, NestingLimits::default())
                .expect(sql);
        }
        let names: Vec<String> = executed_views_for_tests()
            .into_iter()
            .map(|v| v.name)
            .collect();
        assert_eq!(names, want);
    }
}
