//! 空の SCHEMA を足しただけの Tx（`CREATE SCHEMA s` のみ）の境界（SQL-80・TABLE-27 のポインタ、Issue #3748。親 #3700）の
//! 結合テスト。越境（alice・bob・carol の 3 テナント）、別セッション・別テナントからの可視性、束縛ロール、世代キャッシュ、
//! `COPY`（簡易・拡張）を、オラクル（`CREATE SCHEMA s` を autocommit で先に確定させた世界）との一致と絶対値で固定する。

use std::sync::Arc;

use engine::core::{CopyPlan, EngineCore, ParsedSql, PreparedSql};
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql3748_common::{
    auto, base_world, ctx, new_core, read, run_world, session_for, tx_as, tx_ok, verdict, Entry,
    World,
};

// ---- 越境（3 テナント） ----

/// alice の Tx（`CREATE SCHEMA s` 済み）で流す文。他テナントの行・SCHEMA に触れうる形を並べる。
const ALICE_STMTS: &[&str] = &[
    "SELECT id, body FROM t ORDER BY id",
    "SET search_path = s, public",
    "SELECT id, body FROM t ORDER BY id",
    "SELECT id, body FROM s.t",
    "SELECT id, body FROM bobonly.t",
    "INSERT INTO bobonly.t (id, body) VALUES (1, 'x')",
    "UPDATE t SET body = 'x'",
    "DELETE FROM t WHERE id = 7",
    "TRUNCATE t",
];

/// alice の応答は、bob・carol が居るかどうかで変わらない（他テナントの状態に依らない）。
#[test]
fn alice_responses_do_not_depend_on_the_other_tenants() {
    for entry in [Entry::Simple, Entry::Extended] {
        for (i, stmt) in ALICE_STMTS.iter().enumerate() {
            let mut got = Vec::new();
            for with_others in [true, false] {
                let (core, _g) = base_world(
                    &format!("sql3748-ten-{entry:?}-{i}-{with_others}"),
                    with_others,
                );
                let mut s = session_for("alice");
                let mut txn = core.new_session_transaction();
                tx_ok(&core, &mut s, &mut txn, "BEGIN");
                tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
                let r = match entry {
                    Entry::Simple => tx_as(&core, "alice", &mut s, &mut txn, stmt),
                    Entry::Extended => {
                        crate::sql3748_common::wire_ext(&core, "alice", &mut s, &mut txn, stmt)
                    }
                };
                got.push(verdict(&r));
            }
            assert_eq!(got[0], got[1], "{entry:?}: {stmt}");
        }
    }
}

/// alice の新しい `s.t` は bob の同名の SCHEMA・表（`bobs` の行）へ解決されない。DML は他テナントの行を読み書きしない。
#[test]
fn the_new_schema_never_resolves_to_another_tenants_schema_and_dml_stays_in_the_tenant() {
    let (core, _g) = base_world("sql3748-ten-iso", true);
    let bob_before = read(&core, "bob", "SELECT id, body FROM t ORDER BY id");
    let carol_before = read(&core, "carol", "SELECT id, body FROM t ORDER BY id");
    let bob_s_before = read(&core, "bob", "SELECT id, body FROM s.t");
    assert!(bob_s_before.contains("Text(\"bobs\")"), "{bob_s_before}");
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    let v = verdict(&tx_as(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "SELECT id, body FROM s.t",
    ));
    assert!(v.starts_with("42P01|") && !v.contains("bobs"), "{v}");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    for q in [
        "INSERT INTO t (id, body) VALUES (7, 'mine')",
        "UPDATE t SET body = 'x'",
        "DELETE FROM t WHERE id = 1",
        "TRUNCATE t",
    ] {
        tx_ok(&core, &mut s, &mut txn, q);
    }
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert_eq!(
        read(&core, "bob", "SELECT id, body FROM t ORDER BY id"),
        bob_before
    );
    assert_eq!(
        read(&core, "carol", "SELECT id, body FROM t ORDER BY id"),
        carol_before
    );
    assert_eq!(read(&core, "bob", "SELECT id, body FROM s.t"), bob_s_before);
}

// ---- 可視性 ----

/// 未コミットの変更は、同じテナントの別セッションにも別テナントにも見えない。COMMIT の後にだけ見える。
#[test]
fn uncommitted_changes_are_invisible_to_other_sessions_until_commit() {
    let (core, _g) = base_world("sql3748-vis", true);
    let alice_rows = "SELECT id FROM t ORDER BY id";
    let before = read(&core, "alice", alice_rows);
    let bob_before = read(&core, "bob", alice_rows);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO t (id, body) VALUES (3, 'c')",
    );
    // 別セッション（alice）・別テナント（bob）。
    assert_eq!(read(&core, "alice", alice_rows), before);
    assert!(read(&core, "alice", "SELECT id FROM s.t").starts_with("3F000|"));
    assert_eq!(read(&core, "bob", alice_rows), bob_before);
    assert!(read(&core, "bob", "SELECT id, body FROM s.t").contains("Text(\"bobs\")"));
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert_ne!(read(&core, "alice", alice_rows), before);
    assert!(read(&core, "alice", "SELECT id FROM s.t").starts_with("42P01|"));
    assert_eq!(read(&core, "bob", alice_rows), bob_before);
    assert!(read(&core, "bob", "SELECT id, body FROM s.t").contains("Text(\"bobs\")"));
}

