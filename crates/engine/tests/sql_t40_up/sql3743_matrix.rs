//! DDL を積んだ Tx の `SELECT ... USING PLAN` の表駆動の結合テスト（SQL-80 のポインタ、Issue #3743。設計記録:
//! `docs/design/explicit-transaction.md` の「#3743 の実装記録」。手本は `sql3719_txn_trigger_body_schema.rs`）。
//!
//! 各ケースは「同じ DDL を先に autocommit で確定させた世界の、DDL を積んでいない Tx」（世界 B）と「DDL を同じ Tx に積んだ
//! 世界」（世界 A）で同じ文を流し、結果（返った順の行）・コマンドタグ相当の件数・SQLSTATE・文言・Tx の状態の一致を比べる。
//! あわせて絶対値（行の値・件数・SQLSTATE）も固定し、両世界が同じ理由で壊れても検出する。1 つの観測は 1 本の Tx の中の
//! 1 文だけで、直前の拒否で `Failed` になった Tx の `25P02` 同士を比べる誤りを構造的に避ける。
//! 入口は簡易クエリ・拡張クエリの Execute・暗黙 Tx（`BEGIN` なしの複数文メッセージ）・`EXPLAIN`・`EXPLAIN ANALYZE`。

use engine::query_planner::PlanError;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use std::sync::{Arc, Mutex, OnceLock};

use engine::core::EngineCore;
use engine::embedding::HashingEmbedder;
use engine::kernel::CpuScalarProvider;
use engine::query_planner::LlmClient;
use engine::storage::Storage;

use crate::sql3743_common::*;
use crate::temp_db::{unique_db_path, CleanupGuard};

fn ins(path: &str, body: &str, op: &str) -> String {
    format!("INSERT INTO files (path, body) VALUES ('{path}', '{body}') USING OPERATION_ID '{op}'")
}

fn ins_tag(path: &str, body: &str, tag: &str, op: &str) -> String {
    format!(
        "INSERT INTO files (path, body, tag) VALUES ('{path}', '{body}', '{tag}') USING OPERATION_ID '{op}'"
    )
}

const SEED_C: &str =
    "INSERT INTO files (path, body) VALUES ('c.md', 'alpha alpha') USING OPERATION_ID 'seed-c'";
const CREATE_INDEX: &str = "CREATE INDEX files_path ON files (path)";

/// 1 つの DDL の形。`pre` は両世界で先に確定させる準備、`ddls` は世界 A が Tx に積み世界 B が先に確定させる DDL、
/// `dml` は両世界が Tx の中で流す未コミットの書き込み、`queries` は `(文, 期待する簡約表示)`。
struct Family {
    name: &'static str,
    pre: Vec<String>,
    ddls: Vec<&'static str>,
    dml: Vec<String>,
    queries: Vec<(&'static str, &'static str)>,
}

