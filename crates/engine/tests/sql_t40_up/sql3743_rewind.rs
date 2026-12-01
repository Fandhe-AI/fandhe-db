//! DDL を積んだ Tx の `SELECT ... USING PLAN` の巻き戻しとキャッシュ（SQL-80 のポインタ、Issue #3743。設計記録:
//! `docs/design/explicit-transaction.md` の「#3743 の実装記録」）。
//!
//! 固定するのは次の 2 つ。
//! - COMMIT・ROLLBACK・DDL の前後の `SAVEPOINT` への `ROLLBACK TO`・戻した後の積み直しの各段で、Tx の中の結果が
//!   「同じ DDL を先に確定させた世界の Tx」（DDL の前後の `SAVEPOINT` が絡む段は「DDL を一度も流さない世界」）と一致し、
//!   Tx の後の autocommit・別セッションの結果も絶対値で固定されること。COMMIT の後にだけ別セッションから見える。
//! - ROLLBACK した Tx の書き込みが、同じテーブル世代が再利用された後でも、世代を鍵にするキャッシュ（辞書・疎索引・
//!   `relation_snapshot` など）を介して別セッション・別テナントの結果・LLM のプロンプトへ漏れないこと。

use engine::sql::mode::SessionState;

use crate::sql3743_common::*;

fn ins(path: &str, body: &str, op: &str) -> String {
    format!("INSERT INTO files (path, body) VALUES ('{path}', '{body}') USING OPERATION_ID '{op}'")
}

/// `steps` を流した後に `end`（`COMMIT`／`ROLLBACK`）で Tx を閉じ、閉じた後の autocommit（alice）を返す。
fn trace_end(
    w: &World,
    s: &mut SessionState,
    steps: &[String],
    end: &str,
) -> (Vec<String>, String) {
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", s, &mut t, "BEGIN");
    let mut out = Vec::new();
    for sql in steps {
        let r = run(&w.core, "alice", s, &mut t, sql);
        out.push(format!("{} [{:?}]", shown(&r), t.status()));
    }
    ok(&w.core, "alice", s, &mut t, end);
    (out, autocommit(w, "alice", SELECT))
}

fn autocommit(w: &World, tenant: &str, sql: &str) -> String {
    shown(
        &w.core
            .execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql),
    )
}