// ---- 世代キャッシュ ----

const KNN: &str = "SELECT id FROM vt ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 3";

/// write txn の内容を世代キャッシュへ載せない。ROLLBACK の後に同じ世代が再利用されても、別セッション・別テナントへ
/// 取り消した行・並びが漏れない。
#[test]
fn rolled_back_writes_never_reach_the_generation_cache() {
    let (core, _g) = base_world("sql3748-cache", true);
    for q in [
        "CREATE TABLE vt (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL)",
        "INSERT INTO vt (id, embedding) VALUES (1, '[1.0, 0.0]'), (2, '[0.0, 1.0]'), (3, '[5.0, 5.0]')",
    ] {
        auto(&core, "alice", q);
    }
    auto(&core, "bob", "INSERT INTO vt (id, embedding) VALUES (1, '[0.0, 1.0]'), (2, '[1.0, 0.0]'), (3, '[2.0, 2.0]')");
    let alice = read(&core, "alice", KNN);
    let bob = read(&core, "bob", KNN);
    assert_ne!(alice, bob);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "UPDATE vt SET embedding = '[-9.0, 0.0]' WHERE id = 3",
    );
    let in_tx = verdict(&tx_as(&core, "alice", &mut s, &mut txn, KNN));
    assert_ne!(in_tx, alice, "the tx must see its own write");
    // Tx を持ったままの間、別セッション・別テナントは確定済みの結果。
    assert_eq!(read(&core, "alice", KNN), alice);
    assert_eq!(read(&core, "bob", KNN), bob);
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(read(&core, "alice", KNN), alice, "after ROLLBACK");
    // 取り消した世代を再利用する別の書き込みを COMMIT しても、取り消した行を含まない。
    auto(
        &core,
        "alice",
        "UPDATE vt SET embedding = '[0.5, 0.0]' WHERE id = 3",
    );
    let reused = read(&core, "alice", KNN);
    assert_ne!(reused, alice);
    assert_ne!(reused, in_tx, "the rolled-back value must not come back");
    assert_eq!(read(&core, "bob", KNN), bob);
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

