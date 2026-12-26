//! 同じ Tx で作った SCHEMA の配下へ表・型を作った後の境界（SQL-80・TABLE-27 のポインタ、Issue #4032。親 #3700）の結合テスト。
//! 3 テナントの越境、未コミットの不可視性、世代キャッシュ（V4）、`COPY`（簡易・拡張とも受理）を固定する。

use std::sync::Arc;

use engine::core::{CopyPlan, EngineCore, ParsedSql, PreparedSql};
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql4032_common::*;

/// alice の応答は、bob・carol の同名の SCHEMA・表・行の有無に依らない。bob の `s.t` は変わらない。
#[test]
fn responses_do_not_depend_on_other_tenants() {
    let stmts = [
        PATH_FIRST,
        "INSERT INTO t (id, body) VALUES (1, 'alice')",
        "SELECT id, body FROM t ORDER BY id",
        "UPDATE t SET body = 'x'",
        "DELETE FROM t WHERE id = 7",
        "SELECT id FROM bobonly.t",
    ];
    let mut got = Vec::new();
    for with_others in [true, false] {
        let (core, _g) = base_world(&format!("sql4032-ten-{with_others}"), with_others);
        let bob_before = read(&core, "bob", "SELECT id, body FROM s.t");
        let mut s = session_for("alice");
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
        tx_ok(
            &core,
            &mut s,
            &mut txn,
            &format!("CREATE TABLE s.t {T_DEF}"),
        );
        let out: Vec<String> = stmts
            .iter()
            .map(|q| {
                normalize(&format!(
                    "{} [x]",
                    verdict(&tx_as(&core, "alice", &mut s, &mut txn, q))
                ))
            })
            .collect();
        txn_rollback(&core, &mut s, &mut txn);
        if with_others {
            assert!(bob_before.contains("bobs"), "{bob_before}");
            assert_eq!(read(&core, "bob", "SELECT id, body FROM s.t"), bob_before);
        }
        got.push(out);
    }
    assert_eq!(got[0], got[1]);
    assert_eq!(got[0][2], "rows [[SignedInteger(1), Text(\"alice\")]] [x]");
}

fn txn_rollback<'a>(core: &'a EngineCore, s: &mut SessionState, txn: &mut SessionTransaction<'a>) {
    // 失敗した Tx も ROLLBACK で閉じる。
    tx_ok(core, s, txn, "ROLLBACK");
}

/// 未コミットの書き込みは別セッション・別テナントに見えず、ROLLBACK 後に世代を再利用しても write txn の内容は出ない（V4）。
#[test]
fn uncommitted_writes_are_invisible_and_never_reach_the_generation_cache() {
    let (core, _g) = base_world("sql4032-vis", true);
    let before = read(&core, "alice", "SELECT id, body FROM t ORDER BY id");
    let bob = read(&core, "bob", "SELECT id, body FROM t ORDER BY id");
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        &format!("CREATE TABLE s.t {T_DEF}"),
    );
    tx_ok(&core, &mut s, &mut txn, PATH_LAST);
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO t (id, body) VALUES (50, 'inflight')",
    );
    tx_ok(&core, &mut s, &mut txn, "SELECT id FROM t");
    assert_eq!(
        read(&core, "alice", "SELECT id, body FROM t ORDER BY id"),
        before
    );
    assert_eq!(
        read(&core, "bob", "SELECT id, body FROM t ORDER BY id"),
        bob
    );
    assert!(read(&core, "carol", "SELECT id FROM s.t").starts_with("3F000|"));
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    auto(
        &core,
        "alice",
        "INSERT INTO t (id, body) VALUES (60, 'later')",
    );
    let after = read(&core, "alice", "SELECT id, body FROM t ORDER BY id");
    assert!(
        !after.contains("inflight") && after.contains("later"),
        "{after}"
    );
    assert_eq!(
        read(&core, "bob", "SELECT id, body FROM t ORDER BY id"),
        bob
    );
}

/// 拡張クエリの Parse・Describe・Bind・Execute は、表・型のどちらを作った Tx でも簡易クエリと同じく受理する（Issue #4033）。
#[test]
fn extended_queries_are_accepted_for_table_and_type_creations() {
    for ddls in [DDL_TABLE, DDL_TYPE_ONLY] {
        for stmt in [
            "SELECT id, body FROM t",
            "INSERT INTO t (id, body) VALUES (3, 'c')",
            "UPDATE t SET body = 'x'",
            "EXPLAIN SELECT id FROM t",
        ] {
            let o = run_pop(
                "sql4032-ext",
                World::Target,
                Entry::Extended,
                ddls,
                &[PATH_FIRST, stmt],
                &[],
            );
            let simple = run_pop(
                "sql4033-ext-simple",
                World::Target,
                Entry::Simple,
                ddls,
                &[PATH_FIRST, stmt],
                &[],
            );
            assert_eq!(o, simple, "{ddls:?} {stmt}");
            assert!(!o[1].contains("[Failed]"), "{ddls:?} {stmt}: {o:?}");
            assert!(!o[1].contains('#'), "{o:?}");
        }
    }
}