fn families() -> Vec<Family> {
    let seed_c = SEED_C.to_string();
    vec![
        // 表を作った同じ Tx で未コミットの行を検索する。
        Family {
            name: "create-table",
            pre: vec![],
            ddls: vec![CREATE],
            dml: vec![
                ins("a.md", "alpha alpha alpha", "o1"),
                ins("b.md", "alpha beta", "o2"),
                ins("z.md", "gamma", "o3"),
            ],
            queries: vec![
                (SELECT, "SELECT 2 [a.md;b.md]"),
                (
                    "SELECT path, body FROM files WHERE path = 'a.md' USING PLAN('find alpha') LIMIT 10",
                    "SELECT 1 [a.md,alpha alpha alpha]",
                ),
                (
                    "SELECT path FROM files USING PLAN('find alpha') LIMIT 1",
                    "SELECT 1 [a.md]",
                ),
            ],
        },
        // 表を作り、同じ Tx で列も足す。
        Family {
            name: "create-and-alter",
            pre: vec![],
            ddls: vec![CREATE, ADD_COL],
            dml: vec![
                ins_tag("a.md", "alpha alpha alpha", "t1", "o1"),
                ins("b.md", "alpha beta", "o2"),
            ],
            queries: vec![
                (
                    "SELECT path, tag FROM files USING PLAN('find alpha') LIMIT 10",
                    "SELECT 2 [a.md,t1;b.md,NULL]",
                ),
                (
                    "SELECT path FROM files WHERE tag IS NULL USING PLAN('find alpha') LIMIT 10",
                    "SELECT 1 [b.md]",
                ),
                (
                    "SELECT path, tag FROM files USING PLAN('find alpha') LIMIT 1",
                    "SELECT 1 [a.md,t1]",
                ),
            ],
        },
        // 確定済みの表へ列を足す。確定済みの行（`c.md`）と未コミットの行・未コミットの更新が混ざる。
        Family {
            name: "alter-table",
            pre: vec![CREATE.to_string(), seed_c.clone()],
            ddls: vec![ADD_COL],
            dml: vec![
                ins_tag("a.md", "alpha alpha alpha", "t1", "o1"),
                "UPDATE files SET tag = 'u' WHERE path = 'c.md'".to_string(),
            ],
            queries: vec![
                (
                    "SELECT path, tag FROM files USING PLAN('find alpha') LIMIT 10",
                    "SELECT 2 [a.md,t1;c.md,u]",
                ),
                (
                    "SELECT path FROM files WHERE tag = 'u' USING PLAN('find alpha') LIMIT 10",
                    "SELECT 1 [c.md]",
                ),
                (
                    "SELECT path, tag FROM files USING PLAN('find alpha') LIMIT 1",
                    "SELECT 1 [a.md,t1]",
                ),
            ],
        },
        // 確定済みの表へ索引を作る。
        Family {
            name: "create-index",
            pre: vec![CREATE.to_string(), seed_c],
            ddls: vec![CREATE_INDEX],
            dml: vec![ins("a.md", "alpha alpha alpha", "o1")],
            queries: vec![
                (SELECT, "SELECT 2 [a.md;c.md]"),
                (
                    "SELECT path, body FROM files WHERE path = 'c.md' USING PLAN('find alpha') LIMIT 10",
                    "SELECT 1 [c.md,alpha alpha]",
                ),
                (
                    "SELECT path FROM files USING PLAN('find alpha') LIMIT 1",
                    "SELECT 1 [a.md]",
                ),
            ],
        },
    ]
}

/// 世界 A と世界 B で 1 文を観測する。返り値は `(A, B)`。
fn pair(label: &str, fam: &Family, entry: Entry, sql: &str, tenant: &str) -> (String, String) {
    let wa = world(&format!("sql3743m-a-{label}"));
    let mut sa = operator(tenant);
    for p in &fam.pre {
        auto(&wa, tenant, &mut sa, p);
    }
    let a = observe_one(&wa, tenant, entry, &mut sa, &fam.ddls, &fam.dml, sql);

    let wb = world(&format!("sql3743m-b-{label}"));
    let mut sb = operator(tenant);
    for p in fam
        .pre
        .iter()
        .map(String::as_str)
        .chain(fam.ddls.iter().copied())
    {
        auto(&wb, tenant, &mut sb, p);
    }
    let b = observe_one(&wb, tenant, entry, &mut sb, &[], &fam.dml, sql);
    (a, b)
}

const ENTRIES: [Entry; 3] = [Entry::Simple, Entry::Ext, Entry::Implicit];

/// 受入基準: CREATE TABLE・ALTER TABLE・CREATE INDEX の後の `SELECT ... USING PLAN`（表を明示する形・絞り込みつき・
/// `LIMIT`）が、基準の世界と簡易クエリ・拡張クエリ・暗黙 Tx のすべての入口で一致し、絶対値（件数・行の値・状態）も固定する。
#[test]
fn using_plan_select_after_ddl_matches_the_committed_ddl_oracle_in_every_entry() {
    for fam in families() {
        for entry in ENTRIES {
            for (i, (sql, want)) in fam.queries.iter().enumerate() {
                let (a, b) = pair(
                    &format!("{}-{entry:?}-{i}", fam.name),
                    &fam,
                    entry,
                    sql,
                    "alice",
                );
                assert_eq!(a, b, "{} {entry:?} {sql}", fam.name);
                assert_eq!(
                    a,
                    format!("{want} [InTransaction]"),
                    "{} {entry:?} {sql}",
                    fam.name
                );
            }
        }
    }
}

