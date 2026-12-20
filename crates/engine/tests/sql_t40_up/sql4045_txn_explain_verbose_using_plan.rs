//! DDL を積んだ明示トランザクションでの `USING PLAN` 検索の `EXPLAIN (VERBOSE)`（SQL-80・SQL-76 のポインタ、
//! Issue #4045。設計記録: `docs/design/explicit-transaction.md`「#4045 の実装記録」）の結合テスト。
//!
//! 基準（オラクル）は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。`output:` の列導出が
//! 共有 write txn を読むこと、世代キャッシュへ載らないこと（V4）、3 テナントの非交差、他の writer 呼び出し元と
//! 残る拒否の固定文言を確かめる。

use engine::sql::mode::SessionState;

use crate::sql3743_common::*;

const VERBOSE: &str = "EXPLAIN (VERBOSE) SELECT path FROM files USING PLAN('find alpha') LIMIT 10";
const VERBOSE_STAR: &str =
    "EXPLAIN (VERBOSE) SELECT * FROM files USING PLAN('find alpha') LIMIT 10";
const VERBOSE_TAG: &str =
    "EXPLAIN (VERBOSE) SELECT path, tag FROM files USING PLAN('find alpha') LIMIT 10";
const PLAIN: &str = "EXPLAIN SELECT path FROM files USING PLAN('find alpha') LIMIT 10";

fn ins(path: &str, body: &str, op: &str) -> String {
    format!("INSERT INTO files (path, body) VALUES ('{path}', '{body}') USING OPERATION_ID '{op}'")
}

/// 表を確定済みで持つ世界（alice）。
fn base(label: &str) -> World {
    let w = world(label);
    let mut s = operator("alice");
    auto(&w, "alice", &mut s, CREATE);
    auto(&w, "alice", &mut s, &ins("a.md", "alpha body", "a1"));
    w
}

/// 世界 A（DDL を Tx に積む）と世界 B（DDL を先に確定させる）の観測が全入口で一致することを確かめ、簡易クエリ入口の観測を返す。
fn agree(label: &str, ddls: &[&str], sql: &str) -> String {
    let mut seen = Vec::new();
    for (i, entry) in [Entry::Simple, Entry::Ext, Entry::Implicit]
        .into_iter()
        .enumerate()
    {
        let wa = base(&format!("sql4045-a-{label}-{i}"));
        let mut sa = operator("alice");
        let a = observe_one(&wa, "alice", entry, &mut sa, ddls, &[], sql);
        let wb = base(&format!("sql4045-b-{label}-{i}"));
        let mut sb = operator("alice");
        for d in ddls {
            auto(&wb, "alice", &mut sb, d);
        }
        let b = observe_one(&wb, "alice", entry, &mut sb, &[], &[], sql);
        assert_eq!(a, b, "{entry:?} {ddls:?} / {sql}");
        seen.push(a);
    }
    seen.swap_remove(0)
}

fn autocommit(w: &World, sql: &str) -> String {
    shown(
        &w.core
            .execute_sql_in_session(&ctx("alice"), &mut SessionState::default(), sql),
    )
}

/// autocommit の `EXPLAIN (VERBOSE) ... USING PLAN` は受理され、`output:`・`distance_metric: cosine` を出す。
#[test]
fn autocommit_verbose_using_plan_is_accepted() {
    let w = base("sql4045-auto");
    let out = autocommit(&w, VERBOSE);
    assert!(out.starts_with("EXPLAIN ["), "{out}");
    assert!(out.contains("output: path"), "{out}");
    assert!(out.contains("distance_metric: cosine"), "{out}");
}

