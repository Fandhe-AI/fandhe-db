//! DDL を積んだ Tx の `SELECT ... USING PLAN` の残る拒否の固定文言（SQL-80 のポインタ、Issue #3743。設計記録:
//! `docs/design/explicit-transaction.md` の「#3743 の実装記録」）。
//!
//! 残る拒否（`removed`・`schema_changed`・`guarded` の Tx、`INSERT ... SELECT` の内側の `USING PLAN`、
//! `EXPLAIN ANALYZE ... USING PLAN`）は固定文言で、対象の名前・存在・件数を含まない。対象が有る場合と無い場合で
//! `to_string()` が一致することを比べて固定する。

use crate::sql3743_common::*;

const CREATE_B: &str =
    "CREATE TABLE files_b (path TEXT NOT NULL, body TEXT NOT NULL, embedding VECTOR(8))";

fn run_in_tx(w: &World, ddls: &[&str], sql: &str) -> String {
    let mut s = owner("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    for q in ddls {
        ok(&w.core, "alice", &mut s, &mut t, q);
    }
    let r = run(&w.core, "alice", &mut s, &mut t, sql);
    let out = format!("{} [{:?}]", shown(&r), t.status());
    let _ = run(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
    out
}

fn base_world(label: &str) -> World {
    let w = world(label);
    let mut s = operator("alice");
    for q in [
        CREATE,
        CREATE_B,
        "CREATE ROLE ra",
        "CREATE ROLE rr",
        "CREATE TABLE other (k INTEGER)",
    ] {
        auto(&w, "alice", &mut s, q);
    }
    w
}

// 要素つき作成は `schema_reshaped`（空の SCHEMA を足しただけの形は Issue #3748 で受理に変わった）。
const SCHEMA_CLOSED: (&str, &str) = (
    "CREATE SCHEMA ss CREATE TABLE sst (k INTEGER)",
    "0A000: not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet [Failed]",
);
const REMOVED_CLOSED: (&str, &str) = (
    "ALTER TABLE other RENAME TO other_rn ;; ALTER TABLE other_rn RENAME TO other",
    "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet [Failed]",
);
const GUARDED_CLOSED: (&str, &str) = (
    "CREATE ROLE rx ;; ALTER TABLE files ENABLE ROW LEVEL SECURITY",
    "0A000: not supported inside an explicit transaction: this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet [Failed]",
);

/// 閉じた Tx の状態（DDL `ddl` の後）の `USING PLAN` の `SELECT` は固定文言 `want`（Tx は `Failed`）。文言は対象の名前・存在・件数を
/// 含まず、別の既存の表を対象にしても `to_string()` が一致する。存在しない表は（従来どおり）構文の段の `42P01` が先に返る。
fn assert_fixed_rejection((ddl, want): (&str, &str)) {
    let mut seen = Vec::new();
    for target in ["files", "files_b"] {
        let w = base_world(&format!("sql3743rj-{target}-{}", ddl.len()));
        let q = format!("SELECT path FROM {target} USING PLAN('find alpha') LIMIT 5");
        let got = run_in_tx(&w, &[ddl], &q);
        assert_eq!(got, want, "{ddl} {target}");
        assert!(
            !got.contains(target),
            "{ddl} {target}: the text names the target"
        );
        seen.push(got);
    }
    assert_eq!(seen[0], seen[1], "{ddl}");
    let w = base_world(&format!("sql3743rj-nope-{}", ddl.len()));
    let got = run_in_tx(&w, &[ddl], "SELECT path FROM nope USING PLAN('x') LIMIT 5");
    assert_eq!(got, "42P01: undefined table: nope [Failed]", "{ddl}");
}

/// `schema_changed`（SCHEMA の DDL）の Tx の `USING PLAN` は従来どおり固定文言の拒否。
// intentional: docs/design/explicit-transaction.md
#[test]
fn schema_changed_tx_keeps_the_fixed_rejection_text_regardless_of_the_target() {
    assert_fixed_rejection(SCHEMA_CLOSED);
}

/// `removed`（名前が消える DDL）の Tx の `USING PLAN` は従来どおり固定文言の拒否（残る形の網羅は `sql3787_removed_rejections`）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn removed_tx_keeps_the_fixed_rejection_text_regardless_of_the_target() {
    assert_fixed_rejection(REMOVED_CLOSED);
}

