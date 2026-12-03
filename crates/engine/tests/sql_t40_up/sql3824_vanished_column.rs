//! DDL 済みの Tx の拡張クエリで、消えた列を指す INSERT・UPDATE の SQLSTATE を PG17 の実測に揃えたことを固定する
//! 結合テスト（Issue #3824。SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md` の「#3824 の実装記録」）。
//!
//! 固定するのは (a) 消え方 4 種 × INSERT・UPDATE × 宣言の有無の Describe(S)・Bind の SQLSTATE と文言（足し直し無しは
//! 固定文言の `42703`、足し直しは `42804`）、(b) 拒否した文が行を書かず、`ROLLBACK TO` で戻した Tx に部分適用が残らない
//! こと、(c) 消えていない型変更（拡がる変更）は従来どおり `0A000` のままで、受理を広げていないこと、(d) 文言が名前を含まず、
//! bob・carol の行・SCHEMA の有無で alice の観測が変わらないこと。

use engine::core::EngineCore;
use engine::sql::params::DeclaredParamType as D;

use crate::sql3737_common::brief;
use crate::sql3745_common::{
    auto_ok, new_core, observe, operator, parse, probe_auto, probe_tx, texts, tx, tx_ok, Ext,
    REFRESH_INCOMPATIBLE as RI, VANISHED_COLUMN,
};

const CT: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, ni INTEGER, k TEXT)";
const INS1: &str = "Insert(InsertOutcome { rows_affected: 1, incremental: None })";

fn world(label: &str, others: bool) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    auto_ok(&core, "alice", CT);
    auto_ok(
        &core,
        "alice",
        "INSERT INTO t (id) VALUES (1) USING OPERATION_ID 'seed'",
    );
    if others {
        for (t, n) in [("bob", 20), ("carol", 30)] {
            auto_ok(
                &core,
                t,
                &format!(
                    "INSERT INTO t (id, ni, k) VALUES (1, {n}, 'kk') USING OPERATION_ID '{t}1'"
                ),
            );
            auto_ok(&core, t, "CREATE SCHEMA s");
            auto_ok(&core, t, "CREATE TABLE s.t (id BIGINT PRIMARY KEY, k TEXT)");
        }
    }
    (core, g)
}

/// 形ごとの `(名前, 列)`。`SAVEPOINT sp` は DDL の前に置く。
const FORMS: [(&str, &str); 4] = [
    ("drop", "k"),
    ("rollback_to", "c"),
    ("drop_readd_bigint", "k"),
    ("rollback_readd_bigint", "c"),
];

