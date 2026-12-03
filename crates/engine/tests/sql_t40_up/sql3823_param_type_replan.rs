//! `ALTER COLUMN TYPE` で `$n` の推論型が変わる文を、Parse 時の型で再解析して受理する挙動の結合テスト（Issue #3823。
//! SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md` の「#3823 の実装記録」）。
//!
//! 受理した文は、基準の世界（同じ DDL を COMMIT してから、Parse 時の型を宣言して Parse し直した文）と Describe(S)・
//! Bind・Execute の結果と行が一致する。型の境界（int4 の範囲外・int8 として不正な値・狭める変更）は基準の世界の拒否と
//! 同じになり、行を書かない。COMMIT・ROLLBACK の後に部分適用が残らず、他テナント（bob・carol）の行・SCHEMA・
//! 定義の有無が alice の応答を変えない。

use engine::core::EngineCore;
use engine::sql::params::DeclaredParamType as D;

use crate::sql3745_common::{
    auto_ok, new_core, observe, operator, parse, probe_auto, probe_tx, texts, tx_ok, Ext,
};

const CT: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, ni INTEGER, bt BIGINT)";
const ROWS: &str = "SELECT id, ni, bt FROM t ORDER BY id";

fn world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    auto_ok(&core, "alice", CT);
    auto_ok(
        &core,
        "alice",
        "INSERT INTO t (id, ni, bt) VALUES (1, 5, 7) USING OPERATION_ID 'seed'",
    );
    (core, g)
}

/// `(名前, ALTER, 文, 値, Parse 時の宣言型)`。
type Case = (
    &'static str,
    &'static str,
    &'static str,
    [&'static str; 2],
    [D; 2],
);

const NI: &str = "ALTER TABLE t ALTER COLUMN ni TYPE BIGINT";
const BT: &str = "ALTER TABLE t ALTER COLUMN bt TYPE TEXT";

const ACCEPTED: [Case; 5] = [
    (
        "ni_insert",
        NI,
        "INSERT INTO t (id, ni) VALUES ($1, $2) USING OPERATION_ID 'o1'",
        ["2", "9"],
        [D::Int8, D::Int4],
    ),
    (
        "ni_update",
        NI,
        "UPDATE t SET ni = $1 WHERE id = $2 USING OPERATION_ID 'o1'",
        ["9", "1"],
        [D::Int4, D::Int8],
    ),
    (
        "ni_on_conflict",
        NI,
        "INSERT INTO t (id, ni) VALUES ($1, NULL) ON CONFLICT (id) DO UPDATE SET ni = ni + $2 USING OPERATION_ID 'o1'",
        ["1", "9"],
        [D::Int8, D::Int4],
    ),
    (
        "bt_insert",
        BT,
        "INSERT INTO t (id, bt) VALUES ($1, $2) USING OPERATION_ID 'o1'",
        ["2", "9"],
        [D::Int8, D::Int8],
    ),
    (
        "bt_update",
        BT,
        "UPDATE t SET bt = $1 WHERE id = $2 USING OPERATION_ID 'o1'",
        ["9", "1"],
        [D::Int8, D::Int8],
    ),
];

/// 同じ Tx で Parse → ALTER → 観測（Tx の中の行も取る）。`finish` が `COMMIT` ならその後の確定済みの行、`ROLLBACK`
/// なら取り消し後の行を返す。
fn replay(case: &Case, declared: bool, vals: &[&str], finish: &str) -> (Ext, String, String) {
    let (_, alter, sql, _, decl) = case;
    let (core, _g) = world("sql3823-replay");
    let mut s = operator("alice");
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    let decl: Vec<_> = if declared {
        decl.iter().cloned().map(Some).collect()
    } else {
        vec![]
    };
    let p = parse(&core, &s, &t, sql, &decl).expect("parse");
    tx_ok(&core, "alice", &mut s, &mut t, alter);
    let got = observe(&core, "alice", &mut s, &mut t, &p, &texts(vals));
    let inside = probe_tx(&core, "alice", &mut s, &mut t, ROWS);
    if got.status == "Failed" {
        let _ = crate::sql3745_common::tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    } else {
        tx_ok(&core, "alice", &mut s, &mut t, finish);
    }
    let after = probe_auto(&core, "alice", ROWS);
    (got, inside, after)
}

/// 基準の世界: DDL を COMMIT してから、Parse 時の型を宣言して Parse し直した文。
fn oracle(case: &Case, vals: &[&str], finish: &str) -> (Ext, String, String) {
    let (_, alter, sql, _, decl) = case;
    let (core, _g) = world("sql3823-oracle");
    let mut s = operator("alice");
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut t, alter);
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    let decl: Vec<_> = decl.iter().cloned().map(Some).collect();
    let p = parse(&core, &s, &t, sql, &decl).expect("parse");
    let got = observe(&core, "alice", &mut s, &mut t, &p, &texts(vals));
    let inside = probe_tx(&core, "alice", &mut s, &mut t, ROWS);
    if got.status == "Failed" {
        let _ = crate::sql3745_common::tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    } else {
        tx_ok(&core, "alice", &mut s, &mut t, finish);
    }
    // 基準の世界は DDL が確定済みなので、ROLLBACK は DDL ではなく文の書き込みだけを取り消す。
    let after = probe_auto(&core, "alice", ROWS);
    (got, inside, after)
}