/// `EXPLAIN SELECT ... USING PLAN` は計画と世代照合だけで完結し、基準の世界と全行一致する（拡張クエリ・暗黙 Tx でも）。
#[test]
fn explain_using_plan_after_ddl_matches_the_committed_ddl_oracle() {
    let want = "EXPLAIN [search_terms[0]: alpha;path_hint: (none);kind_hint: (none);mode: recall;mode_source: default;engine: (custom_provider);ann_plan: unknown_custom_provider;scalar_plan: plain_scan] [InTransaction]";
    for fam in families() {
        for entry in ENTRIES {
            let (a, b) = pair(
                &format!("x-{}-{entry:?}", fam.name),
                &fam,
                entry,
                "EXPLAIN SELECT path FROM files USING PLAN('find alpha') LIMIT 1",
                "alice",
            );
            assert_eq!(a, b, "{} {entry:?}", fam.name);
            assert_eq!(a, want, "{} {entry:?}", fam.name);
        }
    }
}

/// `EXPLAIN ANALYZE ... USING PLAN` は受理ではなく、基準の世界と同じ SQLSTATE・文言の拒否のまま（LLM・embedder の I/O を
/// 伴うため。#2054 の意図的な拒否）。簡易クエリは Tx を `Failed` にし、拡張クエリは Parse の段で止まって Tx を保ち、
/// 暗黙 Tx は中止で `Idle` に戻る。
// intentional: docs/design/explain-search-engine-exposure.md
#[test]
fn explain_analyze_using_plan_after_ddl_is_rejected_like_the_committed_ddl_oracle() {
    let msg = "0A000: feature not supported: EXPLAIN ANALYZE is not supported with USING PLAN";
    for fam in families() {
        for (entry, status) in [
            (Entry::Simple, "Failed"),
            (Entry::Ext, "InTransaction"),
            (Entry::Implicit, "Idle"),
        ] {
            let (a, b) = pair(
                &format!("an-{}-{entry:?}", fam.name),
                &fam,
                entry,
                "EXPLAIN ANALYZE SELECT path FROM files USING PLAN('find alpha') LIMIT 1",
                "alice",
            );
            assert_eq!(a, b, "{} {entry:?}", fam.name);
            assert_eq!(a, format!("{msg} [{status}]"), "{} {entry:?}", fam.name);
        }
    }
}

/// DML なしの形（DDL だけを積んだ Tx。書き込みの記録が無く、`dirty` でない）も、確定済みの表を読まずに同じ Tx の定義を読む。
/// `has_ddl` が真なら `read_source` は常に `Writer` を返す（`!started && dirty なし` の腕に入らない）ため、
/// 確定済みスナップショットの経路へ落ちて「新しい列・表が見えない」ことが起きない。
#[test]
fn ddl_only_tx_without_dml_reads_the_same_tx_definition() {
    let seed_c = SEED_C.to_string();
    type DdlOnlyCase<'a> = (&'a str, Vec<String>, Vec<&'static str>, &'a str, &'a str);
    let cases: Vec<DdlOnlyCase> = vec![
        // 表を作っただけ: 0 行。
        ("create-only", vec![], vec![CREATE], SELECT, "SELECT 0 []"),
        // 確定済みの表へ列を足しただけ: 確定済みの行が新しい列 NULL で見える。
        (
            "alter-only",
            vec![CREATE.to_string(), seed_c.clone()],
            vec![ADD_COL],
            "SELECT path, tag FROM files USING PLAN('find alpha') LIMIT 10",
            "SELECT 1 [c.md,NULL]",
        ),
        // 索引を作っただけ。
        (
            "index-only",
            vec![CREATE.to_string(), seed_c],
            vec![CREATE_INDEX],
            SELECT,
            "SELECT 1 [c.md]",
        ),
    ];
    for (name, pre, ddls, sql, want) in cases {
        let fam = Family {
            name: "ddl-only",
            pre,
            ddls,
            dml: vec![],
            queries: vec![],
        };
        for entry in ENTRIES {
            let (a, b) = pair(&format!("{name}-{entry:?}"), &fam, entry, sql, "alice");
            assert_eq!(a, b, "{name} {entry:?}");
            assert_eq!(a, format!("{want} [InTransaction]"), "{name} {entry:?}");
        }
    }
}