fn statements() -> [(&'static str, &'static str, [&'static str; 2], [D; 2]); 2] {
    [
        (
            "insert",
            "INSERT INTO t (id, CC) VALUES ($1, $2) USING OPERATION_ID 'o1'",
            ["2", "x"],
            [D::Int8, D::Text],
        ),
        (
            "update",
            "UPDATE t SET CC = $1 WHERE id = $2 USING OPERATION_ID 'o1'",
            ["x", "1"],
            [D::Text, D::Int8],
        ),
    ]
}

fn mismatch(n: &str) -> String {
    format!(
        "42804: datatype mismatch: parameter {n} of type text cannot be assigned to a column of type bigint"
    )
}

/// 4 形 × INSERT・UPDATE × 宣言の有無。Describe(S)・Bind は同じ SQLSTATE・文言で拒否し、Execute へ進まず、`ROLLBACK TO`
/// で戻した Tx に拒否した文の部分適用が残らない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn vanished_column_forms_are_rejected_with_pg17_sqlstates_and_leave_no_partial_write() {
    for (form, col) in FORMS {
        for (name, tmpl, vals, decl) in statements() {
            for declared in [false, true] {
                let label = format!("{form}/{name}/declared={declared}");
                let sql = tmpl.replace("CC", col);
                let decl: Vec<_> = if declared {
                    decl.iter().cloned().map(Some).collect()
                } else {
                    vec![]
                };
                let (core, _g) = world("sql3824-forms", false);
                let mut s = operator("alice");
                let mut t = core.new_session_transaction();
                tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
                tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT sp");
                if form.starts_with("rollback") {
                    tx_ok(
                        &core,
                        "alice",
                        &mut s,
                        &mut t,
                        "ALTER TABLE t ADD COLUMN c TEXT",
                    );
                }
                let p = parse(&core, &s, &t, &sql, &decl).expect("parse");
                match form {
                    "drop" => {
                        tx_ok(
                            &core,
                            "alice",
                            &mut s,
                            &mut t,
                            "ALTER TABLE t DROP COLUMN k",
                        );
                    }
                    "drop_readd_bigint" => {
                        tx_ok(
                            &core,
                            "alice",
                            &mut s,
                            &mut t,
                            "ALTER TABLE t DROP COLUMN k",
                        );
                        tx_ok(
                            &core,
                            "alice",
                            &mut s,
                            &mut t,
                            "ALTER TABLE t ADD COLUMN k BIGINT",
                        );
                    }
                    "rollback_to" => {
                        tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
                    }
                    _ => {
                        tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
                        tx_ok(
                            &core,
                            "alice",
                            &mut s,
                            &mut t,
                            "ALTER TABLE t ADD COLUMN c BIGINT",
                        );
                    }
                }
                let got = observe(&core, "alice", &mut s, &mut t, &p, &texts(&vals));
                let want = if form.ends_with("readd_bigint") {
                    mismatch(if name == "insert" { "$2" } else { "$1" })
                } else {
                    VANISHED_COLUMN.to_string()
                };
                assert_eq!(
                    got,
                    Ext::of(&want, &want, "skipped", "InTransaction"),
                    "{label}"
                );
                // 名前を含まない（列名・表名・テナント名は文言に出ない）。
                for needle in [" t ", "\"t\"", "alice"] {
                    assert!(!want.contains(needle), "{label}: {needle}");
                }
                assert_eq!(
                    probe_tx(
                        &core,
                        "alice",
                        &mut s,
                        &mut t,
                        "SELECT id FROM t ORDER BY id"
                    ),
                    "1",
                    "{label}"
                );
                // 戻した後の Tx に部分適用は残らず、別の行を書いて COMMIT できる。
                tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
                tx_ok(
                    &core,
                    "alice",
                    &mut s,
                    &mut t,
                    "INSERT INTO t (id, ni) VALUES (7, 70) USING OPERATION_ID 'after'",
                );
                tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
                assert_eq!(
                    probe_auto(&core, "alice", "SELECT id, ni, k FROM t ORDER BY id"),
                    "1,NULL,NULL;7,70,NULL",
                    "{label}"
                );
            }
        }
    }
}

/// 対照。拡がる型変更（消えていない）は Parse 時の型で再解析して受理され（Issue #3823）、消えた列を含まない文も受理される。
/// 消えた列へ `$n` を当てない形（リテラル）は Bind を通り、Execute で `42703`（段の差。行は書かない）。
#[test]
fn controls_keep_the_existing_rejection_and_acceptance() {
    let (core, _g) = world("sql3824-controls", false);
    let mut s = operator("alice");
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    let widen = parse(
        &core,
        &s,
        &t,
        "INSERT INTO t (id, ni) VALUES ($1, $2) USING OPERATION_ID 'w1'",
        &[],
    )
    .expect("parse");
    let id_only = parse(
        &core,
        &s,
        &t,
        "INSERT INTO t (id) VALUES ($1) USING OPERATION_ID 'w2'",
        &[],
    )
    .expect("parse");
    let literal = parse(
        &core,
        &s,
        &t,
        "INSERT INTO t (id, k) VALUES ($1, 'x') USING OPERATION_ID 'w3'",
        &[],
    )
    .expect("parse");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "ALTER TABLE t ALTER COLUMN ni TYPE BIGINT",
    );
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "ALTER TABLE t DROP COLUMN k",
    );
    let a = observe(&core, "alice", &mut s, &mut t, &widen, &texts(&["2", "5"]));
    assert_eq!(a, Ext::of("ok", "ok", INS1, "InTransaction"));
    let b = observe(&core, "alice", &mut s, &mut t, &id_only, &texts(&["3"]));
    assert_eq!(b, Ext::of("ok", "ok", INS1, "InTransaction"));
    let c = observe(&core, "alice", &mut s, &mut t, &literal, &texts(&["4"]));
    assert_eq!(
        c,
        Ext::of("ok", "ok", "42703: column does not exist: k", "Failed")
    );
    let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(
        probe_auto(&core, "alice", "SELECT id FROM t ORDER BY id"),
        "1"
    );
}