/// DDL の後の `SAVEPOINT` と、COMMIT／ROLLBACK の終端。DDL を積んだ世界 A の Tx の中の各段は、DDL を先に確定させた世界 B の
/// Tx と一致する。Tx の後の autocommit・Tx の最中の別セッション（同じテナント・別テナント）も固定する。
#[test]
fn savepoint_after_ddl_rewinds_to_the_same_state_as_the_committed_ddl_oracle() {
    for end in ["COMMIT", "ROLLBACK"] {
        let steps = |with_ddl: bool| -> Vec<String> {
            let mut v = vec![];
            if with_ddl {
                v.push(CREATE.to_string());
            }
            v.extend([
                "SAVEPOINT sp".to_string(),
                ins("a.md", "alpha alpha", "o1"),
                SELECT.to_string(),
                "ROLLBACK TO sp".to_string(),
                SELECT.to_string(),
                ins("b.md", "alpha", "o2"),
                SELECT.to_string(),
            ]);
            v
        };
        let wa = world(&format!("sql3743r-a-{end}"));
        let mut sa = operator("alice");
        let mut ta = wa.core.new_session_transaction();
        let mut a = Vec::new();
        ok(&wa.core, "alice", &mut sa, &mut ta, "BEGIN");
        for sql in steps(true) {
            let r = run(&wa.core, "alice", &mut sa, &mut ta, &sql);
            a.push(format!("{} [{:?}]", shown(&r), ta.status()));
        }
        // Tx の最中: 未コミットの表は同じテナントの別セッションにも別テナントにも見えない。
        let mid_a = (
            autocommit(&wa, "alice", SELECT),
            autocommit(&wa, "bob", SELECT),
        );
        ok(&wa.core, "alice", &mut sa, &mut ta, end);
        let after_a = (
            autocommit(&wa, "alice", SELECT),
            autocommit(&wa, "bob", SELECT),
        );

        let wb = world(&format!("sql3743r-b-{end}"));
        let mut sb = operator("alice");
        auto(&wb, "alice", &mut sb, CREATE);
        let mut tb = wb.core.new_session_transaction();
        let mut b = Vec::new();
        ok(&wb.core, "alice", &mut sb, &mut tb, "BEGIN");
        for sql in steps(false) {
            let r = run(&wb.core, "alice", &mut sb, &mut tb, &sql);
            b.push(format!("{} [{:?}]", shown(&r), tb.status()));
        }
        let mid_b = (
            autocommit(&wb, "alice", SELECT),
            autocommit(&wb, "bob", SELECT),
        );
        ok(&wb.core, "alice", &mut sb, &mut tb, end);
        let after_b = (
            autocommit(&wb, "alice", SELECT),
            autocommit(&wb, "bob", SELECT),
        );

        // DDL の文そのもの（A の先頭 1 件）を除いて一致する。
        assert_eq!(a[1..], b[..], "{end}");
        assert_eq!(
            b,
            vec![
                "Savepoint [InTransaction]".to_string(),
                "Insert(InsertOutcome { rows_affected: 1, incremental: None }) [InTransaction]"
                    .to_string(),
                "SELECT 1 [a.md] [InTransaction]".to_string(),
                "Rollback [InTransaction]".to_string(),
                "SELECT 0 [] [InTransaction]".to_string(),
                "Insert(InsertOutcome { rows_affected: 1, incremental: None }) [InTransaction]"
                    .to_string(),
                "SELECT 1 [b.md] [InTransaction]".to_string(),
            ],
            "{end}"
        );
        // Tx の最中の別セッション: 世界 A は表が未コミットで見えない。世界 B は確定済みの表の 0 行（未コミットの行は見えない）。
        assert_eq!(mid_a.0, "42P01: undefined table: files", "{end}");
        assert_eq!(mid_a.1, "42P01: undefined table: files", "{end}");
        assert_eq!(mid_b.0, "SELECT 0 []", "{end}");
        // Tx の後: COMMIT は表と行（b.md）を別セッションへ見せ、ROLLBACK は A では表ごと消え、B では 0 行。
        if end == "COMMIT" {
            assert_eq!(after_a.0, "SELECT 1 [b.md]");
            assert_eq!(after_a.0, after_b.0);
            assert_eq!(after_a.1, after_b.1);
            // 別テナントは alice の行を見ない（表の定義は public で共有されるが行は alice のもの）。
            assert_eq!(after_a.1, "SELECT 0 []");
        } else {
            assert_eq!(after_a.0, "42P01: undefined table: files");
            assert_eq!(after_a.1, "42P01: undefined table: files");
            assert_eq!(after_b.0, "SELECT 0 []");
        }
    }
}

