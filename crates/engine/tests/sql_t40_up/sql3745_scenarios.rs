//! DDL 済みの Tx の拡張クエリで、列の型が変わった・列が消えた文の現状を固定する結合テスト（Issue #3745。SQL-80 の
//! ポインタ。設計記録: `docs/design/explicit-transaction.md` の「#3745 の実装記録」）。
//!
//! 結果列の型が変わる文、消えた列を指す INSERT・UPDATE（同名の列を別の型で足し直した形を含む）、COMMIT・ROLLBACK の後の
//! autocommit、`ROLLBACK TO` の各形を、拒否の段・SQLSTATE・文言・Tx の状態・行の有無の絶対値で固定する。Parse 時の型で再解析して通す
//! 受理は Issue #3823。engine で Tx を `Failed` にするのは Execute の失敗だけで、Parse・Bind・Describe の拒否は
//! `InTransaction` のまま（wire-server は Sync で `Failed` に落とす。`wire_proto` の `sql3745_txn_param_type_change`）。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::params::DeclaredParamType as D;
use engine::sql::transaction::SessionTransaction;

use crate::sql3737_common::brief;
use crate::sql3745_common::{
    auto_ok, new_core, observe, operator, parse, probe_auto, probe_tx, texts, tx, tx_ok, Ext,
    REFRESH_INCOMPATIBLE as RI, VANISHED_COLUMN,
};

const CT: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, ni INTEGER, st TEXT, bt BIGINT, k TEXT)";
const INS1: &str = "Insert(InsertOutcome { rows_affected: 1, incremental: None })";

fn world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    auto_ok(&core, "alice", CT);
    auto_ok(
        &core,
        "alice",
        "INSERT INTO t (id) VALUES (1) USING OPERATION_ID 'seed'",
    );
    (core, g)
}

fn begin<'a>(core: &'a EngineCore) -> (SessionState, SessionTransaction<'a>) {
    let mut s = operator("alice");
    let mut t = core.new_session_transaction();
    tx_ok(core, "alice", &mut s, &mut t, "BEGIN");
    (s, t)
}

fn ok<'a>(core: &'a EngineCore, s: &mut SessionState, t: &mut SessionTransaction<'a>, sql: &str) {
    tx_ok(core, "alice", s, t, sql);
}

// ---- 結果列の型が変わる文 ----

/// 結果列の型が変わる `SELECT`・`RETURNING` は、Describe(S)・Bind の入口で固定文言の `0A000`。Execute へ進まず、行は
/// 書かれない。再 Parse・再 Bind すれば新しい型で通る。
// intentional: docs/design/explicit-transaction.md
#[test]
fn statements_whose_result_column_type_changed_are_rejected() {
    let cases: [(&str, &[&str]); 4] = [
        ("SELECT ni FROM t", &[]),
        ("SELECT * FROM t", &[]),
        (
            "INSERT INTO t (id, ni) VALUES ($1, $2) RETURNING ni USING OPERATION_ID 'o1'",
            &["2", "5"],
        ),
        (
            "UPDATE t SET st = $1 WHERE id = $2 RETURNING ni USING OPERATION_ID 'o1'",
            &["x", "1"],
        ),
    ];
    for (sql, vals) in cases {
        let (core, _g) = world("sql3745-result-cols");
        let (mut s, mut t) = begin(&core);
        let p = parse(&core, &s, &t, sql, &[]).expect("parse");
        ok(
            &core,
            &mut s,
            &mut t,
            "ALTER TABLE t ALTER COLUMN ni TYPE BIGINT",
        );
        let got = observe(&core, "alice", &mut s, &mut t, &p, &texts(vals));
        assert_eq!(got, Ext::of(RI, RI, "skipped", "InTransaction"), "{sql}");
        // 対照: 再 Parse・再 Bind は新しい型で通る。
        let p2 = parse(&core, &s, &t, sql, &[]).expect("reparse");
        let again = observe(&core, "alice", &mut s, &mut t, &p2, &texts(vals));
        assert_eq!(
            (
                again.describe_s.as_str(),
                again.bind.as_str(),
                again.status.as_str()
            ),
            ("ok", "ok", "InTransaction"),
            "{sql}"
        );
        ok(&core, &mut s, &mut t, "ROLLBACK");
        assert_eq!(
            probe_auto(&core, "alice", "SELECT id, ni FROM t ORDER BY id"),
            "1,NULL",
            "{sql}"
        );
    }
}