/// 共有 `$1` が 2 つの整数列を参照して 1 つの列へ統合されている文で、片方の列だけを別の型種別へ変えても、列は在るので
/// 消失（固定文言の `42703`）とは診断せず、従来の `0A000` のまま拒否する（統合失敗による `Text` への倒れを消失と誤認しない）。
/// PG17 は再計画して受理する見込みだが、本実装は受理のガード（型の変わった `$n` が 1 つの列型へ再推論できること）に
/// 掛かるため `0A000` のまま（Issue #3823。共有 `$n` を別の型で通す経路を作らない fail-closed）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn shared_param_over_two_columns_is_not_reported_as_vanished() {
    let (core, _g) = new_core("sql3824-shared");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, a INTEGER, b INTEGER)",
    );
    let mut s = operator("alice");
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    let shared = parse(
        &core,
        &s,
        &t,
        "UPDATE u SET a = $1, b = $1 WHERE id = 1 USING OPERATION_ID 'sh1'",
        &[],
    )
    .expect("parse");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "ALTER TABLE u ALTER COLUMN b TYPE TEXT",
    );
    let a = observe(&core, "alice", &mut s, &mut t, &shared, &texts(&["5"]));
    assert_eq!(a, Ext::of(RI, RI, "skipped", "InTransaction"));
    let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
}

/// 3 テナント。bob・carol が同名の表・列・行・SCHEMA を持つ世界と何も持たない世界で、alice の観測（段・文言・状態・行）が
/// 完全に一致し、他テナントの行は書き換わらない。
fn alice_view(core: &EngineCore) -> Vec<String> {
    let mut out = Vec::new();
    let mut s = operator("alice");
    let mut t = core.new_session_transaction();
    tx_ok(core, "alice", &mut s, &mut t, "BEGIN");
    let ins = parse(
        core,
        &s,
        &t,
        "INSERT INTO t (id, k) VALUES ($1, $2) USING OPERATION_ID 'v1'",
        &[],
    )
    .expect("parse");
    let upd = parse(
        core,
        &s,
        &t,
        "UPDATE t SET k = $1 WHERE id = $2 USING OPERATION_ID 'v2'",
        &[],
    )
    .expect("parse");
    tx_ok(core, "alice", &mut s, &mut t, "ALTER TABLE t DROP COLUMN k");
    out.push(format!(
        "{:?}",
        observe(core, "alice", &mut s, &mut t, &ins, &texts(&["1", "x"]))
    ));
    out.push(format!(
        "{:?}",
        observe(core, "alice", &mut s, &mut t, &upd, &texts(&["x", "1"]))
    ));
    for sql in [
        "INSERT INTO s.t (id, k) VALUES ($1, $2) USING OPERATION_ID 'v3'",
        "UPDATE s.t SET k = $1 WHERE id = $2 USING OPERATION_ID 'v3'",
    ] {
        match parse(core, &s, &t, sql, &[]) {
            Ok(p) => out.push(format!(
                "{sql} => {:?}",
                observe(core, "alice", &mut s, &mut t, &p, &texts(&["1", "2"]))
            )),
            Err(e) => out.push(format!("{sql} => PARSE {e}")),
        }
    }
    let simple = tx(
        core,
        "alice",
        &mut s,
        &mut t,
        "INSERT INTO t (id, k) VALUES (9, 'x') USING OPERATION_ID 'v4'",
    );
    out.push(brief(&simple));
    let _ = tx(core, "alice", &mut s, &mut t, "ROLLBACK");
    out.push(probe_auto(core, "alice", "SELECT id FROM t ORDER BY id"));
    out
}

#[test]
fn other_tenants_never_change_alices_vanished_column_answer() {
    let (with, _g1) = world("sql3824-with", true);
    let (without, _g2) = world("sql3824-without", false);
    let a = alice_view(&with);
    let b = alice_view(&without);
    assert_eq!(a, b);
    let missing = "3F000: schema does not exist: s";
    let vanished = format!(
        "{:?}",
        Ext::of(VANISHED_COLUMN, VANISHED_COLUMN, "skipped", "InTransaction")
    );
    let want = vec![
        vanished.clone(),
        vanished,
        format!(
            "INSERT INTO s.t (id, k) VALUES ($1, $2) USING OPERATION_ID 'v3' => PARSE {missing}"
        ),
        format!("UPDATE s.t SET k = $1 WHERE id = $2 USING OPERATION_ID 'v3' => PARSE {missing}"),
        "42703: column does not exist: k".to_string(),
        "1".to_string(),
    ];
    assert_eq!(a, want);
    // 他テナントの行は alice の拒否・失敗で書き換わらない。
    for (t, n) in [("bob", "20"), ("carol", "30")] {
        assert_eq!(
            probe_auto(&with, t, "SELECT id, ni, k FROM t ORDER BY id"),
            format!("1,{n},kk")
        );
    }
    // 固定文言は他テナントの名前・行の値を含まない。
    for needle in ["bob", "carol", "kk"] {
        assert!(!VANISHED_COLUMN.contains(needle), "{needle}");
    }
}
