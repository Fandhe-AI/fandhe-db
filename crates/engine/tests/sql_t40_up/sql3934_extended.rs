//! DDL 済みの明示 Tx で `CREATE TABLE ... AS` を拡張クエリ（Parse・Describe・Bind・Execute）で流す経路の結合テスト
//! （SQL-52・SQL-80・WIRE-16 のポインタ、Issue #3934。設計記録: `docs/design/explicit-transaction.md`「#3934 の実装記録」）。
//!
//! wire 順の経路は受理し、結果・件数・SQLSTATE は「同じ DDL を autocommit で先に確定させた世界」（オラクル）と簡易クエリに一致する。
//! Bind の後に DDL が入った portal と、版の刻印を持たない生の `ParsedSql` は意図的に閉じたままにする。

use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::TransactionStatus;
use engine::sql::SqlOutcome;

use crate::sql3744_owner_equivalent_extended_after_ddl::wire_ext;
use crate::sql3934_common::*;

const STALE_PORTAL: &str = "not supported inside an explicit transaction: the portal was bound before DDL in this transaction; bind it again";
const RAW_PARSED: &str = "not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";

fn bound_session() -> SessionState {
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    s
}

/// DDL ごとの (名前, DDL 列, CTAS)。`sql3860` の集合と同じ種類を含む。
fn cases() -> Vec<(&'static str, Vec<&'static str>, &'static str)> {
    vec![
        (
            "new-table",
            vec![
                "CREATE TABLE fresh (id BIGINT PRIMARY KEY, n INTEGER)",
                "INSERT INTO fresh (id, n) VALUES (7, 70), (8, 80)",
            ],
            "CREATE TABLE dst AS SELECT id, n FROM fresh",
        ),
        (
            "add-column",
            vec![
                "ALTER TABLE src ADD COLUMN extra INTEGER DEFAULT 5",
                "UPDATE src SET extra = a + 1",
            ],
            "CREATE TABLE dst AS SELECT id, extra FROM src",
        ),
        (
            "enum",
            vec![
                "CREATE TYPE mood AS ENUM ('happy', 'sad')",
                "CREATE TABLE feel (id BIGINT PRIMARY KEY, m mood)",
                "INSERT INTO feel (id, m) VALUES (1, 'happy')",
            ],
            "CREATE TABLE dst AS SELECT id, m FROM feel",
        ),
        (
            "index",
            vec!["CREATE INDEX src_a ON src (a)"],
            "CREATE TABLE dst AS SELECT id, a FROM src WHERE a > 10",
        ),
        (
            "ctas-chain",
            vec!["CREATE TABLE first_t AS SELECT id, a FROM src"],
            "CREATE TABLE dst AS SELECT id, a FROM first_t",
        ),
        (
            "aggregate",
            vec!["CREATE TABLE fresh (id BIGINT PRIMARY KEY, n INTEGER)"],
            "CREATE TABLE dst AS SELECT COUNT(*) AS c FROM src",
        ),
        (
            "schema-target",
            vec!["CREATE TABLE s.x (id BIGINT)"],
            "CREATE TABLE s.dst AS SELECT id FROM src",
        ),
        (
            "tx-table-into-schema",
            vec![
                "CREATE TABLE fresh (id BIGINT PRIMARY KEY)",
                "INSERT INTO fresh VALUES (9)",
            ],
            "CREATE TABLE s.dst AS SELECT id FROM fresh",
        ),
    ]
}

fn target_of(ctas: &str) -> &'static str {
    if ctas.contains("s.dst") {
        "s.dst"
    } else {
        "dst"
    }
}

/// DDL を積んだ Tx で `ctas` を `ext`（拡張クエリ）または簡易クエリで流した結果の表示と、COMMIT 後の表の内容。
fn in_tx(label: &str, ddls: &[&str], ctas: &str, ext: bool) -> (String, String) {
    let (core, _g) = world(label, None);
    let mut s = bound_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    for d in ddls {
        tx_ok(&core, "alice", &mut s, &mut t, d);
    }
    let r = if ext {
        wire_ext(&core, "alice", &mut s, &mut t, ctas, 1)
    } else {
        tx(&core, "alice", &mut s, &mut t, ctas)
    };
    let shown = show(&r, &t);
    let ok = r.is_ok();
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        if ok { "COMMIT" } else { "ROLLBACK" },
    );
    (shown, dump(&core, "alice", target_of(ctas)))
}

