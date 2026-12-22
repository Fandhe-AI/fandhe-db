//! 明示トランザクション内の SCHEMA 配下の `DROP TABLE`（SQL-80・TABLE-27 のポインタ、Issue #3746。設計記録:
//! `docs/design/explicit-transaction.md`「#3746 の実装記録」）の結合テスト（形・解決・巻き戻し・所有 SEQUENCE）。
//!
//! 基準は autocommit の同じ文（結果の表示と、COMMIT 後の各表の状態）。後続文の解決（`search_path = s, public` で `s.t` を消した後の
//! 未修飾の `t` は、autocommit で先に消した世界と同じ `public.t`）は簡易・拡張で固定し、DROP の前に Parse した文は閉じる。

use crate::sql3746_common::*;

const SQL_AFTER: &str = "0A000";

/// SCHEMA `s`（`t`・`u`）と public（`p`・`t`）。行は `s.t`=[1,2]・`s.u`=[1]・`public.p`=[7]・`public.t`=[100]。
fn prepare(core: &engine::core::EngineCore) {
    auto_ok(core, "CREATE SCHEMA s");
    auto_ok(core, CREATE_ST);
    auto_ok(core, "CREATE TABLE s.u (id BIGINT PRIMARY KEY, body TEXT)");
    auto_ok(
        core,
        "CREATE TABLE public.p (id BIGINT PRIMARY KEY, body TEXT)",
    );
    auto_ok(
        core,
        "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    auto_ok(core, "INSERT INTO s.t (id, body) VALUES (1, 'a'), (2, 'b')");
    auto_ok(core, "INSERT INTO s.u (id, body) VALUES (1, 'a')");
    auto_ok(core, "INSERT INTO public.p (id, body) VALUES (7, 'p')");
    auto_ok(core, "INSERT INTO public.t (id, body) VALUES (100, 'pub')");
}

/// 各表の COMMIT 後の状態（行の id か SQLSTATE）。
fn states(core: &engine::core::EngineCore) -> String {
    ["s.t", "s.u", "public.p", "public.t"]
        .iter()
        .map(|t| format!("{t}={:?}", ids_of(core, "alice", t)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// 形の表: 1 表・複数・public 混在・`IF EXISTS`（全部不在・一部不在）・不在・不在の SCHEMA。結果と COMMIT 後の状態が
/// autocommit と一致し、絶対値（先頭に挙げた期待）とも一致する。
#[test]
fn forms_match_autocommit_and_absolute_values() {
    let forms: [(&str, &str, &str); 8] = [
        (
            "DROP TABLE s.t",
            "ok DROP TABLE skipped=false",
            "s.t=Err(\"42P01\") s.u=Ok([1]) public.p=Ok([7]) public.t=Ok([100])",
        ),
        (
            "DROP TABLE s.t, s.u",
            "ok DROP TABLE skipped=false",
            "s.t=Err(\"42P01\") s.u=Err(\"42P01\") public.p=Ok([7]) public.t=Ok([100])",
        ),
        (
            "DROP TABLE s.t, public.p",
            "ok DROP TABLE skipped=false",
            "s.t=Err(\"42P01\") s.u=Ok([1]) public.p=Err(\"42P01\") public.t=Ok([100])",
        ),
        (
            "DROP TABLE IF EXISTS s.nosuch",
            "ok DROP TABLE skipped=true",
            "s.t=Ok([1, 2]) s.u=Ok([1]) public.p=Ok([7]) public.t=Ok([100])",
        ),
        (
            "DROP TABLE IF EXISTS s.t, s.nosuch",
            "ok DROP TABLE skipped=false",
            "s.t=Err(\"42P01\") s.u=Ok([1]) public.p=Ok([7]) public.t=Ok([100])",
        ),
        (
            "DROP TABLE s.nosuch",
            "",
            "s.t=Ok([1, 2]) s.u=Ok([1]) public.p=Ok([7]) public.t=Ok([100])",
        ),
        (
            "DROP TABLE nosuch.t",
            "",
            "s.t=Ok([1, 2]) s.u=Ok([1]) public.p=Ok([7]) public.t=Ok([100])",
        ),
        (
            "DROP TABLE IF EXISTS nosuch.t",
            "",
            "s.t=Ok([1, 2]) s.u=Ok([1]) public.p=Ok([7]) public.t=Ok([100])",
        ),
    ];
    for (sql, abs_result, abs_state) in forms {
        let (base, _g1) = new_core("sql3746-form-base");
        prepare(&base);
        let r_base = shown(&auto_as(&base, "alice", sql));
        let s_base = states(&base);

        let (core, _g2) = new_core("sql3746-form-tx");
        prepare(&core);
        let (mut session, mut txn) = begin_session(&core, None);
        let r = tx(&core, &mut session, &mut txn, sql);
        let ok = r.is_ok();
        let r_tx = shown(&r);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            if ok { "COMMIT" } else { "ROLLBACK" },
        );
        let s_tx = states(&core);
        assert_eq!(r_tx, r_base, "{sql}: result");
        assert_eq!(s_tx, s_base, "{sql}: state");
        if !abs_result.is_empty() {
            assert_eq!(r_tx, abs_result, "{sql}: absolute result");
        } else {
            assert!(!ok, "{sql}: absolute rejection");
        }
        assert_eq!(s_tx, abs_state, "{sql}: absolute state");
    }
}

/// 全部 skip の `IF EXISTS` は何も変えないため後続文を閉じない（印を立てない）。
#[test]
fn if_exists_all_skipped_keeps_the_transaction_open() {
    let (core, _g) = new_core("sql3746-skip");
    prepare(&core);
    let (mut session, mut txn) = begin_session(&core, Some("s, public"));
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "DROP TABLE IF EXISTS s.nosuch",
    );
    tx_ok(&core, &mut session, &mut txn, "SELECT id FROM t");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
}

/// RESTRICT は依存（ビュー・外部キー）で `2BP01`、CASCADE は連鎖して消える。autocommit と一致する。
#[test]
fn restrict_and_cascade_match_autocommit() {
    for setup in [
        "CREATE VIEW s.v AS SELECT id FROM s.t",
        "CREATE TABLE s.c (id BIGINT PRIMARY KEY, p BIGINT REFERENCES s.t (id))",
    ] {
        for sql in [
            "DROP TABLE s.t",
            "DROP TABLE s.t RESTRICT",
            "DROP TABLE s.t CASCADE",
        ] {
            let probe = |core: &engine::core::EngineCore| {
                format!(
                    "{} {:?} {:?}",
                    states(core),
                    ids_of(core, "alice", "s.v").is_ok(),
                    ids_of(core, "alice", "s.c").is_ok()
                )
            };
            let (base, _g1) = new_core("sql3746-dep-base");
            prepare(&base);
            auto_ok(&base, setup);
            let r_base = shown(&auto_as(&base, "alice", sql));
            let s_base = probe(&base);

            let (core, _g2) = new_core("sql3746-dep-tx");
            prepare(&core);
            auto_ok(&core, setup);
            let (mut session, mut txn) = begin_session(&core, None);
            let r = tx(&core, &mut session, &mut txn, sql);
            let ok = r.is_ok();
            let r_tx = shown(&r);
            tx_ok(
                &core,
                &mut session,
                &mut txn,
                if ok { "COMMIT" } else { "ROLLBACK" },
            );
            assert_eq!(r_tx, r_base, "{setup} / {sql}");
            assert_eq!(probe(&core), s_base, "{setup} / {sql}");
            if sql.ends_with("CASCADE") {
                assert!(ok, "{setup} / {sql}: cascade succeeds");
                assert_eq!(ids_of(&core, "alice", "s.t"), Err("42P01".to_string()));
            } else {
                assert!(r_tx.starts_with("2BP01"), "{setup} / {sql}: {r_tx}");
                assert_eq!(ids_of(&core, "alice", "s.t"), Ok(vec![1, 2]));
            }
        }
    }
}

/// matview を道連れにする CASCADE は受理される（Issue #3703）。RESTRICT は autocommit と同じ `2BP01`。
/// `ROLLBACK TO`・ROLLBACK で表も matview も戻り、COMMIT で両方が消える。
#[test]
fn cascade_reaching_a_matview_commits_and_rolls_back() {
    let (core, _g) = new_core("sql3746-matview");
    prepare(&core);
    auto_ok(&core, "CREATE MATERIALIZED VIEW s.mv AS SELECT id FROM s.t");
    let restrict_base = shown(&auto_as(&core, "alice", "DROP TABLE s.t"));
    assert!(restrict_base.starts_with("2BP01"), "{restrict_base}");

    let (mut session, mut txn) = begin_session(&core, Some("s, public"));
    let r = tx(&core, &mut session, &mut txn, "DROP TABLE s.t");
    assert_eq!(shown(&r), restrict_base);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");

    let (mut session, mut txn) = begin_session(&core, Some("s, public"));
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE s.t CASCADE");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    tx_ok(&core, &mut session, &mut txn, "SELECT id FROM t");
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE s.t CASCADE");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(ids_of(&core, "alice", "s.t"), Ok(vec![1, 2]));
    assert_eq!(ids_of(&core, "alice", "s.mv"), Ok(vec![1, 2]));

    let (mut session, mut txn) = begin_session(&core, Some("s, public"));
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE s.t CASCADE");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s.t"), Err("42P01".to_string()));
    assert_eq!(ids_of(&core, "alice", "s.mv"), Err("42P01".to_string()));
}

