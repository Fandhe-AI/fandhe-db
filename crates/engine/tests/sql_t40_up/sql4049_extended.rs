//! DDL 済みの明示 Tx の `EXPLAIN [ANALYZE]` の残形（結合形 DML・`MERGE`・CTE 経路・VERBOSE）の拡張クエリ（SQL-80・SQL-76 の
//! ポインタ、Issue #4049。設計記録: `docs/design/explicit-transaction.md` の「#4049 の実装記録」）。
//!
//! 段（Parse・Describe(S)・refresh・Bind・Describe(P)・Execute）ごとの結果・公告列・SQLSTATE・Tx の状態が、簡易クエリ・基準
//! （同じ DDL を確定させた世界の Tx）と一致することと、Describe が同じ Tx の write txn を読んでいること、残る拒否が段ごとに
//! 固定文言の `0A000` で書き込み・台帳を残さないことを固定する。束縛ロールは `sql4049_roles`、巻き戻しは `sql4049_rewind`、
//! テナント境界は `sql4049_tenants`。

use crate::sql4049_common::*;
use engine::sql::transaction::TransactionStatus;

const QP_TEXT: &str = "Some([Computed { name: \"QUERY PLAN\", ty: Some(Text) }])";
const QP_JSON: &str = "Some([Computed { name: \"QUERY PLAN\", ty: Some(Json) }])";