/// 基準: 同じ DDL を autocommit で確定させた世界の、DDL を積んでいない Tx。
fn oracle(label: &str, ddls: &[&str], ctas: &str, ext: bool) -> (String, String) {
    let (core, _g) = world(label, None);
    for d in ddls {
        auto_ok(&core, "alice", d);
    }
    let mut s = bound_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    let r = if ext {
        wire_ext(&core, "alice", &mut s, &mut t, ctas, 1)
    } else {
        tx(&core, "alice", &mut s, &mut t, ctas)
    };
    let shown = show(&r, &t);
    let ok = r.is_ok();
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        if ok { "COMMIT" } else { "ROLLBACK" },
    );
    (shown, dump(&core, "alice", target_of(ctas)))
}

/// 拡張クエリの CTAS は、DDL の種類を問わず基準・簡易クエリと同じ件数・同じ表を作る。
#[test]
fn extended_ctas_after_each_kind_of_ddl_matches_the_oracle() {
    for (name, ddls, ctas) in cases() {
        let want = oracle(&format!("sql3934-ext-o-{name}"), &ddls, ctas, true);
        assert!(want.0.starts_with("ok CTAS"), "{name}: {}", want.0);
        let got = in_tx(&format!("sql3934-ext-x-{name}"), &ddls, ctas, true);
        assert_eq!(got, want, "{name}: extended vs oracle");
        let simple = in_tx(&format!("sql3934-ext-s-{name}"), &ddls, ctas, false);
        assert_eq!(simple, want, "{name}: simple vs oracle");
    }
}

/// 消えた表・列・名前の衝突は、基準と同じ SQLSTATE・文言で、Tx は Failed になり何も残さない。
#[test]
fn extended_vanished_and_colliding_names_match_the_oracle() {
    for (name, ddl, ctas, want_code) in [
        (
            "dropped-table",
            "DROP TABLE src",
            "CREATE TABLE dst AS SELECT id FROM src",
            "42P01",
        ),
        (
            "dropped-column",
            "ALTER TABLE src DROP COLUMN a",
            "CREATE TABLE dst AS SELECT a FROM src",
            "42703",
        ),
        (
            "name-collision",
            "CREATE TABLE dst (n INTEGER)",
            "CREATE TABLE dst AS SELECT id FROM src",
            "42P07",
        ),
    ] {
        let want = oracle(&format!("sql3934-van-o-{name}"), &[ddl], ctas, true);
        assert!(want.0.starts_with(want_code), "{name}: {}", want.0);
        assert!(want.0.ends_with("[Failed]"), "{name}");
        let got = in_tx(&format!("sql3934-van-x-{name}"), &[ddl], ctas, true);
        assert_eq!(got.0, want.0, "{name}");
    }
}

/// Describe は NoData で本体を実行しない。Describe だけの Tx を ROLLBACK しても表はできない。
#[test]
fn extended_describe_is_no_data_and_does_not_execute() {
    let (core, _g) = world("sql3934-describe", None);
    let mut s = bound_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE early (n INTEGER)",
    );
    let prepared = core
        .parse_sql_prepared_with_declared_in_txn(
            &s,
            &t,
            "CREATE TABLE dst AS SELECT id FROM src",
            &[],
        )
        .expect("parse");
    let described = core
        .describe_prepared_in_txn(&s, &t, &prepared)
        .expect("describe");
    assert!(described.is_none(), "CTAS describes as NoData");
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(count(&core, "alice", "dst"), Err(MISSING.to_string()));
    assert_eq!(count(&core, "alice", "early"), Err(MISSING.to_string()));
}