/// 型の変わらない列だけを読む文は、別の列の `ALTER COLUMN TYPE` の後も受理される（行・タグの絶対値）。
#[test]
fn statements_reading_only_unchanged_columns_are_accepted() {
    let (core, _g) = world("sql3745-unchanged-cols");
    let (mut s, mut t) = begin(&core);
    let select = parse(&core, &s, &t, "SELECT id, st FROM t", &[]).expect("parse");
    let returning = parse(
        &core,
        &s,
        &t,
        "INSERT INTO t (id, st) VALUES ($1, $2) RETURNING id USING OPERATION_ID 'o1'",
        &[],
    )
    .expect("parse");
    ok(
        &core,
        &mut s,
        &mut t,
        "ALTER TABLE t ALTER COLUMN ni TYPE BIGINT",
    );
    let a = observe(&core, "alice", &mut s, &mut t, &select, &[]);
    assert_eq!(a, Ext::of("ok", "ok", "ROWS [1,NULL]", "InTransaction"));
    let b = observe(
        &core,
        "alice",
        &mut s,
        &mut t,
        &returning,
        &texts(&["2", "x"]),
    );
    assert_eq!(
        b,
        Ext::of("ok", "ok", "RETURNING Insert 1 [2]", "InTransaction")
    );
}

// ---- 消えた列 ----

/// 列の消し方 3 形 + 足し直し。`(名前, 列, 足し直しの型)`。
const VANISH: [(&str, &str); 4] = [
    ("drop", "k"),
    ("rollback_to", "c"),
    ("drop_readd_bigint", "k"),
    ("rollback_readd_bigint", "c"),
];

fn vanish<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    form: &str,
) {
    match form {
        "drop" => ok(core, s, t, "ALTER TABLE t DROP COLUMN k"),
        "drop_readd_bigint" => {
            ok(core, s, t, "ALTER TABLE t DROP COLUMN k");
            ok(core, s, t, "ALTER TABLE t ADD COLUMN k BIGINT");
        }
        "rollback_to" => ok(core, s, t, "ROLLBACK TO sp"),
        _ => {
            ok(core, s, t, "ROLLBACK TO sp");
            ok(core, s, t, "ALTER TABLE t ADD COLUMN c BIGINT");
        }
    }
}

/// 消えた列（`DROP COLUMN`・列を足した後の `ROLLBACK TO`・同名を別の型で足し直した形）を指す INSERT・UPDATE は、
/// 宣言の有無にかかわらず Bind の入口で拒否され、行を書かない（Issue #3824）。足し直しの無い形は PG17 と同じ固定文言の
/// `42703`、同名の列を BIGINT で足し直した形は宣言の有無を問わず型の食い違いの `42804`（PG17 の Bind と一致）。
/// Describe(S) は PG17 が Parse 時の引数 OID で成功するのに対し、本実装は Bind と同じ照合で拒否する（意図的な差）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn insert_and_update_naming_a_vanished_column_are_rejected_and_write_nothing() {
    for (form, col) in VANISH {
        for (name, tmpl, vals, decl) in [
            (
                "insert",
                "INSERT INTO t (id, CC) VALUES ($1, $2) USING OPERATION_ID 'o1'",
                ["2", "x"],
                [Some(D::Int8), Some(D::Text)],
            ),
            (
                "update",
                "UPDATE t SET CC = $1 WHERE id = $2 USING OPERATION_ID 'o1'",
                ["x", "1"],
                [Some(D::Text), Some(D::Int8)],
            ),
        ] {
            for declared in [false, true] {
                let label = format!("{form}/{name}/declared={declared}");
                let sql = tmpl.replace("CC", col);
                let decl: Vec<_> = if declared { decl.to_vec() } else { vec![] };
                let (core, _g) = world("sql3745-vanished");
                let (mut s, mut t) = begin(&core);
                if form.starts_with("rollback") {
                    ok(&core, &mut s, &mut t, "SAVEPOINT sp");
                    ok(&core, &mut s, &mut t, "ALTER TABLE t ADD COLUMN c TEXT");
                }
                let p = parse(&core, &s, &t, &sql, &decl).expect("parse");
                vanish(&core, &mut s, &mut t, form);
                let got = observe(&core, "alice", &mut s, &mut t, &p, &texts(&vals));
                let want = if form.ends_with("readd_bigint") {
                    let n = if name == "insert" { "$2" } else { "$1" };
                    format!("42804: datatype mismatch: parameter {n} of type text cannot be assigned to a column of type bigint")
                } else {
                    VANISHED_COLUMN.to_string()
                };
                assert_eq!(
                    got,
                    Ext::of(&want, &want, "skipped", "InTransaction"),
                    "{label}"
                );
                // Tx の中にも確定済みの状態にも行は書かれない。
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
                ok(&core, &mut s, &mut t, "ROLLBACK");
                assert_eq!(
                    probe_auto(&core, "alice", "SELECT id FROM t ORDER BY id"),
                    "1",
                    "{label}"
                );
            }
        }
    }
}