/// matview を含む CASCADE でも対象解決の誤りは autocommit と同じ SQLSTATE（不在 `42P01`・種別違い `42809`）。
/// `IF EXISTS` の不在は読み飛ばし、matview の道連れも含めて受理される。
#[test]
fn cascade_keeps_name_resolution_errors_with_a_matview() {
    let (core, _g) = new_core("sql3746-matview-resolve");
    prepare(&core);
    auto_ok(&core, "CREATE MATERIALIZED VIEW s.mv AS SELECT id FROM s.t");
    auto_ok(&core, "CREATE VIEW s.v AS SELECT id FROM s.u");
    for sql in [
        "DROP TABLE s.nosuch, s.t CASCADE",
        "DROP TABLE s.v, s.t CASCADE",
        "DROP TABLE s.t, s.nosuch CASCADE",
    ] {
        let base = shown(&auto_as(&core, "alice", sql));
        assert!(
            base.starts_with("42P01") || base.starts_with("42809"),
            "{sql}: {base}"
        );
        let (mut session, mut txn) = begin_session(&core, Some("s, public"));
        let r = tx(&core, &mut session, &mut txn, sql);
        assert_eq!(shown(&r), base, "{sql}");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    }
    let (mut session, mut txn) = begin_session(&core, Some("s, public"));
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "DROP TABLE IF EXISTS s.nosuch, s.t CASCADE",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// 標準形の関数依存の `2BP01` は、matview を含む CASCADE でも autocommit と同じ（本体は閉包の列挙前に関数依存を検査する）。
/// `s.t` に matview、`public.p` に標準形の関数が依存するとき、Tx 内も autocommit と同じ `2BP01` を返す。
#[test]
fn cascade_precheck_reports_function_dependents_before_matview() {
    let (core, _g) = new_core("sql3746-matview-fn");
    prepare(&core);
    auto_ok(&core, "CREATE MATERIALIZED VIEW s.mv AS SELECT id FROM s.t");
    auto_ok(
        &core,
        "CREATE FUNCTION fp(x BIGINT) RETURNS BIGINT BEGIN ATOMIC SELECT count(*) FROM public.p; END",
    );
    let sql = "DROP TABLE s.t, public.p CASCADE";
    let base = shown(&auto_as(&core, "alice", sql));
    assert!(base.starts_with("2BP01"), "{base}");
    let (mut session, mut txn) = begin_session(&core, Some("s, public"));
    let r = tx(&core, &mut session, &mut txn, sql);
    assert_eq!(shown(&r), base);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// 同じ Tx で作った SCHEMA 配下の表も DROP でき、COMMIT 後には何も残らない。
#[test]
fn table_created_in_the_same_transaction_can_be_dropped() {
    let (core, _g) = new_core("sql3746-same-txn");
    prepare(&core);
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE s.n (id BIGINT PRIMARY KEY)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO s.n (id) VALUES (5)",
    );
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE s.n");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s.n"), Err("42P01".to_string()));
}