/// 存在しない表の `USING PLAN`: 同じ DDL を積んだ Tx と基準の世界で `42P01`・文言が一致し、Tx は `Failed`。
/// 拒否の前に別の拒否で `Failed` になっていない専用の Tx で流す（`25P02` 同士の比較にならない）。
#[test]
fn using_plan_on_missing_table_reaches_the_undefined_table_path() {
    let fam = Family {
        name: "missing",
        pre: vec![],
        ddls: vec![CREATE],
        dml: vec![ins("a.md", "alpha", "o1")],
        queries: vec![],
    };
    for entry in ENTRIES {
        let (a, b) = pair(
            &format!("nope-{entry:?}"),
            &fam,
            entry,
            "SELECT path FROM nope USING PLAN('find alpha') LIMIT 10",
            "alice",
        );
        assert_eq!(a, b, "{entry:?}");
        // 拡張クエリは Parse の段で止まり Tx を保つ。
        let status = match entry {
            Entry::Ext => "InTransaction",
            Entry::Simple => "Failed",
            Entry::Implicit => "Idle",
        };
        assert_eq!(
            a,
            format!("42P01: undefined table: nope [{status}]"),
            "{entry:?}"
        );
    }
}

/// プランの生成の失敗・拒否・期限切れ（LLM の失敗の 6 種と応答の不正）は、基準の世界と SQLSTATE・文言が一致し、
/// Tx は `Failed` になる。`COMMIT` を送っても書き込みは何も残らず、DDL を積んだ世界では表自体も残らない。
#[test]
fn plan_failures_after_ddl_match_the_oracle_and_leave_nothing() {
    let cases: Vec<(&str, Behavior, &str)> = vec![
        (
            "not-json",
            Behavior::NotJson,
            "query planning llm returned an invalid response",
        ),
        (
            "unavailable",
            Behavior::Fail(PlanError::Unavailable),
            "query planning llm unavailable",
        ),
        (
            "timeout",
            Behavior::Fail(PlanError::Timeout),
            "query planning llm request timed out",
        ),
        (
            "invalid",
            Behavior::Fail(PlanError::InvalidResponse),
            "query planning llm returned an invalid response",
        ),
        (
            "too-large",
            Behavior::Fail(PlanError::ResponseTooLarge),
            "query planning llm response exceeded the size limit",
        ),
        (
            "prompt-too-large",
            Behavior::Fail(PlanError::PromptTooLarge),
            "query planning prompt exceeded the size limit",
        ),
        (
            "unsafe-target",
            Behavior::Fail(PlanError::UnsafeTarget),
            "query planning llm target must resolve to a loopback address",
        ),
    ];
    for (name, behavior, text) in cases {
        let want = format!(
            "XX000: internal error: USING PLAN query expansion failed: core query planning error: {text} [Failed]"
        );
        let run_one = |ddl_in_tx: bool| -> (String, String) {
            let w = world(&format!("sql3743pf-{name}-{ddl_in_tx}"));
            w.set_behavior(behavior.clone());
            let mut s = operator("alice");
            if !ddl_in_tx {
                auto(&w, "alice", &mut s, CREATE);
            }
            let mut t = w.core.new_session_transaction();
            ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
            if ddl_in_tx {
                ok(&w.core, "alice", &mut s, &mut t, CREATE);
            }
            ok(
                &w.core,
                "alice",
                &mut s,
                &mut t,
                &ins("a.md", "alpha", "o1"),
            );
            let r = run(&w.core, "alice", &mut s, &mut t, SELECT);
            let out = format!("{} [{:?}]", shown(&r), t.status());
            // 失敗した Tx の COMMIT は ROLLBACK として働く（何も確定しない）。
            let _ = run(&w.core, "alice", &mut s, &mut t, "COMMIT");
            let after = shown(&w.core.execute_sql_in_session(
                &ctx("alice"),
                &mut SessionState::default(),
                "SELECT path FROM files",
            ));
            (out, after)
        };
        let (a, a_after) = run_one(true);
        let (b, b_after) = run_one(false);
        assert_eq!(a, b, "{name}");
        assert_eq!(a, want, "{name}");
        // 確定した状態: DDL を積んだ世界は表ごと消え、基準の世界は表が残り行は 0。
        assert_eq!(a_after, "42P01: undefined table: files", "{name}");
        assert_eq!(b_after, "SELECT 0 []", "{name}");
    }
}