// ---- COPY ----

fn copy_tag(plan: Result<CopyPlan, SqlSurfaceError>) -> String {
    match plan {
        Ok(CopyPlan::To(_, result, _)) => format!("TO {}", result.rows.len()),
        Ok(CopyPlan::From(_)) => "FROM".to_string(),
        Err(e) => format!("{}|{e}", e.wire_code()),
    }
}

type Portal = (Arc<PreparedSql>, ParsedSql);

fn bind_copy<'a>(
    core: &'a EngineCore,
    s: &SessionState,
    t: &SessionTransaction<'a>,
    sql: &str,
) -> Result<Portal, SqlSurfaceError> {
    let prepared = Arc::new(core.parse_sql_prepared_with_declared_in_txn(s, t, sql, &[])?);
    let refreshed = core.refresh_prepared_in_txn(s, t, &prepared)?;
    let parsed = core.bind_refreshed_in_txn(s, t, &refreshed, &[])?;
    Ok((refreshed, parsed))
}

/// 1 つの世界で、`path` の下の簡易 `COPY`（`extended` なら拡張の入口）を流した表示。
fn copy_in_world(world: World, extended: bool, path: &str, sql: &str, data: &[u8]) -> String {
    let (core, _g) = base_world(&format!("sql4032-copy-{world:?}-{extended}"), true);
    if world == World::Oracle {
        auto(&core, "alice", "CREATE SCHEMA s");
        auto(&core, "alice", &format!("CREATE TABLE s.t {T_DEF}"));
    }
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    if world == World::Target {
        tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
        tx_ok(
            &core,
            &mut s,
            &mut txn,
            &format!("CREATE TABLE s.t {T_DEF}"),
        );
    }
    tx_ok(&core, &mut s, &mut txn, path);
    let plan = if extended {
        match bind_copy(&core, &s, &txn, sql) {
            Ok(portal) => portal
                .1
                .require_session_current(&s)
                .and_then(|()| core.arm_copy_target(&mut s, &txn, &portal.1, Some(&portal.0)))
                .and_then(|()| core.begin_copy_in_txn_armed(&ctx("alice"), &mut s, &mut txn, sql)),
            Err(e) => Err(e),
        }
    } else {
        core.begin_copy_in_txn(&ctx("alice"), &s, &mut txn, sql)
    };
    let shown = match plan {
        Ok(CopyPlan::From(mut cs)) => {
            cs.feed(data).expect("feed");
            let batch = cs.finish().expect("finish");
            match core.commit_copy_in_txn_in_session(&ctx("alice"), &mut s, &mut txn, batch) {
                Ok(o) => format!("FROM {}", o.rows_affected),
                Err(e) => format!("{}|{e}", e.wire_code()),
            }
        }
        other => copy_tag(other),
    };
    let c = tx_as(&core, "alice", &mut s, &mut txn, "COMMIT");
    format!(
        "{shown} / {} / {} / {}",
        verdict(&c),
        read(&core, "alice", "SELECT id, body FROM t ORDER BY id"),
        read(&core, "alice", "SELECT id, body FROM s.t ORDER BY id")
    )
}

/// 簡易 `COPY` は、`search_path` の先頭の `s` へ解決され、オラクルと結果・確定後の中身まで一致する。`public.t` は変わらない。
#[test]
fn simple_copy_matches_the_autocommit_world() {
    let cases: &[(&str, &str, &[u8], &str)] = &[
        (PATH_FIRST, "COPY t TO STDOUT", b"", "TO 0"),
        (PATH_LAST, "COPY t TO STDOUT", b"", "TO 2"),
        (
            PATH_FIRST,
            "COPY t (id, body) FROM STDIN USING OPERATION_ID 'c4032'",
            b"3\tc\n4\td\n",
            "FROM 2",
        ),
        (
            PATH_LAST,
            "COPY t (id, body) FROM STDIN USING OPERATION_ID 'c4032b'",
            b"3\tc\n",
            "FROM 1",
        ),
        (PATH_FIRST, "COPY (SELECT id FROM t) TO STDOUT", b"", "TO 0"),
    ];
    for (path, sql, data, want) in cases {
        let o = copy_in_world(World::Oracle, false, path, sql, data);
        let t = copy_in_world(World::Target, false, path, sql, data);
        assert_eq!(o, t, "{path} {sql}");
        assert!(t.starts_with(want), "{path} {sql}: {t}");
    }
    let t = copy_in_world(
        World::Target,
        false,
        PATH_FIRST,
        "COPY t (id, body) FROM STDIN USING OPERATION_ID 'c4032c'",
        b"3\tc\n",
    );
    assert!(
        t.contains("Text(\"a\")") && t.ends_with("rows [[SignedInteger(3), Text(\"c\")]]"),
        "{t}"
    );
}

