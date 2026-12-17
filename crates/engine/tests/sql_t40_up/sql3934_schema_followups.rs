//! SCHEMA 配下を作成先にする Tx 内 `CREATE TABLE ... AS` の積み残し（暗黙 Tx・Tx の再オープン・`operation_id` 付きの no-op）と、
//! 同じ Tx の `GRANT` の後の CTAS（SQL-52・SQL-80・WIRE-16 のポインタ、Issue #3934。
//! 設計記録: `docs/design/explicit-transaction.md`「#3934 の実装記録」）。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::TransactionStatus;
use engine::sql::SqlOutcome;

use crate::sql3744_owner_equivalent_extended_after_ddl::wire_ext;
use crate::sql3934_common::*;

fn bound_session() -> SessionState {
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    s
}

fn skipped(o: &SqlOutcome) -> bool {
    match o {
        SqlOutcome::CreateTableAs(c) => c.skipped(),
        other => panic!("expected CreateTableAs, got {other:?}"),
    }
}

/// 暗黙 Tx: 修飾名・`search_path` の未修飾名の作成先が COMMIT で `s` に残り、public には作られない。
/// 暗黙 Tx の終了後の次の Tx に DDL の印は持ち越されず、拡張クエリの読み取り・CTAS が受理される。
#[test]
fn implicit_transaction_commits_the_schema_target_and_carries_no_marks() {
    for (pre, sql, want) in [
        (
            None,
            "CREATE TABLE s.dst AS SELECT id FROM src USING OPERATION_ID 'imp-q'",
            vec![1, 2],
        ),
        (
            Some("SET search_path TO s"),
            "CREATE TABLE dst AS SELECT id FROM src USING OPERATION_ID 'imp-u'",
            vec![101],
        ),
    ] {
        let (core, _g) = world("sql3934-implicit-commit", None);
        let mut s = bound_session();
        let mut t = core.new_session_transaction();
        core.begin_implicit_transaction(&mut t, &s).expect("begin");
        if let Some(pre) = pre {
            tx_ok(&core, "alice", &mut s, &mut t, pre);
        }
        let out = tx_ok(&core, "alice", &mut s, &mut t, sql);
        assert_eq!(ctas_rows(&out), Some(want.len() as u64), "{sql}");
        t.commit_implicit(&mut s).expect("commit");
        assert_eq!(ids(&core, "alice", "s.dst"), Ok(want.clone()), "{sql}");
        assert_eq!(
            ids(&core, "alice", "dst"),
            Err(MISSING.to_string()),
            "{sql}"
        );
        // 次の Tx（拡張クエリ）は DDL 済みの扱いにならない。
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        let read = wire_ext(&core, "alice", &mut s, &mut t, "SELECT id FROM s.dst", 1);
        assert!(read.is_ok(), "{sql}: {}", show(&read, &t));
        let next = wire_ext(
            &core,
            "alice",
            &mut s,
            &mut t,
            "CREATE TABLE s.dst2 AS SELECT id FROM s.src",
            1,
        );
        assert!(next.is_ok(), "{sql}: {}", show(&next, &t));
        tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    }
}

/// 暗黙 Tx: 後続の文が失敗して abort すると、SCHEMA 配下の表・先行の INSERT・台帳（両方の `operation_id`）が残らない。
#[test]
fn implicit_transaction_abort_leaves_no_table_row_or_ledger() {
    let (core, _g) = world("sql3934-implicit-abort", None);
    let ins = "INSERT INTO src (id, a, t) VALUES (88, 1, 'x') USING OPERATION_ID 'imp-ins'";
    let ctas = "CREATE TABLE s.dst AS SELECT id FROM src USING OPERATION_ID 'imp-ctas'";
    let mut s = bound_session();
    let mut t = core.new_session_transaction();
    core.begin_implicit_transaction(&mut t, &s).expect("begin");
    tx_ok(&core, "alice", &mut s, &mut t, ins);
    let out = tx_ok(&core, "alice", &mut s, &mut t, ctas);
    assert_eq!(ctas_rows(&out), Some(3));
    assert!(tx(
        &core,
        "alice",
        &mut s,
        &mut t,
        "SELECT * FROM no_such_table"
    )
    .is_err());
    t.abort_implicit();
    assert_eq!(ids(&core, "alice", "s.dst"), Err(MISSING.to_string()));
    assert_eq!(ids(&core, "alice", "src"), Ok(vec![1, 2]));
    assert!(ledger_absent(&core, "alice", ctas));
    assert!(ledger_absent(&core, "alice", ins));
    // bob・carol の同名 SCHEMA・表・行は何も変わらない。
    assert_eq!(ids(&core, "bob", "s.dst"), Err(MISSING.to_string()));
    assert_eq!(ids(&core, "bob", "src"), Ok(vec![3]));
}

