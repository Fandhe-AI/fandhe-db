//! `dropped` の Tx（表・索引・ビューを DROP した明示 Tx）の簡易クエリ `COPY` が、セッションの一時表を相手にしても受理され、
//! 同じ DDL を autocommit で先に確定させた世界（DDL を積まない Tx）と一致することの専用テスト（Issue #4047。SQL-80 のポインタ。
//! 設計記録: `docs/design/explicit-transaction.md` の「#4047 の実装記録」）。
//!
//! 一時表はセッションごとで、`sql3737_common::run_script_ddl` は終端後の probe を新しいセッションで読むため見えない。
//! そのため本ファイルは同じセッションで終端後に autocommit で読む。越境として、alice の別セッション・bob・carol が同名の一時表を
//! 持っても、alice の結果にも他セッションの一時表の中身にも影響せず、別セッションから alice の一時表は見えない。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;

use crate::sql3737_common::{copy_in, probe_in_tx, rows_text};
use crate::sql3737_txn_update_delete_triggers::{
    auto, ctx, ddl_session, ddl_session_for, new_core, tx_ok, SETUP,
};

const DROP_PREP: [&str; 4] = [
    "CREATE TABLE dx (k INTEGER)",
    "CREATE TABLE dw (k INTEGER)",
    "CREATE INDEX dix ON dx (k)",
    "CREATE VIEW dv AS SELECT k FROM dw",
];
const DROPS: [&str; 3] = ["DROP TABLE dx", "DROP INDEX dix", "DROP VIEW dv"];
const READ_TT: &str = "SELECT a, b FROM tt ORDER BY a";