/// 1 つの世界で `COPY` を流した表示。`extended` なら Parse・Bind・Execute の入口で `COPY` を開始する。
fn copy_in_world(world: World, extended: bool, sql: &str, data: &[u8]) -> String {
    let (core, _g) = base_world(&format!("sql3748-copy-{world:?}-{extended}"), true);
    if world == World::Oracle {
        auto(&core, "alice", "CREATE SCHEMA s");
    }
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    if world == World::Target {
        tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    }
    let plan = if extended {
        match bind_copy(&core, &s, &txn, sql) {
            Ok(portal) => {
                let r = portal.1.require_session_current(&s);
                match r
                    .and_then(|()| core.arm_copy_target(&mut s, &txn, &portal.1, Some(&portal.0)))
                {
                    Ok(()) => core.begin_copy_in_txn_armed(&ctx("alice"), &mut s, &mut txn, sql),
                    Err(e) => Err(e),
                }
            }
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
        "{shown} / {} / {}",
        verdict(&c),
        read(&core, "alice", "SELECT id, body FROM t ORDER BY id")
    )
}

/// `COPY TO STDOUT`・`COPY FROM STDIN`（簡易・拡張）の受理が、オラクルと結果・Tx の状態・確定後の中身まで一致する。
#[test]
fn copy_matches_the_autocommit_schema_world() {
    let cases: &[(&str, &[u8], &str)] = &[
        ("COPY t TO STDOUT", b"", "TO 2"),
        ("COPY s0.t TO STDOUT", b"", "TO 1"),
        (
            "COPY t (id, body) FROM STDIN USING OPERATION_ID 'c3748'",
            b"3\tc\n4\td\n",
            "FROM 2",
        ),
        ("COPY s.t TO STDOUT", b"", "42P01|"),
        ("COPY s.t (id, body) FROM STDIN", b"1\tx\n", "42P01|"),
    ];
    for extended in [false, true] {
        for (sql, data, want) in cases {
            let oracle = copy_in_world(World::Oracle, extended, sql, data);
            let target = copy_in_world(World::Target, extended, sql, data);
            let code_only = |v: &str| {
                if want.starts_with("42P01") {
                    v.split_once('|')
                        .map_or(v.to_string(), |(c, _)| c.to_string())
                } else {
                    v.to_string()
                }
            };
            // 新 SCHEMA 配下の名前は SQLSTATE だけ比べる（エラー文言の表示用の逆引きの差。matrix のコメントと同じ）。
            let o = oracle.split(" / ").next().unwrap_or_default().to_string();
            let t = target.split(" / ").next().unwrap_or_default().to_string();
            assert_eq!(code_only(&o), code_only(&t), "{sql} extended={extended}");
            if !want.starts_with("42P01") {
                assert_eq!(oracle, target, "{sql} extended={extended}");
            }
            assert!(t.starts_with(want), "{sql} extended={extended}: {t}");
        }
    }
}

/// CREATE SCHEMA の前に Bind した portal を、CREATE SCHEMA の後に Execute すると、版の食い違いとして固定文言の `0A000`
/// （Bind し直す）。受理するのは DDL の後に Parse・Bind した portal だけ。
// tracked: #3700
#[test]
fn a_portal_bound_before_the_schema_ddl_is_rejected() {
    let (core, _g) = base_world("sql3748-portal", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE TABLE p (id BIGINT PRIMARY KEY)",
    );
    let sql = "SELECT id, body FROM t ORDER BY id";
    let portal = bind_copy(&core, &s, &txn, sql).expect("bind before");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    let r = core.execute_prepared_in_txn(&ctx("alice"), &mut s, &mut txn, &portal.0, &portal.1);
    let v = verdict(&r);
    assert!(v.starts_with("0A000|"), "{v}");
    // 同じ文を DDL の後に Parse・Bind し直せば受理される。
    let mut txn2 = core.new_session_transaction();
    let mut s2 = session_for("alice");
    tx_ok(&core, &mut s2, &mut txn2, "BEGIN");
    tx_ok(&core, &mut s2, &mut txn2, "CREATE SCHEMA s");
    let portal = bind_copy(&core, &s2, &txn2, sql).expect("bind after");
    let r = core.execute_prepared_in_txn(&ctx("alice"), &mut s2, &mut txn2, &portal.0, &portal.1);
    assert!(verdict(&r).starts_with("rows "), "{}", verdict(&r));
}

// ---- 束縛ロール ----

fn role_world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    // ロール ID は作成順（`own` = 1・`ra` = 2・`rb` = 3）。
    for q in [
        "CREATE ROLE own",
        "CREATE ROLE ra",
        "CREATE ROLE rb",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO t (id, body) VALUES (1, 'a')",
    ] {
        auto(&core, "alice", q);
    }
    core.execute_sql_in_session(&ctx("alice"), &mut operator(), "GRANT SELECT ON t TO ra")
        .expect("grant");
    (core, g)
}

/// 運用者権限つきの束縛ロール（`own`。付与・DDL を行う主体）。
fn operator() -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    s.bind_role_ids(1, 1);
    s.allow_ddl();
    s.grant_bootstrap_all_privileges();
    s
}

/// 新しい SCHEMA に `USAGE` の無い束縛ロール（所有者は別ロール）で、`search_path` の解決は autocommit と同じ（飛ばして
/// `public` へ）。修飾名は autocommit と同じ SQLSTATE。
#[test]
fn a_bound_role_without_usage_matches_the_autocommit_world() {
    let run = |world: World| -> Vec<String> {
        let (core, _g) = role_world(&format!("sql3748-role-{world:?}"));
        let mut op = operator();
        let mut ra = SessionState::default();
        assert!(ra.bind_resolution_tenant("alice"));
        ra.bind_role_ids(2, 2);
        ra.allow_ddl();
        let ddl = "CREATE SCHEMA s AUTHORIZATION rb";
        if world == World::Oracle {
            core.execute_sql_in_session(&ctx("alice"), &mut op, ddl)
                .expect("oracle schema");
        }
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut ra, &mut txn, "BEGIN");
        let mut out = Vec::new();
        if world == World::Target {
            let r = tx_as(&core, "alice", &mut ra, &mut txn, ddl);
            out.push(verdict(&r));
        }
        for q in [
            "SET search_path = s, public",
            "SELECT id, body FROM t ORDER BY id",
            "SELECT id FROM s.t",
        ] {
            let r = tx_as(&core, "alice", &mut ra, &mut txn, q);
            out.push(format!("{} [{:?}]", verdict(&r), txn.status()));
            if txn.status() == engine::sql::transaction::TransactionStatus::Failed {
                break;
            }
        }
        out
    };
    // 文言の `s.t` が `t` と出る差は表示用の逆引きの差（`sql3748_matrix.rs` のコメント）。SQLSTATE と Tx の状態は一致させる。
    let oracle: Vec<String> = run(World::Oracle)
        .iter()
        .map(|l| l.replace("undefined table: s.t", "undefined table: t"))
        .collect();
    let target = run(World::Target);
    // Target の先頭は `CREATE SCHEMA` の応答。以降を比べる。
    assert_eq!(
        oracle,
        target[1..].to_vec(),
        "oracle={oracle:?} target={target:?}"
    );
}

#[allow(dead_code)]
fn _keep_entry_in_scope(_: Entry) {
    let _ = run_world;
}