/// 消えた列を指す INSERT を簡易クエリで流すと `42703`（消えた列）。拡張クエリの Bind も同じ SQLSTATE で拒否する
/// （Issue #3824。文言は固定文言で、列名を含まない。行は書かれない）。
#[test]
fn simple_query_and_reparse_naming_a_vanished_column_fail_with_42703() {
    for (form, col) in [("drop", "k"), ("rollback_to", "c")] {
        let (core, _g) = world("sql3745-vanished-simple");
        let (mut s, mut t) = begin(&core);
        if form == "rollback_to" {
            ok(&core, &mut s, &mut t, "SAVEPOINT sp");
            ok(&core, &mut s, &mut t, "ALTER TABLE t ADD COLUMN c TEXT");
        }
        let p = parse(
            &core,
            &s,
            &t,
            &format!("INSERT INTO t (id, {col}) VALUES ($1, $2) USING OPERATION_ID 'o2'"),
            &[],
        )
        .expect("parse");
        vanish(&core, &mut s, &mut t, form);
        let ext = observe(&core, "alice", &mut s, &mut t, &p, &texts(&["3", "y"]));
        assert_eq!(
            ext,
            Ext::of(VANISHED_COLUMN, VANISHED_COLUMN, "skipped", "InTransaction"),
            "{form}"
        );
        let simple = tx(
            &core,
            "alice",
            &mut s,
            &mut t,
            &format!("INSERT INTO t (id, {col}) VALUES (2, 'x') USING OPERATION_ID 'o1'"),
        );
        assert_eq!(
            brief(&simple),
            format!("42703: column does not exist: {col}"),
            "{form}"
        );
        let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
        assert_eq!(
            probe_auto(&core, "alice", "SELECT id FROM t"),
            "1",
            "{form}"
        );
    }
}

// ---- COMMIT の後の autocommit ----

/// `(DDL, 列, 値, 宣言型)`。
const AFTER_COMMIT: [(&str, &str, [&str; 2], [D; 2]); 4] = [
    (
        "ALTER TABLE t ALTER COLUMN ni TYPE BIGINT",
        "ni",
        ["2", "5"],
        [D::Int8, D::Int4],
    ),
    (
        "ALTER TABLE t ALTER COLUMN bt TYPE TEXT",
        "bt",
        ["2", "5"],
        [D::Int8, D::Int8],
    ),
    (
        "ALTER TABLE t ALTER COLUMN st TYPE BIGINT USING st::BIGINT",
        "st",
        ["2", "abc"],
        [D::Int8, D::Text],
    ),
    (
        "ALTER TABLE t DROP COLUMN k",
        "k",
        ["2", "x"],
        [D::Int8, D::Text],
    ),
];