/// `ROLLBACK TO` と `ROLLBACK` の後は、DDL・CTAS（拡張クエリ）のどちらの表も残らない。
/// `ROLLBACK TO sp` は単体で検証する。同じ Tx の中で巻き戻された表が見えず（`42P01`。確認の失敗は別のセーブポイントで
/// 回復する）、セーブポイントより前に作った表は残り、COMMIT の後も巻き戻された表は残らない。
#[test]
fn extended_ctas_after_ddl_rolls_back_cleanly() {
    for end in ["ROLLBACK TO sp", "ROLLBACK"] {
        let (core, _g) = world("sql3934-ext-rollback", None);
        let mut s = bound_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            "CREATE TABLE keep (n INTEGER)",
        );
        tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT sp");
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            "CREATE TABLE early (n INTEGER)",
        );
        let out = wire_ext(
            &core,
            "alice",
            &mut s,
            &mut t,
            "CREATE TABLE dst AS SELECT id FROM src",
            1,
        )
        .expect("extended ctas");
        assert_eq!(ctas_rows(&out), Some(2));
        tx_ok(&core, "alice", &mut s, &mut t, end);
        if end == "ROLLBACK" {
            for table in ["dst", "early", "keep"] {
                assert_eq!(count(&core, "alice", table), Err(MISSING.to_string()));
            }
            continue;
        }
        // 同じ Tx の中: 巻き戻された表は見えず、セーブポイントより前の表は見える。
        tx_ok(&core, "alice", &mut s, &mut t, "SELECT COUNT(*) FROM keep");
        for table in ["dst", "early"] {
            tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT probe");
            let err = tx(
                &core,
                "alice",
                &mut s,
                &mut t,
                &format!("SELECT COUNT(*) FROM {table}"),
            )
            .expect_err("rolled back table must be invisible");
            assert_eq!(err.wire_code(), MISSING, "{table}");
            tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO probe");
        }
        tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
        assert_eq!(count(&core, "alice", "keep"), Ok(0));
        for table in ["dst", "early"] {
            assert_eq!(count(&core, "alice", table), Err(MISSING.to_string()));
        }
    }
}

/// 3 テナント: alice の拡張 CTAS は自テナントの行だけを写し、COMMIT 前は他テナントから見えない。
#[test]
fn extended_ctas_after_ddl_does_not_cross_tenants() {
    let (core, _g) = world("sql3934-ext-tenants", None);
    let mut s = bound_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE early (n INTEGER)",
    );
    let out = wire_ext(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE dst AS SELECT id FROM src",
        1,
    )
    .expect("extended ctas");
    assert_eq!(ctas_rows(&out), Some(2));
    for other in ["bob", "carol"] {
        assert_eq!(
            count(&core, other, "dst"),
            Err(MISSING.to_string()),
            "{other}: uncommitted table is invisible"
        );
    }
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
    assert_eq!(ids(&core, "alice", "dst"), Ok(vec![1, 2]));
    for (other, foreign) in [("bob", [1, 2]), ("carol", [1, 2])] {
        if let Ok(rows) = ids(&core, other, "dst") {
            assert!(
                rows.iter().all(|r| !foreign.contains(r)),
                "{other} must not see alice's rows: {rows:?}"
            );
        }
    }
}

/// 開始から Bind の後に DDL が入った portal は意図的に閉じる（固定文言・Failed・痕跡なし）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn portal_bound_before_ddl_is_closed_with_the_fixed_message() {
    let (core, _g) = world(
        "sql3934-stale",
        Some(engine::recovery::required_op_id::LedgerMode::Ledgered),
    );
    let sql = "CREATE TABLE dst AS SELECT id FROM src USING OPERATION_ID 'stale-1'";
    let mut s = bound_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    let prepared = std::sync::Arc::new(
        core.parse_sql_prepared_with_declared_in_txn(&s, &t, sql, &[])
            .expect("parse"),
    );
    let refreshed = core
        .refresh_prepared_in_txn(&s, &t, &prepared)
        .expect("refresh");
    let parsed = core
        .bind_refreshed_in_txn(&s, &t, &refreshed, &[])
        .expect("bind");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE early (n INTEGER)",
    );
    let r = core.execute_prepared_in_txn(&ctx("alice"), &mut s, &mut t, &refreshed, &parsed);
    assert_eq!(show(&r, &t), format!("0A000: {STALE_PORTAL} [Failed]"));
    assert_eq!(t.status(), TransactionStatus::Failed);
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(count(&core, "alice", "dst"), Err(MISSING.to_string()));
    assert!(ledger_absent(&core, "alice", sql));
}

/// 版の刻印を持たない生の `ParsedSql` は、DDL 済みの Tx では意図的に閉じる（fail-closed。wire の経路ではない）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn raw_parsed_sql_is_closed_after_ddl() {
    let (core, _g) = world("sql3934-raw", None);
    let mut s = bound_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE early (n INTEGER)",
    );
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(
            &s,
            "CREATE TABLE dst AS SELECT id FROM src",
            &[],
        )
        .expect("parse");
    let parsed = core.bind_prepared(&prepared, &[]).expect("bind");
    let r: Result<SqlOutcome, SqlSurfaceError> =
        core.execute_parsed_in_txn(&ctx("alice"), &mut s, &mut t, &parsed);
    assert_eq!(show(&r, &t), format!("0A000: {RAW_PARSED} [Failed]"));
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(count(&core, "alice", "dst"), Err(MISSING.to_string()));
}