/// 受理した 5 形は、宣言の有無によらず基準の世界と Describe(S)・Bind・Execute・Tx の中の行が一致する。
#[test]
fn accepted_forms_match_the_committed_oracle() {
    for case in &ACCEPTED {
        for declared in [false, true] {
            let label = format!("{}/declared={declared}", case.0);
            let (got, inside, _) = replay(case, declared, &case.3, "ROLLBACK");
            let (want, want_inside, _) = oracle(case, &case.3, "ROLLBACK");
            assert_eq!(got.describe_s, "ok", "{label}");
            assert_eq!(got.bind, "ok", "{label}");
            assert_eq!(got, want, "{label}");
            assert_eq!(inside, want_inside, "{label}");
            assert_ne!(inside, "1,5,7", "{label}: the statement wrote");
        }
    }
}

/// ROLLBACK の後は何も残らず（行・列の型とも）、COMMIT の後は基準の世界の確定結果と一致する。
#[test]
fn rollback_leaves_nothing_and_commit_matches_the_oracle() {
    for case in &ACCEPTED {
        let label = case.0;
        let (_, _, after_rollback) = replay(case, true, &case.3, "ROLLBACK");
        assert_eq!(after_rollback, "1,5,7", "{label}");
        let (_, _, after_commit) = replay(case, true, &case.3, "COMMIT");
        // 基準の世界は DDL を確定済みなので、COMMIT した結果は同じ文を流した後の行になる。
        let (_, _, want) = oracle(case, &case.3, "COMMIT");
        assert_eq!(after_commit, want, "{label}");
    }
}

/// 型の境界。Parse 時の型で検証し、新しい型の広さで通さない。基準の世界と同じ拒否で、行を書かない。
#[test]
fn values_outside_the_parse_time_type_are_rejected_like_the_oracle() {
    // INTEGER から BIGINT へ拡がる列へ、int4 の範囲外の値。
    let (got, inside, _) = replay(&ACCEPTED[0], true, &["2", "3000000000"], "ROLLBACK");
    let (want, want_inside, _) = oracle(&ACCEPTED[0], &["2", "3000000000"], "ROLLBACK");
    assert_ne!(got.execute, "ok");
    assert_eq!(got, want);
    assert_eq!(inside, want_inside);
    assert_eq!(inside, "1,5,7");
    // 宣言なしの Parse でも同じ（Parse 時の型は int4 のまま）。
    let (got2, inside2, _) = replay(&ACCEPTED[0], false, &["2", "3000000000"], "ROLLBACK");
    assert_eq!(got2, want);
    assert_eq!(inside2, "1,5,7");
    // BIGINT から TEXT へ変わる列へ、int8 として不正な値。
    let (got3, inside3, _) = replay(&ACCEPTED[3], true, &["2", "abc"], "ROLLBACK");
    let (want3, want_inside3, _) = oracle(&ACCEPTED[3], &["2", "abc"], "ROLLBACK");
    assert_eq!(got3.execute, "skipped");
    assert_eq!(got3, want3);
    assert_eq!(inside3, want_inside3);
    assert_eq!(inside3, "1,5,7");
}