/// COMMIT の後の autocommit（Tx の版が `None`）で、DDL より前に Parse した文を流した現状。DDL 済みの Tx の中では
/// Bind の入口で拒否されるが、COMMIT の後は再 Parse の照合を受けず、Execute の検証で決まる。
/// - INTEGER から BIGINT へ拡がる INSERT は受理され、行を書く（現状の受理。意図的な差とは記録しない）
/// - BIGINT から TEXT は `22000`、TEXT から BIGINT は `22P02`、列の削除は `42703`。いずれも行を書かない
/// - 列の削除は SQLSTATE が PG17（Bind で `42703`）と一致し、差は段だけ（Issue #3824 の意図的な差）
// intentional: docs/design/explicit-transaction.md
#[test]
fn autocommit_after_commit_runs_a_statement_parsed_before_the_ddl() {
    for (ddl, col, vals, decl) in AFTER_COMMIT {
        for parse_at in ["before_begin", "after_begin"] {
            for declared in [false, true] {
                let label = format!("{col}/{parse_at}/declared={declared}");
                let sql =
                    format!("INSERT INTO t (id, {col}) VALUES ($1, $2) USING OPERATION_ID 'o1'");
                let decl: Vec<_> = if declared {
                    decl.iter().cloned().map(Some).collect()
                } else {
                    vec![]
                };
                let (core, _g) = world("sql3745-after-commit");
                let mut s = operator("alice");
                let mut t = core.new_session_transaction();
                let mut p = None;
                if parse_at == "before_begin" {
                    p = Some(parse(&core, &s, &t, &sql, &decl).expect("parse"));
                }
                ok(&core, &mut s, &mut t, "BEGIN");
                if parse_at == "after_begin" {
                    p = Some(parse(&core, &s, &t, &sql, &decl).expect("parse"));
                }
                let p = p.expect("prepared");
                ok(&core, &mut s, &mut t, ddl);
                // DDL 済みの Tx の中（Issue #3823）。拡がる型変更（ni）と bt は Parse 時の型で再解析して受理し行を書く
                // （後段の COMMIT の後の観測と衝突しないよう、SAVEPOINT へ戻して行を取り消す）。st は `42804`、列の削除は
                // `42703` で Bind の入口で拒否され、行を書かない。
                ok(&core, &mut s, &mut t, "SAVEPOINT sp_inside");
                let inside = observe(&core, "alice", &mut s, &mut t, &p, &texts(&vals));
                match col {
                    "ni" | "bt" => {
                        assert_eq!(
                            inside,
                            Ext::of("ok", "ok", INS1, "InTransaction"),
                            "{label}"
                        )
                    }
                    "st" => {
                        let want = "42804: datatype mismatch: parameter $2 of type text cannot be assigned to a column of type bigint";
                        assert_eq!(
                            inside,
                            Ext::of(want, want, "skipped", "InTransaction"),
                            "{label}"
                        )
                    }
                    _ => assert_eq!(
                        inside,
                        Ext::of(VANISHED_COLUMN, VANISHED_COLUMN, "skipped", "InTransaction"),
                        "{label}"
                    ),
                }
                ok(&core, &mut s, &mut t, "ROLLBACK TO sp_inside");
                ok(&core, &mut s, &mut t, "COMMIT");
                let after = observe(&core, "alice", &mut s, &mut t, &p, &texts(&vals));
                let committed = probe_auto(
                    &core,
                    "alice",
                    &format!("SELECT id, {col} FROM t ORDER BY id"),
                );
                let want = match col {
                    "ni" => (INS1.to_string(), "1,NULL;2,5".to_string()),
                    "bt" => (
                        "22000: invalid input: column \"bt\" expects a text literal, got a non-text literal"
                            .to_string(),
                        "1,NULL".to_string(),
                    ),
                    "st" => (
                        "22P02: invalid text representation: invalid input syntax for integer column \"st\""
                            .to_string(),
                        "1,NULL".to_string(),
                    ),
                    _ => (
                        "42703: column does not exist: k".to_string(),
                        "probe failed: 42703: column does not exist: k".to_string(),
                    ),
                };
                assert_eq!(after, Ext::of("ok", "ok", &want.0, "Idle"), "{label}");
                assert_eq!(committed, want.1, "{label}");
            }
        }
    }
}