/// Tx の再オープン: COMMIT・ROLLBACK の後に同じ `SessionTransaction` を使い回しても、DDL の印・SCHEMA 配下の作成の記録は
/// 持ち越されず、拡張クエリが受理される。ROLLBACK した CTAS は同じ `operation_id` で再実行できる。
#[test]
fn reopened_transaction_forgets_the_schema_marks() {
    let (core, _g) = world("sql3934-reopen", None);
    let mut s = bound_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE s.dst AS SELECT id FROM src",
    );
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    let read = wire_ext(&core, "alice", &mut s, &mut t, "SELECT id FROM s.dst", 1);
    assert_eq!(show(&read, &t), "ok SELECT 2 [InTransaction]");
    let out = wire_ext(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE s.dst2 AS SELECT id FROM src",
        1,
    )
    .expect("extended ctas");
    assert_eq!(ctas_rows(&out), Some(2));
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
    assert_eq!(ids(&core, "alice", "s.dst2"), Ok(vec![1, 2]));

    // ROLLBACK の後の再オープン。
    let sql = "CREATE TABLE s.dst3 AS SELECT id FROM src USING OPERATION_ID 'reopen-1'";
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut t, sql);
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(ids(&core, "alice", "s.dst3"), Err(MISSING.to_string()));
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    let again = tx_ok(&core, "alice", &mut s, &mut t, sql);
    assert_eq!(ctas_rows(&again), Some(2), "no 42P07 and no 23505");
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
    assert_eq!(ids(&core, "alice", "s.dst3"), Ok(vec![1, 2]));
    assert_eq!(t.status(), TransactionStatus::Idle);
}

/// `operation_id` 付きの `IF NOT EXISTS` の no-op: DDL の印を立てず（後続の拡張・簡易クエリが受理される）、台帳だけを積む。
/// COMMIT の後の再送は `23505`、別の文の同じ ID は `22023`、ROLLBACK では台帳が残らない。結果は autocommit と一致する。
#[test]
fn schema_target_noop_with_operation_id_records_only_the_ledger() {
    let (core, _g) = world("sql3934-noop", None);
    auto_ok(&core, "alice", "CREATE TABLE s.dst (id BIGINT PRIMARY KEY)");
    let sql = "CREATE TABLE IF NOT EXISTS s.dst AS SELECT id FROM src USING OPERATION_ID 'ine-s'";
    let mut s = bound_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    assert!(skipped(&tx_ok(&core, "alice", &mut s, &mut t, sql)));
    let read = wire_ext(&core, "alice", &mut s, &mut t, "SELECT id FROM s.src", 1);
    assert_eq!(show(&read, &t), "ok SELECT 1 [InTransaction]");
    let simple = tx(&core, "alice", &mut s, &mut t, "SELECT id FROM s.src");
    assert_eq!(show(&simple, &t), "ok SELECT 1 [InTransaction]");
    let ext_ctas = wire_ext(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE s.other AS SELECT id FROM src",
        1,
    );
    assert!(ext_ctas.is_ok(), "{}", show(&ext_ctas, &t));
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");

    // COMMIT した no-op は台帳を残す（`has_writes`）。
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    assert!(skipped(&tx_ok(&core, "alice", &mut s, &mut t, sql)));
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    assert_eq!(code(tx(&core, "alice", &mut s, &mut t, sql)), "23505");
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(code(auto(&core, "alice", sql)), "23505");
    let other = "CREATE TABLE IF NOT EXISTS s.dst AS SELECT a FROM src USING OPERATION_ID 'ine-s'";
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    assert_eq!(code(tx(&core, "alice", &mut s, &mut t, other)), "22023");
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");

    // ROLLBACK した no-op は台帳を残さない。
    let sql2 = "CREATE TABLE IF NOT EXISTS s.dst AS SELECT id FROM src USING OPERATION_ID 'ine-s2'";
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    assert!(skipped(&tx_ok(&core, "alice", &mut s, &mut t, sql2)));
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert!(ledger_absent(&core, "alice", sql2));

    // bob の同じ ID・同名の表は alice の台帳に影響しない（越境しない）。
    auto_ok(&core, "bob", "CREATE TABLE s.dst (id BIGINT PRIMARY KEY)");
    let mut bs = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "bob", &mut bs, &mut t, "BEGIN");
    assert!(skipped(&tx_ok(&core, "bob", &mut bs, &mut t, sql)));
    tx_ok(&core, "bob", &mut bs, &mut t, "ROLLBACK");
}