/// 結線済みの `guarded` の混在（ロールとポリシー）の Tx の `USING PLAN` は受理され、結果は同じ DDL を先に確定させた世界（オラクル）と一致する。
#[test]
fn guarded_mixture_tx_matches_the_committed_ddl_oracle() {
    let (ddl, _) = GUARDED_CLOSED;
    let ddls: Vec<&str> = ddl.split(" ;; ").collect();
    for target in ["files", "files_b"] {
        let q = format!("SELECT path FROM {target} USING PLAN('find alpha') LIMIT 5");
        let w = base_world(&format!("sql3743rj-g-{target}"));
        let got = run_in_tx(&w, &ddls, &q);
        let wb = base_world(&format!("sql3743rj-gb-{target}"));
        let mut s = operator("alice");
        for d in &ddls {
            auto(&wb, "alice", &mut s, d);
        }
        let want = run_in_tx(&wb, &[], &q);
        assert_eq!(got, want, "{target}");
        assert!(!got.contains("after privilege"), "{target}: {got}");
    }
}

/// `INSERT ... SELECT` の内側の `USING PLAN` は、DDL の有無によらず autocommit でも同じ `0A000`（LLM・embedder の I/O を
/// 伴うため。`insert-select.md` の「内側 SELECT の検証」の節）。DDL を積んだ Tx は、DDL を積んでいない Tx と SQLSTATE・
/// 文言が一致し、対象の表が違っても文言は同じで、対象の名前を含まない。
// intentional: docs/design/insert-select.md
#[test]
fn inner_using_plan_of_insert_select_is_rejected_like_the_committed_ddl_oracle() {
    let want =
        "0A000: feature not supported: INSERT ... SELECT with USING PLAN is not supported [Failed]";
    for target in ["files", "files_b"] {
        let w = base_world(&format!("sql3743rj-inner-{target}"));
        let q = format!(
            "INSERT INTO files (path, body) SELECT path, body FROM {target} USING PLAN('x') LIMIT 5"
        );
        let a = run_in_tx(&w, &[ADD_COL], &q);
        // 基準: 同じ DDL を先に確定させた世界。
        let wb = base_world(&format!("sql3743rj-inner-b-{target}"));
        let mut s = operator("alice");
        auto(&wb, "alice", &mut s, ADD_COL);
        let b = run_in_tx(&wb, &[], &q);
        assert_eq!(a, b, "{target}");
        assert_eq!(a, want, "{target}");
    }
}

/// `EXPLAIN ANALYZE ... USING PLAN` は対象の表が違っても同じ固定文言で、DDL を積んだ Tx と基準の世界で一致する。
// intentional: docs/design/explain-search-engine-exposure.md
#[test]
fn explain_analyze_using_plan_rejection_text_is_the_same_for_every_target() {
    let want =
        "0A000: feature not supported: EXPLAIN ANALYZE is not supported with USING PLAN [Failed]";
    for target in ["files", "files_b"] {
        let w = base_world(&format!("sql3743rj-an-{target}"));
        let q = format!("EXPLAIN ANALYZE SELECT path FROM {target} USING PLAN('x') LIMIT 5");
        let a = run_in_tx(&w, &[ADD_COL], &q);
        let wb = base_world(&format!("sql3743rj-an-b-{target}"));
        let mut s = operator("alice");
        auto(&wb, "alice", &mut s, ADD_COL);
        let b = run_in_tx(&wb, &[], &q);
        assert_eq!(a, b, "{target}");
        assert_eq!(a, want, "{target}");
    }
}

/// ビュー・マテリアライズドビューを `USING PLAN` の対象にする形（検索対象の表ではないため `42P01`）は、DDL を積んだ Tx と基準の世界（同じ DDL を先に確定させた
/// 世界）で SQLSTATE・文言が一致する。
#[test]
fn view_targets_match_the_committed_ddl_oracle() {
    for ddl in [
        "CREATE VIEW vw AS SELECT path, body FROM files",
        "CREATE MATERIALIZED VIEW mv AS SELECT path, body FROM files",
    ] {
        let name = if ddl.contains("MATERIALIZED") {
            "mv"
        } else {
            "vw"
        };
        let q = format!("SELECT path FROM {name} USING PLAN('find alpha') LIMIT 5");
        let wa = base_world(&format!("sql3743rj-v-a-{name}"));
        let a = run_in_tx(&wa, &[ddl], &q);
        let wb = base_world(&format!("sql3743rj-v-b-{name}"));
        let mut s = operator("alice");
        auto(&wb, "alice", &mut s, ddl);
        let b = run_in_tx(&wb, &[], &q);
        assert_eq!(a, b, "{name}");
        assert_eq!(
            a,
            format!("42P01: undefined table: {name} [Failed]"),
            "{name}"
        );
    }
}