/// DDL の前の `SAVEPOINT` への `ROLLBACK TO`: 表が消えて古い定義（DDL を一度も流さない世界）の `42P01` に戻り、
/// 復帰の後に DDL を積み直すと、DDL を先に確定させた世界の Tx と一致する。Tx の後の autocommit も固定する。
#[test]
fn savepoint_before_ddl_rewinds_to_the_old_definition_and_restacking_matches_the_oracle() {
    for end in ["COMMIT", "ROLLBACK"] {
        let restack = [
            "SAVEPOINT sp".to_string(),
            CREATE.to_string(),
            ins("a.md", "alpha alpha", "o1"),
            SELECT.to_string(),
            "ROLLBACK TO sp".to_string(),
            // 古い定義: 表が無い。
            SELECT.to_string(),
            "ROLLBACK TO sp".to_string(),
            // 積み直し。
            CREATE.to_string(),
            ins("b.md", "alpha", "o2"),
            SELECT.to_string(),
        ];
        let wa = world(&format!("sql3743s-a-{end}"));
        let (a, a_after) = trace_end(&wa, &mut operator("alice"), &restack, end);

        // 古い定義の基準: DDL を一度も流さない世界。
        let wn = world(&format!("sql3743s-n-{end}"));
        let (n, n_after) = trace_end(
            &wn,
            &mut operator("alice"),
            &[
                "SAVEPOINT sp".to_string(),
                SELECT.to_string(),
                "ROLLBACK TO sp".to_string(),
            ],
            end,
        );
        // 積み直しの基準: DDL を先に確定させた世界。
        let wb = world(&format!("sql3743s-b-{end}"));
        let mut sb = operator("alice");
        auto(&wb, "alice", &mut sb, CREATE);
        let (b, b_after) = trace_end(
            &wb,
            &mut sb,
            &[ins("b.md", "alpha", "o2"), SELECT.to_string()],
            end,
        );

        assert_eq!(a[5], "42P01: undefined table: files [Failed]", "{end}");
        assert_eq!(a[5], n[1], "{end}: old definition");
        assert_eq!(a[3], "SELECT 1 [a.md] [InTransaction]", "{end}");
        assert_eq!(a[6], "Rollback [InTransaction]", "{end}");
        assert_eq!(a[9], b[1], "{end}: restacked");
        assert_eq!(a[9], "SELECT 1 [b.md] [InTransaction]", "{end}");
        // 積み直した後の終端: COMMIT は基準（DDL を確定させた世界）と同じ、ROLLBACK は DDL を一度も流さない世界と同じ。
        if end == "COMMIT" {
            assert_eq!(a_after, b_after);
            assert_eq!(a_after, "SELECT 1 [b.md]");
        } else {
            assert_eq!(a_after, n_after);
            assert_eq!(a_after, "42P01: undefined table: files");
        }

        // 積み直さずに終端: どちらでも表も行も残らず、DDL を一度も流さない世界と同じ。
        let wr = world(&format!("sql3743s-r-{end}"));
        let (_, r_after) = trace_end(
            &wr,
            &mut operator("alice"),
            &[
                "SAVEPOINT sp".to_string(),
                CREATE.to_string(),
                ins("a.md", "alpha", "o1"),
                "ROLLBACK TO sp".to_string(),
            ],
            end,
        );
        assert_eq!(r_after, n_after, "{end}: no restack");
        assert_eq!(
            r_after, "42P01: undefined table: files",
            "{end}: no restack"
        );
    }
}

/// 終端まで通した版（上の `trace` は Tx を閉じないため、Tx の後の autocommit を確かめる専用）。DDL の前の `SAVEPOINT` へ
/// 戻して積み直した Tx は、COMMIT で表と行を確定し、ROLLBACK で何も残さない。
#[test]
fn restacked_ddl_commits_or_rolls_back_as_a_whole() {
    for end in ["COMMIT", "ROLLBACK"] {
        let w = world(&format!("sql3743e-{end}"));
        let mut s = operator("alice");
        let mut t = w.core.new_session_transaction();
        for sql in [
            "BEGIN",
            "SAVEPOINT sp",
            CREATE,
            &ins("a.md", "alpha", "o1"),
            "ROLLBACK TO sp",
            CREATE,
            &ins("b.md", "alpha", "o2"),
            end,
        ] {
            ok(&w.core, "alice", &mut s, &mut t, sql);
        }
        if end == "COMMIT" {
            assert_eq!(autocommit(&w, "alice", SELECT), "SELECT 1 [b.md]");
            // 別テナントは alice の行を見ない（表の定義は public で共有されるが、行は alice のもの）。
            assert_eq!(autocommit(&w, "bob", SELECT), "SELECT 0 []");
        } else {
            assert_eq!(
                autocommit(&w, "alice", SELECT),
                "42P01: undefined table: files"
            );
            assert_eq!(
                autocommit(&w, "bob", SELECT),
                "42P01: undefined table: files"
            );
        }
    }
}

const WARM: [&str; 3] = [
    SELECT,
    "SELECT path, body FROM files WHERE path = 'c.md' USING PLAN('find alpha') LIMIT 10",
    "SELECT path FROM files USING PLAN('find alpha') LIMIT 1",
];