/// 拡張 `COPY` は簡易クエリ・オラクルと同じ結果・確定後の中身になる（`s.t` へ入り `public.t` は変わらない）。
#[test]
fn extended_copy_matches_the_simple_query_and_the_oracle() {
    for sql in ["COPY t TO STDOUT", "COPY t (id, body) FROM STDIN"] {
        for path in [PATH_FIRST, PATH_LAST] {
            let ext = copy_in_world(World::Target, true, path, sql, b"3\tc\n");
            let sim = copy_in_world(World::Target, false, path, sql, b"3\tc\n");
            let ora = copy_in_world(World::Oracle, false, path, sql, b"3\tc\n");
            assert_eq!(ext, sim, "{sql} {path}");
            assert_eq!(ext, ora, "{sql} {path}");
        }
    }
}

/// 識別子・コメントに `current_schema` を含むだけの `COPY` は関数呼び出しではないので受理する。
#[test]
fn copy_with_schema_fn_lookalike_is_accepted() {
    for sql in [
        "COPY (SELECT id AS current_schema_log FROM t) TO STDOUT",
        "COPY (SELECT id AS current_schema FROM t) TO STDOUT",
        "COPY (SELECT id AS current_schemas FROM t) TO STDOUT",
        "COPY (SELECT id FROM t /* current_schema() */) TO STDOUT",
        "COPY (SELECT id FROM t) TO STDOUT -- current_schemas()",
    ] {
        let t = copy_in_world(World::Target, false, PATH_FIRST, sql, b"");
        assert!(t.starts_with("TO "), "{sql}: {t}");
    }
}

/// 別名（`AS current_schema`）と修飾された列参照（`t.current_schema`）は関数の参照ではないので受理する。
#[test]
fn copy_with_alias_and_qualified_column_named_like_schema_fn_is_accepted() {
    let (core, _g) = base_world("sql4032-copy-alias", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE TABLE s.u (id BIGINT PRIMARY KEY, current_schema TEXT)",
    );
    for sql in [
        "COPY (SELECT id AS current_schema FROM s.u) TO STDOUT",
        "COPY (SELECT u.current_schema FROM s.u u) TO STDOUT",
    ] {
        let t = copy_tag(core.begin_copy_in_txn(&ctx("alice"), &s, &mut txn, sql));
        assert!(t.starts_with("TO "), "{sql}: {t}");
    }
}

/// 表を作った後の `COPY (SELECT current_schema()) TO STDOUT` は、確定済みカタログの古い答えを返さないよう拒否する。
// intentional: docs/design/explicit-transaction.md
#[test]
fn copy_select_with_schema_fn_is_rejected() {
    for sql in [
        "COPY (SELECT current_schema()) TO STDOUT",
        "COPY (SELECT CURRENT_SCHEMAS(true)) TO STDOUT",
        "COPY (SELECT current_schema) TO STDOUT",
        "COPY (SELECT (current_schema)) TO STDOUT",
        "COPY (SELECT pg_catalog.current_schema()) TO STDOUT",
        "COPY (SELECT pg_catalog.current_schemas(true)) TO STDOUT",
    ] {
        let t = copy_in_world(World::Target, false, PATH_FIRST, sql, b"");
        // binder が関数として解決する形は、COPY の問い合わせでは常に拒否される（自動コミットと同じ答え）。
        let o = copy_in_world(World::Oracle, false, PATH_FIRST, sql, b"");
        assert_eq!(o.split(" / ").next(), t.split(" / ").next(), "{sql}");
        assert!(
            t.starts_with("0A000|") || t.starts_with("42601|"),
            "{sql}: {t}"
        );
    }
}