/// LLM の呼び出しの途中で世代が進むと、autocommit の `USING PLAN` は固定文言の `Internal` で stale な計画を拒否する
/// （`check_using_plan_generation` を DDL 済みの Tx と共有する）。DDL を積んだ Tx では writer を握っているため、
/// 他の書き込みが LLM の呼び出しの途中に割り込めず、この経路は構造的に起こせない（前後の世代は常に一致する）。
/// 固定文言は他テナント・他クエリの書き込みの有無を漏らさない（対象表名も含まない）。
#[test]
fn generation_change_during_expansion_is_rejected_with_the_fixed_text_in_autocommit() {
    struct Hooked {
        core: Arc<OnceLock<&'static EngineCore>>,
        fired: Mutex<bool>,
    }
    impl LlmClient for Hooked {
        fn complete(&self, _prompt: &str) -> Result<String, PlanError> {
            let mut fired = self.fired.lock().expect("lock");
            if !*fired {
                *fired = true;
                let core = self.core.get().expect("core set");
                let mut s = SessionState::default();
                core.execute_sql_in_session(&ctx("alice"), &mut s, &ins("w.md", "alpha", "hook"))
                    .expect("concurrent write");
            }
            Ok(EXPANSION.to_string())
        }
    }
    let path = unique_db_path("sql3743-gen");
    let _guard = CleanupGuard(path.clone());
    let slot: Arc<OnceLock<&'static EngineCore>> = Arc::new(OnceLock::new());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open"),
        Box::new(CpuScalarProvider),
    )
    .with_query_planner(Box::new(Hooked {
        core: slot.clone(),
        fired: Mutex::new(false),
    }))
    .with_embedder(Box::new(HashingEmbedder::new(DIM).expect("dim")));
    // テスト専用: LLM スタブが同じ core へ書き込むため `'static` にする（プロセス終了まで保持）。
    let core: &'static EngineCore = Box::leak(Box::new(core));
    slot.set(core).ok();
    let mut s = operator("alice");
    core.execute_sql_in_session(&ctx("alice"), &mut s, CREATE)
        .expect("create");
    core.execute_sql_in_session(&ctx("alice"), &mut s, &ins("a.md", "alpha", "o1"))
        .expect("insert");
    let e: SqlSurfaceError = core
        .execute_sql_in_session(&ctx("alice"), &mut s, SELECT)
        .expect_err("stale plan");
    assert_eq!(e.wire_code(), "XX000");
    assert_eq!(
        e.to_string(),
        "internal error: table generation changed during USING PLAN query expansion; rejecting stale plan"
    );
    // 次の文は（フックは 1 回きりなので）新しい世代で受理され、割り込んだ行も見える。
    let r = core
        .execute_sql_in_session(&ctx("alice"), &mut s, SELECT)
        .expect("retry");
    assert!(matches!(r, SqlOutcome::Query(_)));
}

/// ポリシー適用表（RLS）の `USING PLAN` は、DDL を積んだ Tx でも基準の世界と同じ固定文言の拒否のまま（辞書の構築が
/// ポリシーを素通りしない。fail-closed）。文言は行の有無・件数に依らない。
#[test]
fn policy_applied_table_stays_rejected_with_the_same_text_as_the_oracle() {
    let pre = vec![
        CREATE.to_string(),
        "ALTER TABLE files ENABLE ROW LEVEL SECURITY".to_string(),
        "CREATE POLICY p_sel ON files FOR SELECT USING (path <> 'zzz')".to_string(),
        "CREATE POLICY p_ins ON files FOR INSERT WITH CHECK (path <> 'zzz')".to_string(),
    ];
    let want = "XX000: internal error: USING PLAN query expansion failed: core catalog error: invalid catalog data: row-level security policies are not yet supported for this query form";
    for (rows, dml) in [("none", vec![]), ("some", vec![ins("a.md", "alpha", "o1")])] {
        let fam = Family {
            name: "policy",
            pre: pre.clone(),
            ddls: vec![ADD_COL],
            dml,
            queries: vec![],
        };
        for (entry, status) in [
            (Entry::Simple, "Failed"),
            (Entry::Ext, "Failed"),
            (Entry::Implicit, "Idle"),
        ] {
            let (a, b) = pair(
                &format!("pol-{rows}-{entry:?}"),
                &fam,
                entry,
                SELECT,
                "alice",
            );
            assert_eq!(a, b, "{rows} {entry:?}");
            assert_eq!(a, format!("{want} [{status}]"), "{rows} {entry:?}");
        }
    }
}