/// 世界を組む。`with_tx` が真なら、キャッシュを温めた後に「列を足して行を入れて `USING PLAN` を流し、ROLLBACK」する
/// Tx を挟む。両世界とも、その後に autocommit で書き込む（ROLLBACK した Tx の世代と同じ世代が再利用される）。
fn cache_world(label: &str, with_tx: bool) -> (World, Vec<String>) {
    let w = world(label);
    let mut s = operator("alice");
    auto(&w, "alice", &mut s, CREATE);
    auto(&w, "alice", &mut s, &ins("c.md", "alpha alpha", "c1"));
    let mut sb = operator("bob");
    auto(&w, "bob", &mut sb, &ins("c.md", "alpha bobword", "b1"));
    // 温める（辞書・疎索引・スナップショットのキャッシュが確定済みの世代で作られる）。
    for q in WARM {
        let _ = autocommit(&w, "alice", q);
        let _ = autocommit(&w, "bob", q);
    }
    let mut during = Vec::new();
    if with_tx {
        let mut t = w.core.new_session_transaction();
        for sql in [
            "BEGIN",
            ADD_COL,
            "INSERT INTO files (path, body, tag) VALUES ('r.md', 'alpha rolledword', 't') USING OPERATION_ID 'r1'",
        ] {
            ok(&w.core, "alice", &mut s, &mut t, sql);
        }
        for q in WARM {
            during.push(shown(&run(&w.core, "alice", &mut s, &mut t, q)));
        }
        ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
    }
    // 取り消した Tx と同じ世代を再利用する autocommit の書き込み。
    auto(&w, "alice", &mut s, &ins("d.md", "alpha deltaword", "d1"));
    (w, during)
}

/// ROLLBACK した Tx の書き込み・定義が、同じ世代が再利用された後の別セッション・別テナントの結果と LLM のプロンプトへ
/// 漏れない。Tx の最中は自分の未コミットの行が見え（絶対値）、Tx を一度も流さなかった世界と、ROLLBACK の後の全クエリ・
/// 全プロンプトが一致する。
#[test]
fn rolled_back_tx_never_reaches_other_sessions_through_the_reused_generation() {
    let (x, during) = cache_world("sql3743c-x", true);
    let (y, _) = cache_world("sql3743c-y", false);
    // Tx の最中は未コミットの行・列が見える。
    assert_eq!(during[0], "SELECT 2 [c.md;r.md]");
    assert_eq!(during[1], "SELECT 1 [c.md,alpha alpha]");
    // ROLLBACK の後（世代の再利用の後）の全クエリが、Tx を一度も流さなかった世界と一致する。
    for tenant in ["alice", "bob"] {
        for q in WARM {
            assert_eq!(
                autocommit(&x, tenant, q),
                autocommit(&y, tenant, q),
                "{tenant} {q}"
            );
        }
    }
    // 絶対値: alice は c.md と d.md、bob は c.md（alice の d.md・r.md は見えない）。
    assert_eq!(autocommit(&x, "alice", SELECT), "SELECT 2 [c.md;d.md]");
    assert_eq!(autocommit(&x, "bob", SELECT), "SELECT 1 [c.md]");
    // 列は ROLLBACK で消えている（基準と同じ拒否）。
    let tag_q = "SELECT path, tag FROM files USING PLAN('find alpha') LIMIT 10";
    assert_eq!(
        autocommit(&x, "alice", tag_q),
        autocommit(&y, "alice", tag_q)
    );
    assert!(autocommit(&x, "alice", tag_q).starts_with("42703:"));
    // プロンプト（辞書の語彙）: 各テナントの分を取り出して、基準の世界と一致し、他テナント・取り消した語彙を含まない。
    for (tenant, own, foreign) in [
        ("alice", "deltaword", ["bobword", "rolledword"]),
        ("bob", "bobword", ["deltaword", "rolledword"]),
    ] {
        let (mut px, mut py) = (Vec::new(), Vec::new());
        for (w, sink) in [(&x, &mut px), (&y, &mut py)] {
            let from = w.prompt_count();
            for q in WARM {
                let _ = autocommit(w, tenant, q);
            }
            *sink = w.prompts_since(from);
        }
        assert_eq!(px, py, "{tenant}");
        assert!(!px.is_empty(), "{tenant}: the planner is consulted");
        assert!(
            px.iter().any(|p| p.contains(own)),
            "{tenant}: own vocabulary reaches the planner"
        );
        for f in foreign {
            assert!(px.iter().all(|p| !p.contains(f)), "{tenant}: {f}");
        }
    }
}
