//! DDL 済みの Tx の `EXPLAIN [ANALYZE]` の残形の拡張クエリのテナント境界（SQL-80・SQL-76 のポインタ、Issue #4049。設計記録:
//! `docs/design/explicit-transaction.md` の「#4049 の実装記録」。手本は `sql3743_tenants.rs`）。
//!
//! alice・bob・carol の 3 テナントで、他テナントの行・同名の表（SCHEMA）が alice の拡張クエリの公告・結果・エラーに現れないこと、
//! alice の未コミットの書き込み・足した列が他セッション・他テナントに見えないことを固定する。

use crate::sql4049_common::*;

const LEAKS: [&str; 6] = ["bob", "carol", "bob-a", "carol-a", "bob-z", "carol-ua"];

fn leaks(text: &str) -> Vec<&'static str> {
    LEAKS.iter().copied().filter(|n| text.contains(n)).collect()
}

/// 形 × Parse の時点 × 段の観測が、他テナントの有り・無しで完全に一致し、他テナントの名前・値が現れない。
#[test]
fn others_never_change_alices_extended_answers() {
    for (name, sql, vals) in forms() {
        for at in [ParseAt::BeforeDdl, ParseAt::AfterDdl] {
            let mut seen = Vec::new();
            for others in [false, true] {
                let w = world(&format!("s4049t-{name}-{at:?}-{others}"));
                seed(&w, false, others);
                let mut s = operator("alice");
                let (mut t, p) = open(&w, &mut s, true, at, &sql);
                let st = stages(&w, "alice", &mut s, &mut t, &p, &vals);
                let text = format!("{st:?}");
                assert!(leaks(&text).is_empty(), "{name} {at:?}: {text}");
                seen.push(text);
            }
            assert_eq!(
                seen[0], seen[1],
                "{name} {at:?}: other tenants must not show"
            );
        }
    }
}

/// alice が他テナントだけが持つ SCHEMA 修飾の表を名指ししても、誰も持たない世界と同じ結果（存在しないものに見える）。
#[test]
fn other_tenant_schema_objects_look_absent() {
    for sql in [
        "EXPLAIN SELECT id FROM s.t",
        "EXPLAIN (VERBOSE) SELECT id FROM s.t",
    ] {
        let mut seen = Vec::new();
        for others in [false, true] {
            let w = world(&format!("s4049t-schema-{others}"));
            seed(&w, false, false);
            if others {
                for tenant in ["bob", "carol"] {
                    let mut b = operator(tenant);
                    auto(&w, tenant, &mut b, "CREATE SCHEMA s");
                    auto(
                        &w,
                        tenant,
                        &mut b,
                        "CREATE TABLE s.t (id BIGINT PRIMARY KEY)",
                    );
                }
            }
            let mut s = operator("alice");
            for at in [ParseAt::BeforeDdl, ParseAt::AfterDdl] {
                let (mut t, p) = open(&w, &mut s, true, at, sql);
                let st = stages(&w, "alice", &mut s, &mut t, &p, &[]);
                let _ = run(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
                seen.push(format!("{at:?} {st:?}"));
            }
        }
        assert_eq!(seen[0], seen[2], "{sql}");
        assert_eq!(seen[1], seen[3], "{sql}");
        assert!(seen[1].contains("3F000"), "{sql}: {}", seen[1]);
        assert!(leaks(&seen.join(" ")).is_empty(), "{sql}");
    }
}

/// alice の Tx の中の ANALYZE の書き込み・足した列は、別セッションの alice・bob・carol から見えない。COMMIT の後に alice にだけ
/// 見え、bob・carol の行・件数は確定値のまま。
#[test]
fn uncommitted_writes_are_invisible_to_other_sessions_and_tenants() {
    let w = world("s4049t-vis");
    seed(&w, false, true);
    let before = [
        other_tenant_reads(&w, "bob"),
        other_tenant_reads(&w, "carol"),
    ];
    let mut s = operator("alice");
    let mut t = begin_with_ddl(&w, &mut s, true);
    let sql = "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) UPDATE t SET extra = u.body FROM u WHERE t.id = u.id RETURNING t.id";
    let p = parse(&w, &s, &t, sql);
    let st = stages(&w, "alice", &mut s, &mut t, &p, &[]);
    assert!(st.execute.ends_with("[InTransaction]"), "{st:?}");
    let in_tx = shown(&run(&w.core, "alice", &mut s, &mut t, READ_T));
    assert_eq!(in_tx, "SELECT 3 [1,10,a,ua;2,20,b,del;3,30,c,NULL]");
    // Tx の最中: 別セッションの alice は列 `extra` を見ず（`42703`）、行も元のまま。bob・carol も確定値のまま。
    let mut other = operator("alice");
    let q = "SELECT id, n, body FROM t ORDER BY id";
    let mid = shown(&w.core.execute_sql_in_session(&ctx("alice"), &mut other, q));
    assert_eq!(mid, "SELECT 3 [1,10,a;2,20,b;3,30,c]");
    let mid_extra = shown(
        &w.core
            .execute_sql_in_session(&ctx("alice"), &mut other, READ_T),
    );
    assert!(mid_extra.starts_with("42703"), "{mid_extra}");
    assert_eq!(
        [
            other_tenant_reads(&w, "bob"),
            other_tenant_reads(&w, "carol")
        ],
        before
    );
    ok(&w.core, "alice", &mut s, &mut t, "COMMIT");
    let after = shown(
        &w.core
            .execute_sql_in_session(&ctx("alice"), &mut other, READ_T),
    );
    assert_eq!(after, in_tx);
    assert!(leaks(&after).is_empty(), "{after}");
    // COMMIT の後も bob・carol の行・件数は確定値のまま（`extra` 列は公開表の定義として共有されるが値は持たない）。
    for (tenant, b) in [("bob", &before[0]), ("carol", &before[1])] {
        let now = other_tenant_reads(&w, tenant);
        assert_eq!(now[0], b[0], "{tenant}: t rows");
        assert_eq!(now[1], b[1], "{tenant}: u rows");
        assert_eq!(now[2], b[2], "{tenant}: count");
        // 他テナントの `extra` は NULL のまま（alice の UPDATE が値を書き込まない）。
        let mut bs = operator(tenant);
        let nn = shown(&w.core.execute_sql_in_session(
            &ctx(tenant),
            &mut bs,
            "SELECT count(*) FROM t WHERE extra IS NOT NULL",
        ));
        assert_eq!(nn, "SELECT 1 [0]", "{tenant}: extra must stay NULL");
        assert!(leaks(&shown(&w.core.execute_sql_in_session(
            &ctx("alice"),
            &mut other,
            READ_U
        )))
        .is_empty());
    }
}