/// 後続文の入口: DROP の後の Tx。
fn dropped_txn(
    core: &engine::core::EngineCore,
) -> (
    engine::sql::mode::SessionState,
    engine::sql::transaction::SessionTransaction<'_>,
) {
    let (mut session, mut txn) = begin_session(core, Some("s, public"));
    tx_ok(core, &mut session, &mut txn, "DROP TABLE t");
    (session, txn)
}

const AFTER_STATEMENTS: [&str; 14] = [
    "SELECT id FROM t",
    "SELECT id FROM public.t",
    "INSERT INTO t (id, body) VALUES (5, 'x')",
    "UPDATE t SET body = 'z'",
    "DELETE FROM t",
    "TRUNCATE t",
    "ALTER TABLE t ADD COLUMN extra TEXT",
    "CREATE INDEX i ON t (body)",
    "GRANT SELECT ON t TO PUBLIC",
    "DROP TABLE t",
    "EXPLAIN SELECT id FROM t",
    "CREATE TABLE t2 (id BIGINT PRIMARY KEY)",
    "SELECT 1",
    "CREATE SCHEMA s2",
];

/// `search_path = s, public` で `s.t` を消した後の文は、簡易・拡張とも autocommit で先に消した世界と同じ結果になる
/// （未修飾の `t` はどちらも `public.t`）。
#[test]
fn later_statements_match_the_autocommit_drop() {
    for sql in AFTER_STATEMENTS {
        for extended in [false, true] {
            let run = |core: &engine::core::EngineCore, in_txn: bool| {
                if !in_txn {
                    auto_ok(core, "DROP TABLE s.t");
                }
                let (mut session, mut txn) = begin_session(core, Some("s, public"));
                assert!(session.bind_resolution_tenant("alice"));
                if in_txn {
                    tx_ok(core, &mut session, &mut txn, "DROP TABLE t");
                }
                let r = if extended {
                    ext(core, "alice", &mut session, &mut txn, sql)
                } else {
                    tx(core, &mut session, &mut txn, sql)
                };
                let out = format!("{:?}", r.map_err(|e| format!("{}: {e}", e.wire_code())));
                tx_ok(core, &mut session, &mut txn, "ROLLBACK");
                out
            };
            let (base, _g1) = new_core("sql3746-resolve-base");
            prepare(&base);
            let (core, _g2) = new_core("sql3746-resolve-tx");
            prepare(&core);
            let got = run(&core, true);
            assert_eq!(got, run(&base, false), "{sql} ext={extended}");
            assert!(
                !got.contains("in a transaction block yet"),
                "{sql} ext={extended}: {got}"
            );
            assert_eq!(ids_of(&core, "alice", "public.t"), Ok(vec![100]));
            assert_eq!(ids_of(&core, "alice", "s.t"), Ok(vec![1, 2]));
        }
    }
}