/// 存在しない SCHEMA への no-op は台帳の照合より前に `3F000`（`23505` にならない）。他テナントにだけある SCHEMA でも同じ応答。
#[test]
fn noop_into_a_missing_schema_is_3f000_before_the_ledger_check() {
    let (core, _g) = world("sql3934-noop-missing", None);
    auto_ok(&core, "alice", "CREATE SCHEMA only_alice");
    auto_ok(&core, "alice", "CREATE TABLE only_alice.d (id BIGINT)");
    auto_ok(&core, "alice", "CREATE TABLE s.dst (id BIGINT PRIMARY KEY)");
    let existing =
        "CREATE TABLE IF NOT EXISTS s.dst AS SELECT id FROM src USING OPERATION_ID 'ine-m'";
    let mut s = bound_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut t, existing);
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
    // `only_alice` は carol に無く、`nos` はどのテナントにも無い。応答は同じ形（SCHEMA 名だけが違う）。
    for (tenant, schema) in [("alice", "nos"), ("carol", "only_alice"), ("carol", "s")] {
        let sql = format!(
            "CREATE TABLE IF NOT EXISTS {schema}.dst AS SELECT id FROM src USING OPERATION_ID 'ine-m'"
        );
        let mut ts = ddl_session();
        assert!(ts.bind_resolution_tenant(tenant));
        for _ in 0..2 {
            let mut t = core.new_session_transaction();
            tx_ok(&core, tenant, &mut ts, &mut t, "BEGIN");
            let r = tx(&core, tenant, &mut ts, &mut t, &sql);
            assert_eq!(
                show(&r, &t),
                format!("3F000: schema does not exist: {schema} [Failed]"),
                "{tenant} {schema}"
            );
            tx_ok(&core, tenant, &mut ts, &mut t, "ROLLBACK");
        }
    }
}

// 権限の DDL（`ra` が `tc`・SCHEMA `sr` を持ち、`rb` へ付与する）の世界。
fn grant_world(label: &str, bob_has_sr: bool) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = world(label, None);
    auto_ok(&core, "alice", "CREATE ROLE ra");
    auto_ok(&core, "alice", "CREATE ROLE rb");
    let mut ra = ra_session();
    for q in [
        "CREATE TABLE tc (n INTEGER)",
        "INSERT INTO tc (n) VALUES (1)",
        "CREATE SCHEMA sr",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut ra, q)
            .unwrap_or_else(|e| panic!("{q}: {e:?}"));
    }
    if bob_has_sr {
        auto_ok(&core, "bob", "CREATE SCHEMA sr");
    }
    (core, g)
}

fn ra_session() -> SessionState {
    let mut s = bound_session();
    s.bind_role_ids(1, 1);
    s
}

const GRANTS: [&str; 3] = [
    "GRANT SELECT ON tc TO rb",
    "GRANT USAGE ON SCHEMA sr TO rb",
    "GRANT CREATE ON SCHEMA sr TO rb",
];