/// 世界の種類。`ddl` は DDL を同じ Tx に積む世界、`base` は DDL を先に確定させた世界の DDL を積まない Tx。
fn kinds() -> [(&'static str, bool, bool); 2] {
    [("ddl", true, false), ("base", false, true)]
}

/// 形ごと・世界ごとに、拡張クエリの段の結果が簡易クエリ・基準と一致する。Parse の時点（DDL の前・後）の差も固定する。
#[test]
fn extended_matches_simple_per_form_and_parse_time() {
    for (name, sql, vals) in forms() {
        let mut after: Vec<Stages> = Vec::new();
        for (kind, ddl_in_tx, committed) in kinds() {
            // 簡易クエリの観測（独立した世界。ANALYZE は書き込むため）。
            let w = world(&format!("s4049e-simple-{name}-{kind}"));
            seed(&w, committed, false);
            let mut s = operator("alice");
            let mut t = begin_with_ddl(&w, &mut s, ddl_in_tx);
            let r = run(&w.core, "alice", &mut s, &mut t, &inline(&sql, &vals));
            let simple_exec = format!(
                "{} [{:?}]",
                crate::sql4048_common::norm(shown(&r)),
                t.status()
            );
            let simple_cols = outcome_columns(&r);
            assert!(
                r.is_ok(),
                "{name} {kind}: simple must be accepted: {simple_exec}"
            );

            let mut per_at = Vec::new();
            for at in [ParseAt::BeforeDdl, ParseAt::AfterDdl] {
                let w = world(&format!("s4049e-{name}-{kind}-{at:?}"));
                seed(&w, committed, false);
                let mut s = operator("alice");
                let (mut t, p) = open(&w, &mut s, ddl_in_tx, at, &sql);
                per_at.push(stages(&w, "alice", &mut s, &mut t, &p, &vals));
            }
            let (before, aft) = (&per_at[0], &per_at[1]);
            // DDL の後に Parse した文は簡易クエリと一致する（結果・Tx の状態・公告列）。
            assert_eq!(
                (aft.parse.as_str(), aft.refresh.as_str(), aft.bind.as_str()),
                ("ok", "ok", "ok"),
                "{name} {kind}"
            );
            assert_eq!(aft.execute, simple_exec, "{name} {kind}: execute vs simple");
            assert_eq!(
                aft.describe_s,
                format!("Some({simple_cols})"),
                "{name} {kind}"
            );
            assert_eq!(aft.describe_p, aft.describe_s, "{name} {kind}");
            let want = if name.starts_with("json-") {
                QP_JSON
            } else {
                QP_TEXT
            };
            assert_eq!(aft.describe_s, want, "{name} {kind}");
            // DDL の前に Parse した文: 新しい列を Parse 時に名指しする形は Parse で `42703`、他は後 Parse と同じ。
            if before.parse == "ok" {
                assert_eq!(before, aft, "{name} {kind}: parse-before vs parse-after");
            } else {
                assert_eq!(
                    kind, "ddl",
                    "{name}: base parse must be ok: {}",
                    before.parse
                );
                assert!(
                    before.parse.starts_with("42703"),
                    "{name} {kind}: {}",
                    before.parse
                );
                assert_eq!(before.describe_s, "-");
            }
            after.push(aft.clone());
        }
        // DDL を積んだ Tx と基準は、公告・結果とも一致する。
        assert_eq!(after[0], after[1], "{name}: ddl Tx vs committed-DDL oracle");
    }
}

/// `$n` を含む形（Describe(S) の `Parameterized` 経路）と含まない形（`Parsed` 経路）で、同じ Tx の新しい列を名指しする文の
/// Describe が一致する。`$n` を伴うオプションつき `EXPLAIN` は Parse で `42601`（DDL の有無によらない）。
#[test]
fn param_and_non_param_describe_share_the_same_answer() {
    let w = world("s4049e-param");
    seed(&w, false, false);
    let mut s = operator("alice");
    let mut t = begin_with_ddl(&w, &mut s, true);
    let with = parse(&w, &s, &t, "EXPLAIN UPDATE t SET extra = u.body FROM u WHERE t.id = u.id AND t.id = $1 RETURNING t.extra");
    let without = parse(&w, &s, &t, "EXPLAIN UPDATE t SET extra = u.body FROM u WHERE t.id = u.id AND t.id = 1 RETURNING t.extra");
    let a = stages(&w, "alice", &mut s, &mut t, &with, &[text("1")]);
    let b = stages(&w, "alice", &mut s, &mut t, &without, &[]);
    assert_eq!(a.describe_s, QP_TEXT);
    assert_eq!(a.describe_s, b.describe_s);
    assert_eq!(a.describe_p, b.describe_p);
    assert!(a.execute.ends_with("[InTransaction]"), "{a:?}");
    let _ = run(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
    // オプションつき EXPLAIN の `$n` は、DDL を積んだ Tx でも積まない Tx でも同じ Parse の拒否。
    for ddl_in_tx in [true, false] {
        let w = world("s4049e-param-opt");
        seed(&w, !ddl_in_tx, false);
        let mut s = operator("alice");
        let t = begin_with_ddl(&w, &mut s, ddl_in_tx);
        let e = parse(
            &w,
            &s,
            &t,
            "EXPLAIN (ANALYZE) SELECT id FROM t WHERE id = $1",
        )
        .expect_err("placeholder");
        assert_eq!(e.wire_code(), "42601", "{e}");
        assert!(e.to_string().contains("parameter placeholders"), "{e}");
        // `MERGE` の SET 句の `$n` は、DDL の有無によらず Parse の `42601`。
        let m = "EXPLAIN MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET n = $1";
        let e = parse(&w, &s, &t, m).expect_err("placeholder");
        assert_eq!(e.wire_code(), "42601", "{e}");
    }
}

/// Describe が確定済みカタログではなく同じ Tx の write txn を読んでいることを、確定済みカタログなら結果が逆になるセルで固定する。
/// `FORMAT JSON` は中身の束縛を通るため、列の公告にも新しい列・表が効く。
#[test]
fn describe_reads_the_shared_write_txn() {
    // (DDL, 文)。DDL の前の Tx（確定済みカタログと同じ）では Parse が拒否し、DDL を積んだ Tx では全段 OK。
    let new_col = (
        DDL,
        "EXPLAIN (FORMAT JSON) UPDATE t SET extra = u.body FROM u WHERE t.id = u.id RETURNING t.extra",
    );
    let new_table = (
        "CREATE TABLE v (id BIGINT PRIMARY KEY, body TEXT)",
        "EXPLAIN (FORMAT JSON) UPDATE t SET n = 1 FROM v WHERE t.id = v.id RETURNING t.id",
    );
    let new_table_merge = (
        "CREATE TABLE v (id BIGINT PRIMARY KEY, body TEXT)",
        "EXPLAIN (FORMAT JSON) MERGE INTO t USING v ON t.id = v.id WHEN MATCHED THEN UPDATE SET n = 1 RETURNING t.id",
    );
    for (ddl, sql) in [new_col, new_table, new_table_merge] {
        let w = world("s4049e-disc");
        seed(&w, false, false);
        let mut s = operator("alice");
        let mut t = w.core.new_session_transaction();
        ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
        // DDL の前の Tx（確定済みカタログと同じ）: Parse・Describe(S)・refresh のどこかで `42703`・`42P01`。
        let p = parse(&w, &s, &t, sql);
        let st = stages(&w, "alice", &mut s, &mut t, &p, &[]);
        let fails = [&st.parse, &st.describe_s, &st.refresh, &st.execute]
            .iter()
            .any(|x| x.starts_with("42703") || x.starts_with("42P01"));
        assert!(fails, "{sql}: {st:?}");
        // 実行段で失敗した Tx は `Failed` なので、巻き戻して DDL を積み直す。
        let _ = run(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
        let mut t = w.core.new_session_transaction();
        ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
        let r = run(&w.core, "alice", &mut s, &mut t, ddl);
        assert!(r.is_ok(), "{}", shown(&r));
        let p = parse(&w, &s, &t, sql);
        let st = stages(&w, "alice", &mut s, &mut t, &p, &[]);
        assert_eq!(st.describe_s, QP_JSON, "{sql}: {st:?}");
        assert_eq!(st.describe_p, QP_JSON, "{sql}: {st:?}");
        assert!(
            st.execute.ends_with("[InTransaction]") && st.execute.starts_with("EXPLAIN"),
            "{st:?}"
        );
        let _ = run(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
    }
    // 同じ Tx で DROP した表: 確定済みカタログなら通ってしまう文が `42P01`（Parse の前後どちらでも）。
    for sql in [
        "EXPLAIN (FORMAT JSON) MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET n = 1 RETURNING t.id",
        "EXPLAIN UPDATE t SET n = 1 FROM u WHERE t.id = u.id",
        "EXPLAIN (VERBOSE) SELECT * FROM u",
    ] {
        for at in [ParseAt::BeforeDdl, ParseAt::AfterDdl] {
            let w = world("s4049e-drop");
            seed(&w, false, false);
            let mut s = operator("alice");
            let mut t = w.core.new_session_transaction();
            ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
            let early = (at == ParseAt::BeforeDdl).then(|| parse(&w, &s, &t, sql));
            ok(&w.core, "alice", &mut s, &mut t, "DROP TABLE u");
            let p = early.unwrap_or_else(|| parse(&w, &s, &t, sql));
            let st = stages(&w, "alice", &mut s, &mut t, &p, &[]);
            let want = "42P01: undefined table: u";
            match at {
                ParseAt::AfterDdl => assert_eq!(st.parse, want, "{sql}"),
                ParseAt::BeforeDdl => {
                    assert_eq!(
                        (st.describe_s.as_str(), st.refresh.as_str()),
                        (want, want),
                        "{sql}"
                    );
                    assert_eq!((st.bind.as_str(), st.execute.as_str()), ("-", "-"));
                }
            }
            // 確定済みカタログの世界（DROP しない Tx）では同じ文が通る。
            let w2 = world("s4049e-drop-base");
            seed(&w2, false, false);
            let mut s2 = operator("alice");
            let mut t2 = begin_with_ddl(&w2, &mut s2, false);
            let p2 = parse(&w2, &s2, &t2, sql);
            let st2 = stages(&w2, "alice", &mut s2, &mut t2, &p2, &[]);
            assert!(st2.execute.starts_with("EXPLAIN"), "{sql}: {st2:?}");
        }
    }
    // VERBOSE の `output:` に同じ Tx の新しい列が出る。
    let w = world("s4049e-verbose");
    seed(&w, false, false);
    let mut s = operator("alice");
    let mut t = begin_with_ddl(&w, &mut s, true);
    let p = parse(&w, &s, &t, "EXPLAIN (VERBOSE) SELECT * FROM t");
    let st = stages(&w, "alice", &mut s, &mut t, &p, &[]);
    assert!(st.execute.contains("output: id, n, body, extra"), "{st:?}");
}

/// 素の `EXPLAIN`（拡張クエリ）は書き込まず、`USING OPERATION_ID` の台帳も消費しない。同じ ID の本実行が後で適用される。
#[test]
fn plain_explain_extended_writes_nothing_and_leaves_ledger_unused() {
    let cases = [
        (
            "EXPLAIN UPDATE t SET extra = u.body FROM u WHERE t.id = u.id USING OPERATION_ID 'op-x'",
            "UPDATE t SET extra = u.body FROM u WHERE t.id = u.id USING OPERATION_ID 'op-x'",
        ),
        (
            "EXPLAIN MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body USING OPERATION_ID 'op-m'",
            "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body USING OPERATION_ID 'op-m'",
        ),
    ];
    for (explain, real) in cases {
        for (kind, ddl_in_tx, committed) in kinds() {
            let w = world(&format!("s4049e-ledger-{kind}"));
            seed(&w, committed, false);
            let mut s = operator("alice");
            let mut t = begin_with_ddl(&w, &mut s, ddl_in_tx);
            let p = parse(&w, &s, &t, explain);
            let st = stages(&w, "alice", &mut s, &mut t, &p, &[]);
            assert!(
                st.execute.starts_with("EXPLAIN") && st.execute.ends_with("[InTransaction]"),
                "{st:?}"
            );
            // Tx の中の読みは EXPLAIN の前と同じ（書き込みなし）。
            let rows = shown(&run(&w.core, "alice", &mut s, &mut t, READ_T));
            assert_eq!(
                rows, "SELECT 3 [1,10,a,NULL;2,20,b,NULL;3,30,c,NULL]",
                "{kind}"
            );
            ok(&w.core, "alice", &mut s, &mut t, "COMMIT");
            // 台帳が未消費なので、同じ ID の本実行が適用される。
            auto(&w, "alice", &mut s, real);
            let after = shown(&w.core.execute_sql_in_session(&ctx("alice"), &mut s, READ_T));
            assert_eq!(
                after, "SELECT 3 [1,10,a,ua;2,20,b,del;3,30,c,NULL]",
                "{kind}: ledger must be unused"
            );
        }
    }
}

/// ANALYZE（拡張クエリ）の効果は簡易クエリと一致し、ROLLBACK で痕跡が残らない。
#[test]
fn analyze_extended_effects_match_simple_and_roll_back() {
    let sql = "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) UPDATE t SET extra = u.body FROM u WHERE t.id = u.id RETURNING t.id";
    let trace = |extended: bool, end: &str| -> Vec<String> {
        let w = world(&format!("s4049e-an-{extended}-{end}"));
        seed(&w, false, false);
        let mut s = operator("alice");
        let mut t = begin_with_ddl(&w, &mut s, true);
        if extended {
            let p = parse(&w, &s, &t, sql);
            let st = stages(&w, "alice", &mut s, &mut t, &p, &[]);
            assert!(st.execute.ends_with("[InTransaction]"), "{st:?}");
        } else {
            let r = run(&w.core, "alice", &mut s, &mut t, sql);
            assert!(r.is_ok(), "{}", shown(&r));
        }
        let in_tx = shown(&run(&w.core, "alice", &mut s, &mut t, READ_T));
        ok(&w.core, "alice", &mut s, &mut t, end);
        let mut other = operator("alice");
        let q = "SELECT id, n, body FROM t ORDER BY id";
        let after = shown(&w.core.execute_sql_in_session(&ctx("alice"), &mut other, q));
        let after_ddl = shown(
            &w.core
                .execute_sql_in_session(&ctx("alice"), &mut other, READ_T),
        );
        vec![in_tx, after, after_ddl]
    };
    for end in ["COMMIT", "ROLLBACK"] {
        let ext = trace(true, end);
        assert_eq!(ext, trace(false, end), "{end}");
        assert_eq!(ext[0], "SELECT 3 [1,10,a,ua;2,20,b,del;3,30,c,NULL]");
        if end == "COMMIT" {
            assert_eq!(ext[2], ext[0]);
        } else {
            // ROLLBACK は DDL ごと取り消す。列 `extra` は無く、行は元のまま。
            assert_eq!(ext[1], "SELECT 3 [1,10,a;2,20,b;3,30,c]");
            assert!(ext[2].starts_with("42703"), "{}", ext[2]);
        }
    }
}

const A_DDL: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";
const A_SCHEMA: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet";
const A_GUARD: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet";
const A_VIEW: &str = "0A000: not supported inside an explicit transaction: reading a view after DDL inside a transaction block is not supported yet";

type RejCase<'a> = (&'a str, Vec<&'a str>, &'a str, &'a str, &'a str, &'a str);

/// 残る拒否は、どの段で落ちても固定文言の `0A000` で、他テナントの行の有無・名前を含まず、書き込みも台帳の記録も残さない。
/// 段はビュー（#3533・#3691。Parse の時点によって Parse または Describe(S)・refresh）・それ以外（Execute）。
// tracked: #3784, #3691, #3533
// intentional: docs/design/explicit-transaction.md
#[test]
fn remaining_rejections_are_fixed_0a000_at_every_stage() {
    // (名前, 事前の DDL, 同じ Tx に積む DDL, 文, 期待する固定文言, 段)。段は `exec` か `view`。
    let cases: Vec<RejCase> = vec![
        // tracked: #3784
        (
            "removed",
            vec!["CREATE SEQUENCE q"],
            "ALTER TABLE t RENAME TO t_rn ;; ALTER TABLE t_rn RENAME TO t",
            "EXPLAIN UPDATE t SET body = u.body FROM u WHERE t.id = u.id USING OPERATION_ID 'x1'",
            A_DDL,
            "exec",
        ),
        // intentional: docs/design/explicit-transaction.md
        (
            "schema-changed",
            vec![],
            "CREATE SCHEMA s1 CREATE TABLE s1t (k INTEGER)",
            "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) DELETE FROM t USING u WHERE t.id = u.id USING OPERATION_ID 'x2'",
            A_SCHEMA,
            "exec",
        ),
        // intentional: docs/design/explicit-transaction.md
        (
            "guarded",
            vec![],
            "CREATE ROLE rx",
            "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE USING OPERATION_ID 'x3'",
            A_GUARD,
            "exec",
        ),
        // tracked: #3691
        (
            "subquery-source",
            vec![],
            DDL,
            "EXPLAIN MERGE INTO t USING (SELECT id, body FROM u) AS q ON t.id = q.id WHEN MATCHED THEN DELETE",
            A_DDL,
            "exec",
        ),
        // tracked: #3691
        (
            "view-source",
            vec!["CREATE VIEW vw AS SELECT id, body FROM u"],
            DDL,
            "EXPLAIN MERGE INTO t USING vw ON t.id = vw.id WHEN MATCHED THEN DELETE",
            A_VIEW,
            "view",
        ),
        // tracked: #3533
        (
            "view-cte",
            vec!["CREATE VIEW vv AS SELECT id, n FROM t"],
            DDL,
            "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) WITH c AS (SELECT id FROM vv) SELECT id FROM c",
            A_VIEW,
            "view",
        ),
    ];
    for (name, setup, ddl, sql, want, kind) in cases {
        for at in [ParseAt::BeforeDdl, ParseAt::AfterDdl] {
            let mut seen = Vec::new();
            for others in [false, true] {
                let w = world(&format!("s4049e-rej-{name}-{at:?}-{others}"));
                seed(&w, false, others);
                let mut s = operator("alice");
                for q in &setup {
                    auto(&w, "alice", &mut s, q);
                }
                let mut t = w.core.new_session_transaction();
                ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
                let early = (at == ParseAt::BeforeDdl).then(|| parse(&w, &s, &t, sql));
                let r = run(&w.core, "alice", &mut s, &mut t, ddl);
                assert!(r.is_ok(), "{name}: DDL stage: {}", shown(&r));
                let p = early.unwrap_or_else(|| parse(&w, &s, &t, sql));
                let st = stages(&w, "alice", &mut s, &mut t, &p, &[]);
                match (kind, at) {
                    ("exec", _) => {
                        assert_eq!(
                            (st.parse.as_str(), st.refresh.as_str(), st.bind.as_str()),
                            ("ok", "ok", "ok"),
                            "{name}: {st:?}"
                        );
                        assert_eq!(st.describe_s, QP_TEXT, "{name}");
                        assert_eq!(st.execute, format!("{want} [Failed]"), "{name} {at:?}");
                    }
                    (_, ParseAt::AfterDdl) => {
                        assert_eq!(st.parse, want, "{name}");
                        assert_eq!(st.describe_s, "-", "{name}: {st:?}");
                    }
                    (_, ParseAt::BeforeDdl) => {
                        assert_eq!(
                            (st.describe_s.as_str(), st.refresh.as_str()),
                            (want, want),
                            "{name}"
                        );
                        assert_eq!(
                            (
                                st.bind.as_str(),
                                st.describe_p.as_str(),
                                st.execute.as_str()
                            ),
                            ("-", "-", "-")
                        );
                    }
                }
                let text = format!("{st:?}");
                for needle in ["bob", "carol", "alice"] {
                    assert!(!text.contains(needle), "{name}: leaked {needle}");
                }
                seen.push(text);
                // 書き込み・台帳: ROLLBACK の後に行は不変で、同じ ID の再送（autocommit）が通常どおり適用される。
                let _ = run(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
                let mut other = operator("alice");
                let q = "SELECT id, n, body FROM t ORDER BY id";
                let rows = shown(&w.core.execute_sql_in_session(&ctx("alice"), &mut other, q));
                assert_eq!(rows, "SELECT 3 [1,10,a;2,20,b;3,30,c]", "{name}");
                if let Some(op) = sql
                    .split("OPERATION_ID '")
                    .nth(1)
                    .map(|x| x.trim_end_matches('\''))
                {
                    let real = format!(
                        "DELETE FROM t USING u WHERE t.id = u.id USING OPERATION_ID '{op}'"
                    );
                    let r = w
                        .core
                        .execute_sql_in_session(&ctx("alice"), &mut other, &real);
                    assert!(r.is_ok(), "{name}: {}", shown(&r));
                    let rows = shown(&w.core.execute_sql_in_session(
                        &ctx("alice"),
                        &mut other,
                        "SELECT id FROM t ORDER BY id",
                    ));
                    assert_eq!(rows, "SELECT 1 [3]", "{name}: ledger must be unused");
                }
            }
            // 他テナントの行の有無で段の結果（文言・Tx の状態）が変わらない。
            assert_eq!(
                seen[0], seen[1],
                "{name} {at:?}: other tenants must not change it"
            );
        }
    }
}

/// Bind の後に DDL が入った portal の Execute は、固定文言の `0A000` で `Failed`（版ゲート。古いスキーマで実行しない）。
/// DDL の前の SAVEPOINT へ戻せば古い portal も再び通り、DDL を積み直した後は Parse 済みの文を Bind し直せば通る。
// intentional: docs/design/explicit-transaction.md
// 意図的な差の記録は同ファイルの「#3822 の実装記録」。
#[test]
fn portal_bound_before_ddl_is_rejected_by_the_version_gate() {
    for sql in [
        "EXPLAIN (VERBOSE) SELECT * FROM t",
        "EXPLAIN UPDATE t SET n = 1 FROM u WHERE t.id = u.id",
    ] {
        let w = world("s4049e-gate");
        seed(&w, false, false);
        let mut s = operator("alice");
        let mut t = w.core.new_session_transaction();
        ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
        let p = parse(&w, &s, &t, sql).expect("parse");
        let r = w.core.refresh_prepared_in_txn(&s, &t, &p).expect("refresh");
        let b = w.core.bind_refreshed_in_txn(&s, &t, &r, &[]).expect("bind");
        ok(&w.core, "alice", &mut s, &mut t, "SAVEPOINT sp0");
        ok(&w.core, "alice", &mut s, &mut t, DDL);
        let x = w
            .core
            .execute_prepared_in_txn(&ctx("alice"), &mut s, &mut t, &r, &b);
        assert_eq!(
            shown(&x),
            "0A000: not supported inside an explicit transaction: the portal was bound before DDL in this transaction; bind it again",
            "{sql}"
        );
        assert_eq!(t.status(), TransactionStatus::Failed);
        ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp0");
        assert_eq!(t.status(), TransactionStatus::InTransaction);
        let x = w
            .core
            .execute_prepared_in_txn(&ctx("alice"), &mut s, &mut t, &r, &b);
        assert!(x.is_ok(), "{sql}: {}", shown(&x));
        ok(&w.core, "alice", &mut s, &mut t, DDL);
        let st = stages(&w, "alice", &mut s, &mut t, &Ok(p.clone()), &[]);
        assert!(
            st.execute.starts_with("EXPLAIN") && st.execute.ends_with("[InTransaction]"),
            "{sql}: {st:?}"
        );
        let _ = run(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
    }
}