/// Tx 制御・セッション変数の `SET`/`SHOW` は DROP の後も通る。
#[test]
fn transaction_control_and_session_variables_stay_available() {
    let (core, _g) = new_core("sql3746-control");
    prepare(&core);
    let (mut session, mut txn) = dropped_txn(&core);
    tx_ok(&core, &mut session, &mut txn, "SHOW search_path");
    tx_ok(&core, &mut session, &mut txn, "SET search_path TO public");
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT x");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO x");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    // COMMIT の後は autocommit で `s.t` が無く、未修飾の `t` は `public.t`（行 100）。
    assert_eq!(ids_of(&core, "alice", "s.t"), Err("42P01".to_string()));
    assert_eq!(ids_of(&core, "alice", "public.t"), Ok(vec![100]));
}

/// 拡張クエリで DROP の前に Parse した文は、DROP の後に Bind・Execute しても `public.t` へ解決されない。
#[test]
fn statements_parsed_before_the_drop_do_not_resolve_to_the_public_table() {
    let (core, _g) = new_core("sql3746-prepared");
    prepare(&core);
    for sql in [
        "SELECT id FROM t",
        "UPDATE t SET body = 'z'",
        "DELETE FROM t",
        "ALTER TABLE t ADD COLUMN extra TEXT",
    ] {
        let (mut session, mut txn) = begin_session(&core, Some("s, public"));
        let prepared = ext_parse(&core, &mut session, &mut txn, sql).expect(sql);
        tx_ok(&core, &mut session, &mut txn, "DROP TABLE t");
        let r = ext_execute(&core, "alice", &mut session, &mut txn, &prepared);
        assert_eq!(r.expect_err(sql).wire_code(), SQL_AFTER, "{sql}");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    }
    assert_eq!(ids_of(&core, "alice", "public.t"), Ok(vec![100]));
    assert_eq!(ids_of(&core, "alice", "s.t"), Ok(vec![1, 2]));
}

/// 逆順の `search_path = public, s` では未修飾名は `public.t` で、`DROP TABLE s.t` の後もそのまま読める。
#[test]
fn public_first_path_stays_open_after_a_schema_drop() {
    let (core, _g) = new_core("sql3746-rev");
    prepare(&core);
    let (mut session, mut txn) = begin_session(&core, Some("public, s"));
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE s.t");
    assert_eq!(rows(&core, &mut session, &mut txn), [100]);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(ids_of(&core, "alice", "public.t"), Ok(vec![100]));
}