/// 同じ文を簡易クエリで流した結果（COMMIT の後の autocommit）。拡張クエリの Execute と同じ SQLSTATE で、列の削除と
/// 型の食い違いは行を書かない。
#[test]
fn simple_query_after_commit_matches_the_extended_execute() {
    for (ddl, col, vals, _) in AFTER_COMMIT {
        let (core, _g) = world("sql3745-after-commit-simple");
        let (mut s, mut t) = begin(&core);
        ok(&core, &mut s, &mut t, ddl);
        ok(&core, &mut s, &mut t, "COMMIT");
        let lit = if col == "bt" {
            "5".to_string()
        } else if col == "st" {
            "'abc'".to_string()
        } else if col == "k" {
            "'x'".to_string()
        } else {
            vals[1].to_string()
        };
        let got = tx(
            &core,
            "alice",
            &mut s,
            &mut t,
            &format!("INSERT INTO t (id, {col}) VALUES (2, {lit}) USING OPERATION_ID 'o1'"),
        );
        let want = match col {
            "ni" => INS1.to_string(),
            "bt" => {
                "22000: invalid input: column \"bt\" expects a text literal, got a non-text literal"
                    .to_string()
            }
            "st" => {
                "22P02: invalid text representation: invalid input syntax for integer column \"st\""
                    .to_string()
            }
            _ => "42703: column does not exist: k".to_string(),
        };
        assert_eq!(brief(&got), want, "{col}");
    }
}

// ---- 巻き戻し ----

/// 巻き戻しの形ごとの現状。Parse 済みの文（ALTER の前に Parse）を、巻き戻しの直後の Tx の中と、Tx の後の autocommit で流す。
#[test]
fn rewind_shapes_inside_the_tx_and_in_the_autocommit_after_it() {
    let insert = "INSERT INTO t (id, ni) VALUES ($1, $2) USING OPERATION_ID 'o1'";
    let alter = "ALTER TABLE t ALTER COLUMN ni TYPE BIGINT";
    let vals = texts(&["2", "5"]);

    // (1) DDL より前の SAVEPOINT への ROLLBACK TO: 列型が元へ戻り、Parse 時と同じ型で通る。
    {
        let (core, _g) = world("sql3745-rewind-before");
        let (mut s, mut t) = begin(&core);
        ok(&core, &mut s, &mut t, "SAVEPOINT sp");
        let p = parse(&core, &s, &t, insert, &[]).expect("parse");
        ok(&core, &mut s, &mut t, alter);
        let inside = observe(&core, "alice", &mut s, &mut t, &p, &vals);
        assert_eq!(inside, Ext::of("ok", "ok", INS1, "InTransaction"));
        ok(&core, &mut s, &mut t, "ROLLBACK TO sp");
        let back = observe(&core, "alice", &mut s, &mut t, &p, &vals);
        assert_eq!(back, Ext::of("ok", "ok", INS1, "InTransaction"));
        ok(&core, &mut s, &mut t, "ROLLBACK");
        assert_eq!(
            probe_auto(&core, "alice", "SELECT id, ni FROM t ORDER BY id"),
            "1,NULL"
        );
    }
    // (2) DDL より後の SAVEPOINT への ROLLBACK TO: DDL は残り、Parse 時の型で再解析して受理する（Issue #3823）。
    {
        let (core, _g) = world("sql3745-rewind-after");
        let (mut s, mut t) = begin(&core);
        let p = parse(&core, &s, &t, insert, &[]).expect("parse");
        ok(&core, &mut s, &mut t, alter);
        ok(&core, &mut s, &mut t, "SAVEPOINT sp");
        ok(&core, &mut s, &mut t, "ROLLBACK TO sp");
        let inside = observe(&core, "alice", &mut s, &mut t, &p, &vals);
        assert_eq!(inside, Ext::of("ok", "ok", INS1, "InTransaction"));
        ok(&core, &mut s, &mut t, "ROLLBACK");
        assert_eq!(
            probe_auto(&core, "alice", "SELECT id, ni FROM t ORDER BY id"),
            "1,NULL"
        );
    }
    // (3) 戻した後に同じ DDL を積み直す: 受理（Issue #3823）。
    {
        let (core, _g) = world("sql3745-rewind-restack");
        let (mut s, mut t) = begin(&core);
        ok(&core, &mut s, &mut t, "SAVEPOINT sp");
        let p = parse(&core, &s, &t, insert, &[]).expect("parse");
        ok(&core, &mut s, &mut t, alter);
        ok(&core, &mut s, &mut t, "ROLLBACK TO sp");
        ok(&core, &mut s, &mut t, alter);
        let inside = observe(&core, "alice", &mut s, &mut t, &p, &vals);
        assert_eq!(inside, Ext::of("ok", "ok", INS1, "InTransaction"));
        ok(&core, &mut s, &mut t, "ROLLBACK");
        assert_eq!(
            probe_auto(&core, "alice", "SELECT id, ni FROM t ORDER BY id"),
            "1,NULL"
        );
    }
    // (4) ROLLBACK の後の autocommit: ALTER は取り消されたので、Parse 時と同じ型で受理され、行を書く。
    {
        let (core, _g) = world("sql3745-rewind-rollback");
        let (mut s, mut t) = begin(&core);
        let p = parse(&core, &s, &t, insert, &[]).expect("parse");
        ok(&core, &mut s, &mut t, alter);
        ok(&core, &mut s, &mut t, "ROLLBACK");
        let after = observe(&core, "alice", &mut s, &mut t, &p, &vals);
        assert_eq!(after, Ext::of("ok", "ok", INS1, "Idle"));
        assert_eq!(
            probe_auto(&core, "alice", "SELECT id, ni FROM t ORDER BY id"),
            "1,NULL;2,5"
        );
    }
    // (5) COMMIT の後の autocommit: 拡幅の INSERT が受理され、行を書く（現状の受理）。
    {
        let (core, _g) = world("sql3745-rewind-commit");
        let (mut s, mut t) = begin(&core);
        let p = parse(&core, &s, &t, insert, &[]).expect("parse");
        ok(&core, &mut s, &mut t, alter);
        ok(&core, &mut s, &mut t, "COMMIT");
        let after = observe(&core, "alice", &mut s, &mut t, &p, &vals);
        assert_eq!(after, Ext::of("ok", "ok", INS1, "Idle"));
        assert_eq!(
            probe_auto(&core, "alice", "SELECT id, ni FROM t ORDER BY id"),
            "1,NULL;2,5"
        );
    }
}