/// 同じセッションの autocommit の読み。
fn read_auto(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> String {
    match core.execute_sql_in_session(&ctx(tenant), s, sql) {
        Ok(SqlOutcome::Query(q)) => rows_text(&q),
        Ok(other) => format!("{other:?}"),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// 世界を組み、`stmts`（`COPY` は簡易クエリで流す）を 1 本の Tx で順に流し、終端の後に同じセッションで一時表を読む。
/// `others` が真なら別セッションと bob・carol も同名の一時表を持つ。戻り値は（各文の観測、終端後の観測）。
fn run(
    label: &str,
    drop: &str,
    ddl_in_tx: bool,
    others: bool,
    stmts: &[&str],
    end: &str,
) -> (Vec<String>, Vec<String>) {
    let (core, _g) = new_core(&format!("sql4047t-{label}-{ddl_in_tx}-{others}-{end}"));
    let mut s = ddl_session();
    for q in SETUP.iter().copied().chain(DROP_PREP).chain([
        "CREATE TEMP TABLE tt (a INTEGER, b TEXT)",
        "INSERT INTO tt (a, b) VALUES (1, 'x')",
    ]) {
        auto(&core, "alice", &mut s, q);
    }
    // 他セッション・他テナントの同名の一時表（中身は alice と別）。
    let mut peers: Vec<(&str, SessionState)> = Vec::new();
    if others {
        peers.push(("alice", ddl_session()));
        for tenant in ["bob", "carol"] {
            peers.push((tenant, ddl_session_for(tenant)));
        }
        for (tenant, p) in peers.iter_mut() {
            for q in [
                "CREATE TEMP TABLE tt (a INTEGER, b TEXT)",
                "INSERT INTO tt (a, b) VALUES (99, 'peer')",
            ] {
                auto(&core, tenant, p, q);
            }
        }
    }
    if !ddl_in_tx {
        auto(&core, "alice", &mut s, drop);
    }
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    if ddl_in_tx {
        tx_ok(&core, "alice", &mut s, &mut t, drop);
    }
    let mut seen = Vec::new();
    for q in stmts {
        let shown = if q.starts_with("COPY ") {
            copy_in(&core, "alice", &mut s, &mut t, q)
        } else if q.starts_with("SELECT") {
            probe_in_tx(&core, &mut s, &mut t, q)
        } else {
            tx_ok(&core, "alice", &mut s, &mut t, q);
            q.to_string()
        };
        seen.push(format!("{shown} [{:?}]", t.status()));
    }
    // `Failed` の Tx は COMMIT できない（`25P02`）ので ROLLBACK で閉じる。
    let end = if t.status() == engine::sql::transaction::TransactionStatus::Failed {
        "ROLLBACK"
    } else {
        end
    };
    tx_ok(&core, "alice", &mut s, &mut t, end);
    let mut after = vec![read_auto(&core, "alice", &mut s, READ_TT)];
    for (tenant, p) in peers.iter_mut() {
        after.push(format!(
            "{tenant}: {}",
            read_auto(&core, tenant, p, "SELECT a, b FROM tt ORDER BY a")
        ));
    }
    // 別セッション（一時表を作っていない）からは alice の一時表が見えない。
    after.push(read_auto(&core, "alice", &mut ddl_session(), READ_TT));
    (seen, after)
}

fn both(
    label: &str,
    drop: &str,
    others: bool,
    stmts: &[&str],
    end: &str,
) -> (Vec<String>, Vec<String>) {
    let want = run(label, drop, false, others, stmts, end);
    let got = run(label, drop, true, others, stmts, end);
    assert_eq!(got, want, "{label}: dropped Tx vs committed-DDL oracle");
    got
}

/// 3 種の DROP × `COPY FROM`・`COPY TO`・集計形・csv。受理され、基準の世界と一致する。
#[test]
fn temp_table_copy_forms_match_oracle() {
    for (i, drop) in DROPS.iter().enumerate() {
        for end in ["COMMIT", "ROLLBACK"] {
            let (seen, after) = both(
                &format!("f{i}"),
                drop,
                false,
                &[
                    "COPY tt (a, b) FROM STDIN\n2\ty\n3\tz\n",
                    "COPY tt TO STDOUT",
                    "COPY (SELECT count(*) FROM tt) TO STDOUT",
                    "COPY tt TO STDOUT WITH (FORMAT csv, HEADER)",
                    "SELECT a, b FROM tt ORDER BY a",
                ],
                end,
            );
            assert_eq!(seen[0], "COPY 2 [InTransaction]", "{drop} {end}: {seen:?}");
            assert!(seen[1].contains("COPY 3 "), "{seen:?}");
            assert!(seen[1].contains("[1,x;2,y;3,z]"), "{seen:?}");
            assert!(seen[2].contains("[3]"), "{seen:?}");
            assert!(seen[3].contains("COPY 3 "), "{seen:?}");
            assert_eq!(seen[4], "1,x;2,y;3,z [InTransaction]", "{seen:?}");
            // 一時表はセッションの書き込み Tx に積まれ、COMMIT で確定し、ROLLBACK で取り消される。
            let want = if end == "COMMIT" {
                "1,x;2,y;3,z"
            } else {
                "1,x"
            };
            assert_eq!(after[0], want, "{drop} {end}");
            // 別セッションから alice の一時表は見えない。
            assert!(after[1].starts_with("42P01"), "{after:?}");
        }
    }
}

/// 巻き戻し: DDL の後の SAVEPOINT への `ROLLBACK TO`・失敗後の復帰・積み直しが基準の世界と一致する。
#[test]
fn temp_table_rewind_forms_match_oracle() {
    for end in ["COMMIT", "ROLLBACK"] {
        let (seen, after) = both(
            "rw",
            "DROP TABLE dx",
            false,
            &[
                "SAVEPOINT sp",
                "COPY tt (a, b) FROM STDIN\n2\ty\n",
                "SELECT a, b FROM tt ORDER BY a",
                "ROLLBACK TO sp",
                "SELECT a, b FROM tt ORDER BY a",
                "COPY tt (a, b) FROM STDIN\nnot-an-int\tz\n",
                "ROLLBACK TO sp",
                "COPY tt (a, b) FROM STDIN\n4\tw\n",
            ],
            end,
        );
        assert_eq!(seen[2], "1,x;2,y [InTransaction]", "{seen:?}");
        assert_eq!(seen[4], "1,x [InTransaction]", "{seen:?}");
        assert!(
            seen[5].starts_with("22P02") && seen[5].ends_with("[Failed]"),
            "{seen:?}"
        );
        assert_eq!(seen[7], "COPY 1 [InTransaction]", "{seen:?}");
        assert_eq!(after[0], if end == "COMMIT" { "1,x;4,w" } else { "1,x" });
    }
}

/// 越境: alice の別セッション・bob・carol が同名の一時表を持っても、alice の結果は変わらず、他セッションの中身も変わらない。
#[test]
fn temp_tables_of_other_sessions_and_tenants_are_isolated() {
    let stmts = [
        "COPY tt (a, b) FROM STDIN\n2\ty\n",
        "COPY tt TO STDOUT",
        "SELECT a, b FROM tt ORDER BY a",
    ];
    let (seen, after) = both("iso", "DROP TABLE dx", true, &stmts, "COMMIT");
    let (seen0, after0) = both("iso0", "DROP TABLE dx", false, &stmts, "COMMIT");
    assert_eq!(seen, seen0, "other temp tables must not show");
    assert_eq!(after[0], "1,x;2,y");
    assert_eq!(after[0], after0[0]);
    assert_eq!(after[1], "alice: 99,peer");
    assert_eq!(after[2], "bob: 99,peer");
    assert_eq!(after[3], "carol: 99,peer");
}