/// 狭める変更。DDL の窓（ALTER の後）で int8 として Parse した文を、`ROLLBACK TO`（ALTER の前）の後に流す。INTEGER の列へ
/// 入る値は受理し、int4 の範囲外の値は行を書かない。基準の世界は INTEGER のままの表へ int8 を宣言して Parse した文。
#[test]
fn narrowing_after_rollback_to_matches_the_oracle() {
    let sql = "INSERT INTO t (id, ni) VALUES ($1, $2) USING OPERATION_ID 'o1'";
    for (vals, rows_inside) in [
        (["2", "9"], "1,5,7;2,9,NULL"),
        (["2", "3000000000"], "1,5,7"),
    ] {
        let (core, _g) = world("sql3823-narrow");
        let mut s = operator("alice");
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT sp");
        tx_ok(&core, "alice", &mut s, &mut t, NI);
        let p = parse(&core, &s, &t, sql, &[Some(D::Int8), Some(D::Int8)]).expect("parse");
        tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
        let got = observe(&core, "alice", &mut s, &mut t, &p, &texts(&vals));
        if got.status != "Failed" {
            let inside = probe_tx(&core, "alice", &mut s, &mut t, ROWS);
            assert_eq!(inside, rows_inside, "{vals:?}");
        }
        // 基準の世界。
        let (core2, _g2) = world("sql3823-narrow-oracle");
        let mut s2 = operator("alice");
        let mut t2 = core2.new_session_transaction();
        tx_ok(&core2, "alice", &mut s2, &mut t2, "BEGIN");
        let p2 = parse(&core2, &s2, &t2, sql, &[Some(D::Int8), Some(D::Int8)]).expect("parse");
        let want = observe(&core2, "alice", &mut s2, &mut t2, &p2, &texts(&vals));
        assert_eq!(got, want, "{vals:?}");
        if got.status != "Failed" {
            tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
        }
        assert_eq!(probe_auto(&core, "alice", ROWS), "1,5,7", "{vals:?}");
    }
}

/// bob・carol が同じキーの行と同名の SCHEMA `s`・表 `s.t` を持つ世界と何も持たない世界で、alice の受理した文の応答（段・
/// タグ・状態・行）が一致し、他テナントの行は書き換わらない。
#[test]
fn other_tenants_never_change_alices_accepted_answer() {
    fn run(others: bool) -> Vec<String> {
        let (core, _g) = world("sql3823-tenants");
        if others {
            for (tenant, n) in [("bob", 200), ("carol", 300)] {
                auto_ok(
                    &core,
                    tenant,
                    &format!(
                        "INSERT INTO t (id, ni, bt) VALUES (1, {n}, {n}) USING OPERATION_ID '{tenant}1'"
                    ),
                );
                auto_ok(&core, tenant, "CREATE SCHEMA s");
                auto_ok(
                    &core,
                    tenant,
                    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, ni INTEGER)",
                );
            }
        }
        let mut out = Vec::new();
        for case in &ACCEPTED {
            let mut s = operator("alice");
            let mut t = core.new_session_transaction();
            tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
            let p = parse(&core, &s, &t, case.2, &[]).expect("parse");
            tx_ok(&core, "alice", &mut s, &mut t, case.1);
            out.push(format!(
                "{:?}",
                observe(&core, "alice", &mut s, &mut t, &p, &texts(&case.3))
            ));
            out.push(probe_tx(&core, "alice", &mut s, &mut t, ROWS));
            tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
        }
        // 他テナントにだけ在る SCHEMA を指す文は、誰も持たない世界と同じ拒否。
        let mut s = operator("alice");
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        out.push(
            parse(
                &core,
                &s,
                &t,
                "INSERT INTO s.t (id, ni) VALUES ($1, $2) USING OPERATION_ID 'x1'",
                &[],
            )
            .err()
            .unwrap_or_else(|| "parsed".to_string()),
        );
        if others {
            for tenant in ["bob", "carol"] {
                let n = if tenant == "bob" {
                    "1,200,200"
                } else {
                    "1,300,300"
                };
                assert_eq!(probe_auto(&core, tenant, ROWS), n, "{tenant}");
            }
        }
        out
    }
    let with = run(true);
    let without = run(false);
    assert_eq!(with, without);
    assert!(
        with.last().is_some_and(|l| l.starts_with("3F000")),
        "{with:?}"
    );
}