/// Execute の失敗は Tx を `Failed` にし、`ROLLBACK TO` で戻した Tx に部分適用（行・列の型）が残らない。
#[test]
fn failed_execute_marks_the_tx_failed_and_rollback_to_leaves_no_partial_state() {
    let (core, _g) = world("sql3745-failed-rewind");
    let (mut s, mut t) = begin(&core);
    ok(&core, &mut s, &mut t, "SAVEPOINT sp");
    ok(
        &core,
        &mut s,
        &mut t,
        "ALTER TABLE t ALTER COLUMN ni TYPE BIGINT",
    );
    // 新しい型で Parse し直した重複キーの INSERT: Execute で `23505`、Tx は `Failed`。
    let dup = parse(
        &core,
        &s,
        &t,
        "INSERT INTO t (id, ni) VALUES ($1, $2) USING OPERATION_ID 'o1'",
        &[],
    )
    .expect("parse");
    let got = observe(&core, "alice", &mut s, &mut t, &dup, &texts(&["1", "5"]));
    assert_eq!(got.bind, "ok");
    assert!(got.execute.starts_with("23505"), "{}", got.execute);
    assert_eq!(got.status, "Failed");
    ok(&core, &mut s, &mut t, "ROLLBACK TO sp");
    assert_eq!(
        probe_tx(
            &core,
            "alice",
            &mut s,
            &mut t,
            "SELECT id, ni FROM t ORDER BY id"
        ),
        "1,NULL"
    );
    // 列型は INTEGER へ戻っており、旧型で Parse した文が受理される。
    let old = parse(
        &core,
        &s,
        &t,
        "INSERT INTO t (id, ni) VALUES ($1, $2) USING OPERATION_ID 'o2'",
        &[Some(D::Int8), Some(D::Int4)],
    )
    .expect("parse");
    let again = observe(&core, "alice", &mut s, &mut t, &old, &texts(&["2", "5"]));
    assert_eq!(again, Ext::of("ok", "ok", INS1, "InTransaction"));
    ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(
        probe_auto(&core, "alice", "SELECT id, ni FROM t ORDER BY id"),
        "1,NULL"
    );
}