fn ctas_after_grant(core: &EngineCore, grant: &str, target: &str, ext: bool) -> String {
    let mut s = ra_session();
    let mut t = core.new_session_transaction();
    tx_ok(core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(core, "alice", &mut s, &mut t, grant);
    let sql = format!("CREATE TABLE {target} AS SELECT n FROM tc USING OPERATION_ID 'g-1'");
    let r = if ext {
        wire_ext(core, "alice", &mut s, &mut t, &sql, 1)
    } else {
        tx(core, "alice", &mut s, &mut t, &sql)
    };
    let out = show(&r, &t);
    tx_ok(core, "alice", &mut s, &mut t, "ROLLBACK");
    out
}

/// オラクル: `GRANT` を autocommit で先に確定させた世界の、DDL を積んでいない Tx の CTAS。
fn ctas_after_committed_grant(label: &str, grant: &str, target: &str, ext: bool) -> String {
    let (core, _g) = grant_world(label, false);
    let mut s = ra_session();
    core.execute_sql_in_session(&ctx("alice"), &mut s, grant)
        .unwrap_or_else(|e| panic!("{grant}: {e:?}"));
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    let sql = format!("CREATE TABLE {target} AS SELECT n FROM tc USING OPERATION_ID 'g-1'");
    let r = if ext {
        wire_ext(&core, "alice", &mut s, &mut t, &sql, 1)
    } else {
        tx(&core, "alice", &mut s, &mut t, &sql)
    };
    let out = show(&r, &t);
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    out
}

/// 同じ Tx の `GRANT`（表権限・SCHEMA の USAGE・CREATE）の後の CTAS は、作成先（public・SCHEMA 配下）と入口を問わず
/// `GRANT` を先に確定させた世界（オラクル）と同じ応答になり、ROLLBACK の後に表・台帳が残らない（Issue #4347）。
#[test]
fn ctas_after_grant_matches_the_oracle() {
    let (core, _g) = grant_world("sql3934-grant", false);
    for (n, grant) in GRANTS.iter().enumerate() {
        for target in ["dst", "sr.dst"] {
            for ext in [false, true] {
                let got = ctas_after_grant(&core, grant, target, ext);
                let oracle = ctas_after_committed_grant(
                    &format!("sql3934-grant-o{n}-{}-{ext}", target.len()),
                    grant,
                    target,
                    ext,
                );
                assert_eq!(got, oracle, "{grant} / {target} / ext={ext}");
                assert!(got.starts_with("ok CTAS"), "{grant} / {target}: {got}");
                for leak in ["tc", "sr", "rb", "#"] {
                    assert!(!got.contains(&format!(" {leak}")), "{got}");
                }
            }
        }
        // 無い SCHEMA は閉鎖より前の名前解決で `3F000`。
        for ext in [false, true] {
            let got = ctas_after_grant(&core, grant, "nos.dst", ext);
            assert!(
                got.starts_with("3F000: schema does not exist: nos"),
                "{grant} ext={ext}: {got}"
            );
        }
    }
    assert_eq!(count(&core, "alice", "dst"), Err(MISSING.to_string()));
    assert_eq!(count(&core, "alice", "sr.dst"), Err(MISSING.to_string()));
    assert!(ledger_absent(
        &core,
        "alice",
        "CREATE TABLE dst AS SELECT n FROM tc USING OPERATION_ID 'g-1'"
    ));
}

/// 対照: 同じ Tx の `GRANT` の後でも `CREATE TABLE`（通常の DDL）は受理される。拒否は CTAS の許可リストに固有。
#[test]
fn plain_create_table_after_grant_is_accepted() {
    let (core, _g) = grant_world("sql3934-grant-control", false);
    for grant in GRANTS {
        let mut s = ra_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut t, grant);
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            "CREATE TABLE plain (n INTEGER)",
        );
        tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    }
}

/// GRANT の後の拒否の応答は、他テナントの同名 SCHEMA の有無で変わらない（3 テナント）。
#[test]
fn ctas_after_grant_does_not_depend_on_other_tenants() {
    let mut seen = Vec::new();
    for bob_has_sr in [false, true] {
        let (core, _g) = grant_world("sql3934-grant-tenants", bob_has_sr);
        let mut row = Vec::new();
        for grant in GRANTS {
            for target in ["dst", "sr.dst", "nos.dst"] {
                for ext in [false, true] {
                    row.push(ctas_after_grant(&core, grant, target, ext));
                }
            }
        }
        // carol は `sr` を持たないので、同じ文は `3F000`。
        let mut cs = ddl_session();
        assert!(cs.bind_resolution_tenant("carol"));
        let mut t = core.new_session_transaction();
        tx_ok(&core, "carol", &mut cs, &mut t, "BEGIN");
        let r = tx(
            &core,
            "carol",
            &mut cs,
            &mut t,
            "CREATE TABLE sr.dst AS SELECT id FROM src",
        );
        assert_eq!(show(&r, &t), "3F000: schema does not exist: sr [Failed]");
        seen.push(row);
    }
    assert_eq!(seen[0], seen[1]);
}