/// 表を読む `COPY (SELECT current_schema() ...)` は、同じ Tx の変更を読んで確定させた世界と同じ結果になる。
#[test]
fn copy_select_with_schema_fn_over_a_table_matches_the_oracle() {
    for sql in [
        "COPY (SELECT current_schema ( ) FROM t) TO STDOUT",
        "COPY (SELECT id FROM t WHERE body <> current_schema()) TO STDOUT",
    ] {
        let t = copy_in_world(World::Target, false, PATH_FIRST, sql, b"");
        let o = copy_in_world(World::Oracle, false, PATH_FIRST, sql, b"");
        assert!(t.starts_with("TO "), "{sql}: {t}");
        assert_eq!(t, o, "{sql}");
    }
}

/// 参照表に `current_schema` 列があっても、列のスコープ外の裸の `current_schema`（FROM の無い副問い合わせ）は
/// 関数として扱われ、COPY では拒否される。`current_schemas` の列参照は受理する。
// intentional: docs/design/explicit-transaction.md
#[test]
fn copy_column_named_like_schema_fn_does_not_hide_a_function_call() {
    let (core, _g) = base_world("sql4032-copy-scope", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, current_schema TEXT, current_schemas TEXT)",
    );
    for sql in [
        "COPY (SELECT id FROM s.t WHERE current_schema = (SELECT current_schema)) TO STDOUT",
        "COPY (SELECT (SELECT current_schema) FROM s.t) TO STDOUT",
        "COPY (SELECT id FROM s.t WHERE current_schema = (SELECT current_schema())) TO STDOUT",
    ] {
        let t = copy_tag(core.begin_copy_in_txn(&ctx("alice"), &s, &mut txn, sql));
        assert!(!t.starts_with("TO "), "{sql}: {t}");
    }
    let mut txn2 = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn2, "BEGIN");
    tx_ok(&core, &mut s, &mut txn2, "CREATE SCHEMA s2");
    tx_ok(
        &core,
        &mut s,
        &mut txn2,
        "CREATE TABLE s2.t (id BIGINT PRIMARY KEY, current_schemas TEXT)",
    );
    let sql = "COPY (SELECT current_schemas FROM s2.t) TO STDOUT";
    let t = copy_tag(core.begin_copy_in_txn(&ctx("alice"), &s, &mut txn2, sql));
    assert!(t.starts_with("TO "), "{sql}: {t}");
}

/// `COPY` の対象表名・列リストが `current_schema` 系と同名でも関数呼び出しではないので受理する。
#[test]
fn copy_target_and_column_list_named_like_schema_fn_are_accepted() {
    let (core, _g) = base_world("sql4032-copy-name", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE TABLE s.current_schema (id BIGINT PRIMARY KEY)",
    );
    for sql in [
        "COPY s.current_schema (id) TO STDOUT",
        "COPY s.current_schema TO STDOUT",
        "COPY (SELECT id FROM s.current_schema) TO STDOUT",
    ] {
        let t = copy_tag(core.begin_copy_in_txn(&ctx("alice"), &s, &mut txn, sql));
        assert!(t.starts_with("TO "), "{sql}: {t}");
    }
}

/// 検索パスに入れた SCHEMA 配下の同名表を `FROM` の直後で参照する `COPY (SELECT ...)` は関数呼び出しではないので受理する。
#[test]
fn copy_query_table_ref_named_like_schema_fn_is_accepted() {
    let (core, _g) = base_world("sql4032-copy-tref", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE TABLE s.current_schema (id BIGINT PRIMARY KEY)",
    );
    tx_ok(&core, &mut s, &mut txn, "SET search_path TO s, public");
    for sql in [
        "COPY (SELECT id FROM current_schema) TO STDOUT",
        "COPY (SELECT id FROM s.current_schema) TO STDOUT",
    ] {
        let t = copy_tag(core.begin_copy_in_txn(&ctx("alice"), &s, &mut txn, sql));
        assert!(t.starts_with("TO "), "{sql}: {t}");
    }
}

/// 参照表に `current_schema` 列があれば、裸の `current_schema` も修飾列 `t.current_schema` も列参照なので受理する。
#[test]
fn copy_query_column_named_like_schema_fn_is_accepted() {
    let (core, _g) = base_world("sql4032-copy-col", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, current_schema TEXT)",
    );
    for sql in [
        "COPY (SELECT current_schema FROM s.t) TO STDOUT",
        "COPY (SELECT x.current_schema FROM s.t x) TO STDOUT",
        "COPY (SELECT id FROM s.t WHERE current_schema IS NULL) TO STDOUT",
    ] {
        let t = copy_tag(core.begin_copy_in_txn(&ctx("alice"), &s, &mut txn, sql));
        assert!(t.starts_with("TO "), "{sql}: {t}");
    }
}