/// COMMIT・ROLLBACK・`ROLLBACK TO`（DDL の前・後）と戻した後の積み直し。印は `ROLLBACK TO` で DROP の前の時点へ戻る。
#[test]
fn rewind_matrix() {
    let (core, _g) = new_core("sql3746-rewind");
    prepare(&core);

    // ROLLBACK: 何も変わらない。
    let (mut session, mut txn) = begin_session(&core, Some("s, public"));
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE t");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(ids_of(&core, "alice", "s.t"), Ok(vec![1, 2]));

    // DDL の前の savepoint へ戻すと、印も戻り、`t` は再び `s.t`。積み直して COMMIT すると消える。
    let (mut session, mut txn) = begin_session(&core, Some("s, public"));
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE t");
    assert_eq!(rows(&core, &mut session, &mut txn), [100]);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    assert_eq!(rows(&core, &mut session, &mut txn), [1, 2]);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO t (id, body) VALUES (3, 'c')",
    );
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE t");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s.t"), Err("42P01".to_string()));
    assert_eq!(ids_of(&core, "alice", "public.t"), Ok(vec![100]));
}

/// DROP の後の savepoint へ戻すと消えた状態のまま、DROP の前へ戻すと `t` は再び `s.t`。
#[test]
fn rollback_to_restores_the_resolution_of_that_point() {
    let (core, _g) = new_core("sql3746-rewind-after");
    prepare(&core);
    let (mut session, mut txn) = begin_session(&core, Some("s, public"));
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE t");
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT b");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO b");
    assert_eq!(rows(&core, &mut session, &mut txn), [100]);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    assert_eq!(rows(&core, &mut session, &mut txn), [1, 2]);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// Tx 内の未修飾の `t` の `id` 列（昇順）。
fn rows<'a>(
    core: &'a engine::core::EngineCore,
    session: &mut engine::sql::mode::SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'a>,
) -> Vec<i64> {
    let engine::sql::SqlOutcome::Query(q) = tx_ok(core, session, txn, "SELECT id FROM t") else {
        panic!("query expected");
    };
    let mut v: Vec<i64> = q
        .rows
        .iter()
        .map(|r| match r.cells.first() {
            Some(engine::sql::exec::Cell::SignedInteger(v)) => *v,
            other => panic!("integer cell expected: {other:?}"),
        })
        .collect();
    v.sort_unstable();
    v
}

/// 失敗した文は部分適用を残さない（複数対象の途中の不在で全体が失敗）。
#[test]
fn failed_statement_leaves_no_partial_drop() {
    let (core, _g) = new_core("sql3746-partial");
    prepare(&core);
    let (mut session, mut txn) = begin_session(&core, None);
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "DROP TABLE s.t, s.nosuch"),
        "42P01"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(ids_of(&core, "alice", "s.t"), Ok(vec![1, 2]));
}

/// 所有 SEQUENCE の現在値は ROLLBACK では変わらず、COMMIT の後だけ捨てられる（作り直すと 1 から）。
#[test]
fn owned_sequence_is_discarded_only_after_commit() {
    let (core, _g) = new_core("sql3746-seq");
    prepare(&core);
    let create = "CREATE TABLE s.q (id BIGSERIAL PRIMARY KEY, body TEXT)";
    auto_ok(&core, create);
    auto_ok(&core, "INSERT INTO s.q (body) VALUES ('a'), ('b')");
    assert_eq!(ids_of(&core, "alice", "s.q"), Ok(vec![1, 2]));

    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE s.q");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    auto_ok(&core, "INSERT INTO s.q (body) VALUES ('c')");
    assert_eq!(ids_of(&core, "alice", "s.q"), Ok(vec![1, 2, 3]));

    // ROLLBACK TO で取り消した DROP の SEQUENCE も捨てない。
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE s.q");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    auto_ok(&core, "INSERT INTO s.q (body) VALUES ('d')");
    assert_eq!(ids_of(&core, "alice", "s.q"), Ok(vec![1, 2, 3, 4]));

    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE s.q");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    auto_ok(&core, create);
    auto_ok(&core, "INSERT INTO s.q (body) VALUES ('x')");
    assert_eq!(ids_of(&core, "alice", "s.q"), Ok(vec![1]));
}

/// COMMIT 後の同名の再作成は旧表の行を引き継がない（定義・行・索引・所有 SEQUENCE は同じ本体が消す）。
#[test]
fn recreate_after_commit_starts_clean() {
    let (core, _g) = new_core("sql3746-recreate");
    prepare(&core);
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE s.t");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    auto_ok(&core, CREATE_ST);
    assert_eq!(ids_of(&core, "alice", "s.t"), Ok(vec![]));
    auto_ok(&core, "INSERT INTO s.t (id, body) VALUES (9, 'n')");
    assert_eq!(ids_of(&core, "alice", "s.t"), Ok(vec![9]));
}