/// 文 × DDL の行列で、DDL 済みの Tx が基準の世界と観測（行・SQLSTATE・文言・Tx の状態）まで一致する。
#[test]
fn verbose_using_plan_agrees_with_committed_ddl_oracle() {
    let create2 =
        "CREATE TABLE files2 (path TEXT NOT NULL, body TEXT NOT NULL, embedding VECTOR(8))";
    let cases: Vec<(&str, Vec<&str>, &str)> = vec![
        ("add-col", vec![ADD_COL], VERBOSE),
        ("add-col-star", vec![ADD_COL], VERBOSE_STAR),
        ("add-col-tag", vec![ADD_COL], VERBOSE_TAG),
        (
            "create-index",
            vec!["CREATE INDEX files_path ON files (path)"],
            VERBOSE,
        ),
        (
            "other-table",
            vec![create2],
            "EXPLAIN (VERBOSE) SELECT path FROM files2 USING PLAN('find alpha') LIMIT 10",
        ),
        (
            "mode",
            vec![ADD_COL],
            "EXPLAIN (VERBOSE) SELECT path FROM files USING PLAN('find alpha') LIMIT 10 USING MODE 'precision'",
        ),
        (
            "prefix-form",
            vec![ADD_COL],
            "EXPLAIN VERBOSE SELECT path FROM files USING PLAN('find alpha') LIMIT 10",
        ),
    ];
    for (label, ddls, sql) in cases {
        let got = agree(label, &ddls, sql);
        assert!(got.starts_with("EXPLAIN ["), "{label}: {got}");
        assert!(got.contains("[InTransaction]"), "{label}: {got}");
    }
}

/// 同じ Tx で足した列が `output:` に出る。DDL を積まない世界では出ない。
#[test]
fn output_lists_columns_added_in_the_same_transaction() {
    let w = base("sql4045-cols");
    let mut s = operator("alice");
    let with = observe_one(
        &w,
        "alice",
        Entry::Simple,
        &mut s,
        &[ADD_COL],
        &[],
        VERBOSE_TAG,
    );
    assert!(with.contains("output: path, tag"), "{with}");
    let w2 = base("sql4045-cols-none");
    let mut s2 = operator("alice");
    let without = observe_one(&w2, "alice", Entry::Simple, &mut s2, &[], &[], VERBOSE_TAG);
    assert!(!without.starts_with("EXPLAIN"), "{without}");
    // 同じ Tx で作った表への検索も解決される。
    let w3 = world("sql4045-newtable");
    let mut s3 = operator("alice");
    let out = observe_one(
        &w3,
        "alice",
        Entry::Simple,
        &mut s3,
        &[CREATE],
        &[],
        VERBOSE,
    );
    assert!(out.contains("output: path"), "{out}");
    // 同じ Tx で DROP した表は基準と同じ拒否になる。
    let got = agree("drop", &["DROP TABLE files"], VERBOSE);
    assert!(!got.starts_with("EXPLAIN"), "{got}");
}

/// VERBOSE の行を除いた出力が素の `EXPLAIN` と一致し、LLM への問い合わせ回数も同じ（追加の I/O を起こさない）。
#[test]
fn verbose_plan_matches_plain_explain_and_adds_no_planner_io() {
    let w = base("sql4045-plain");
    let mut s = operator("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut s, &mut t, ADD_COL);
    let c0 = w.prompt_count();
    let plain = shown(&run(&w.core, "alice", &mut s, &mut t, PLAIN));
    let c1 = w.prompt_count();
    let verbose = shown(&run(&w.core, "alice", &mut s, &mut t, VERBOSE));
    let c2 = w.prompt_count();
    assert_eq!(c1 - c0, c2 - c1);
    let body = verbose
        .replace(";output: path", "")
        .replace(";distance_metric: cosine", "");
    assert_eq!(body, plain);
    assert!(verbose.contains("output: path"), "{verbose}");
    let _ = run(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
}

/// 計画の失敗は基準の世界と SQLSTATE・文言・Tx の状態が一致する。
#[test]
fn plan_failures_agree_with_the_oracle() {
    for (i, sql) in [
        "EXPLAIN (VERBOSE) SELECT nope FROM files USING PLAN('find alpha') LIMIT 10",
        "EXPLAIN (VERBOSE) SELECT path FROM files USING PLAN('') LIMIT 10",
        "EXPLAIN (VERBOSE) SELECT path FROM nope USING PLAN('x') LIMIT 10",
    ]
    .iter()
    .enumerate()
    {
        let got = agree(&format!("fail{i}"), &[ADD_COL], sql);
        assert!(!got.starts_with("EXPLAIN"), "{sql}: {got}");
    }
    // LLM の応答の異常。
    for (i, b) in [Behavior::NotJson].into_iter().enumerate() {
        let mut obs = Vec::new();
        for ddl_in_tx in [true, false] {
            let w = base(&format!("sql4045-llm{i}-{ddl_in_tx}"));
            w.set_behavior(b.clone());
            let mut s = operator("alice");
            if ddl_in_tx {
                obs.push(observe_one(
                    &w,
                    "alice",
                    Entry::Simple,
                    &mut s,
                    &[ADD_COL],
                    &[],
                    VERBOSE,
                ));
            } else {
                auto(&w, "alice", &mut s, ADD_COL);
                obs.push(observe_one(
                    &w,
                    "alice",
                    Entry::Simple,
                    &mut s,
                    &[],
                    &[],
                    VERBOSE,
                ));
            }
        }
        assert_eq!(obs[0], obs[1], "{b:?}");
    }
}

/// V4: DDL 済み Tx の VERBOSE は世代キャッシュを汚さない。ROLLBACK の後は未確定の列が出ず、COMMIT の後にだけ出る。
#[test]
fn generation_cache_is_not_polluted() {
    let w = base("sql4045-v4");
    let mut s = operator("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut s, &mut t, ADD_COL);
    let inside = shown(&run(&w.core, "alice", &mut s, &mut t, VERBOSE_TAG));
    assert!(inside.contains("output: path, tag"), "{inside}");
    ok(&w.core, "alice", &mut s, &mut t, "SAVEPOINT sp");
    ok(
        &w.core,
        "alice",
        &mut s,
        &mut t,
        "ALTER TABLE files ADD COLUMN tag2 TEXT",
    );
    let star = shown(&run(&w.core, "alice", &mut s, &mut t, VERBOSE_STAR));
    assert!(star.contains("tag2"), "{star}");
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
    let star = shown(&run(&w.core, "alice", &mut s, &mut t, VERBOSE_STAR));
    assert!(star.contains("tag") && !star.contains("tag2"), "{star}");
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
    let seen = autocommit(&w, VERBOSE_TAG);
    assert!(!seen.starts_with("EXPLAIN"), "{seen}");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut s, &mut t, ADD_COL);
    ok(&w.core, "alice", &mut s, &mut t, "COMMIT");
    let seen = autocommit(&w, VERBOSE_TAG);
    assert!(seen.contains("output: path, tag"), "{seen}");
}

/// 3 テナント: 他テナントの行・語彙・SCHEMA の有無で alice の出力・エラー・プロンプトが変わらない。
#[test]
fn three_tenants_do_not_cross() {
    let mk = |label: &str, others: bool| {
        let w = base(label);
        if others {
            for (t, word) in [("bob", "bobsecret"), ("carol", "carolsecret")] {
                let mut s = operator(t);
                auto(
                    &w,
                    t,
                    &mut s,
                    &ins("a.md", &format!("alpha {word}"), &format!("{t}1")),
                );
                auto(&w, t, &mut s, "CREATE SCHEMA s");
                auto(
                    &w,
                    t,
                    &mut s,
                    "CREATE TABLE s.files (path TEXT NOT NULL, body TEXT NOT NULL, embedding VECTOR(8))",
                );
            }
        }
        w
    };
    let with = mk("sql4045-t-with", true);
    let without = mk("sql4045-t-without", false);
    let schema_q = "EXPLAIN (VERBOSE) SELECT path FROM s.files USING PLAN('find alpha') LIMIT 10";
    for entry in [Entry::Simple, Entry::Ext, Entry::Implicit] {
        for q in [VERBOSE_TAG, schema_q] {
            let mut obs = Vec::new();
            for w in [&with, &without] {
                let from = w.prompt_count();
                let mut s = operator("alice");
                let o = observe_one(w, "alice", entry, &mut s, &[ADD_COL], &[], q);
                let p = w.prompts_since(from);
                for foreign in ["bobsecret", "carolsecret"] {
                    assert!(!o.contains(foreign) && p.iter().all(|x| !x.contains(foreign)));
                }
                obs.push((o, p));
            }
            assert_eq!(obs[0], obs[1], "{entry:?} {q}");
        }
    }
    let mut s = operator("alice");
    let o = observe_one(
        &with,
        "alice",
        Entry::Simple,
        &mut s,
        &[ADD_COL],
        &[],
        schema_q,
    );
    assert!(o.starts_with("3F000"), "{o}");
}

/// VERBOSE は行・採番・台帳を変えない。
#[test]
fn verbose_writes_nothing() {
    let w = base("sql4045-nowrite");
    let mut s = operator("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut s, &mut t, ADD_COL);
    let q = "SELECT path FROM files";
    let before = shown(&run(&w.core, "alice", &mut s, &mut t, q));
    ok(&w.core, "alice", &mut s, &mut t, VERBOSE);
    let after = shown(&run(&w.core, "alice", &mut s, &mut t, q));
    assert_eq!(before, after);
    ok(&w.core, "alice", &mut s, &mut t, "COMMIT");
    assert_eq!(autocommit(&w, q), before);
}

/// `removed`・`schema_changed` の Tx の VERBOSE は従来どおり固定文言の `0A000`（表名・列名を含まない）。
// tracked: #4335, #4338
// intentional: docs/design/explicit-transaction.md
#[test]
fn remaining_rejections_stay_fixed_and_do_not_leak() {
    // removed は #3693、guarded は #3533、schema_changed は #4042 の整理記録の拒否。
    let w = base("sql4045-rej");
    let mut op = operator("alice");
    auto(&w, "alice", &mut op, "CREATE ROLE rr");
    auto(&w, "alice", &mut op, "CREATE TABLE other (k INTEGER)");
    let mut s = owner("alice");
    for ddl in [
        "ALTER TABLE other RENAME TO other_rn ;; ALTER TABLE other_rn RENAME TO other",
        "CREATE SCHEMA ss CREATE TABLE sst (k INTEGER)",
    ] {
        let o = observe_one(&w, "alice", Entry::Simple, &mut s, &[ddl], &[], VERBOSE);
        assert!(o.starts_with("0A000"), "{ddl}: {o}");
        assert!(o.contains("[Failed]"), "{ddl}: {o}");
        assert!(!o.contains("files") && !o.contains("path"), "{ddl}: {o}");
    }
}

/// 結線済みの guarded の混在（ロールとポリシー）の Tx の VERBOSE は、同じ DDL を先に確定させた世界（オラクル）と一致する。
#[test]
fn guarded_mixture_matches_the_committed_ddl_oracle() {
    let ddl = "CREATE ROLE rx ;; ALTER TABLE files ENABLE ROW LEVEL SECURITY";
    let w = base("sql4045-gm");
    let mut s = owner("alice");
    let got = observe_one(&w, "alice", Entry::Simple, &mut s, &[ddl], &[], VERBOSE);
    let wb = base("sql4045-gm-oracle");
    let mut op = operator("alice");
    for d in ddl.split(" ;; ") {
        auto(&wb, "alice", &mut op, d);
    }
    let mut s = owner("alice");
    let want = observe_one(&wb, "alice", Entry::Simple, &mut s, &[], &[], VERBOSE);
    assert_eq!(got, want);
    assert!(!got.contains("after privilege"), "{got}");
}

/// `(ANALYZE, VERBOSE)`・`(VERBOSE, FORMAT JSON)` の `USING PLAN` は DDL の有無によらず構文の段で `0A000`。
// intentional: docs/design/explain-search-engine-exposure.md
#[test]
fn analyze_and_json_with_verbose_stay_rejected_like_oracle() {
    for q in [
        "EXPLAIN (ANALYZE, VERBOSE) SELECT path FROM files USING PLAN('find alpha') LIMIT 10",
        "EXPLAIN (VERBOSE, FORMAT JSON) SELECT path FROM files USING PLAN('find alpha') LIMIT 10",
    ] {
        let got = agree("analyze", &[ADD_COL], q);
        assert!(got.starts_with("0A000"), "{q}: {got}");
    }
}

/// 共有の Describe writer ゲートを広げていない回帰固定: DDL 済み Tx の `INSERT ... SELECT ... USING PLAN` は従来の拒否のまま。
// intentional: docs/design/insert-select.md
#[test]
fn insert_select_inner_using_plan_still_rejected() {
    let q = "INSERT INTO files (path, body) SELECT path, body FROM files USING PLAN('x') LIMIT 5";
    let got = agree("insel", &[ADD_COL], q);
    assert!(got.starts_with("0A000"), "{got}");
}
