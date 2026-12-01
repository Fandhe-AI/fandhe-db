//! DDL を積んだ Tx の `SELECT ... USING PLAN` のテナント越境（alice・bob・carol の 3 テナント。SQL-80 のポインタ、
//! Issue #3743。設計記録: `docs/design/explicit-transaction.md` の「#3743 の実装記録」）。
//!
//! 固定するのは受入基準の (a)(b)(c)。(a) alice の文が bob・carol の行（同じキー）を読み書きしない。
//! (b) 他テナントの SCHEMA のオブジェクトを指す文の SQLSTATE・文言が、誰も持たない世界と一致する。
//! (c) bob・carol の行・定義の有無で alice の応答（件数・行・文言）と LLM へ渡るプロンプト（辞書の語彙）が変わらない。
//! あわせて、未コミットの変更が別セッション・別テナントから見えず、COMMIT の後にだけ見えることを固定する。

use crate::sql3743_common::*;

fn ins(path: &str, body: &str, op: &str) -> String {
    format!("INSERT INTO files (path, body) VALUES ('{path}', '{body}') USING OPERATION_ID '{op}'")
}

/// 世界を組む。`others` が真なら bob・carol が同じキー（`a.md`）の行と、同名の SCHEMA（`s`）・表（`s.files`）を持つ。
fn tenants_world(label: &str, others: bool) -> World {
    let w = world(label);
    let mut a = operator("alice");
    auto(&w, "alice", &mut a, CREATE);
    auto(&w, "alice", &mut a, &ins("a.md", "alpha alicebody", "a1"));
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
}

const Q_BODY: &str = "SELECT path, body FROM files USING PLAN('find alpha') LIMIT 10";
const Q_SCHEMA: &str = "SELECT path FROM s.files USING PLAN('find alpha') LIMIT 10";
const Q_EXPLAIN: &str = "EXPLAIN SELECT path FROM s.files USING PLAN('find alpha') LIMIT 10";

/// alice の DDL 済みの Tx の観測: 結果・SQLSTATE・文言、LLM へ渡ったプロンプト。
fn alice_view(w: &World, entry: Entry, sql: &str) -> (String, Vec<String>) {
    let from = w.prompt_count();
    let mut s = operator("alice");
    let dml = vec![ins("z.md", "alpha zbody", "z1")];
    let out = observe_one(w, "alice", entry, &mut s, &[ADD_COL], &dml, sql);
    (out, w.prompts_since(from))
}

/// (a)(c): bob・carol の行（同じキー）が有る世界と無い世界で、alice の観測（行・件数・Tx の状態）とプロンプトが完全に一致し、
/// プロンプトに他テナントの語彙が入らない。絶対値: alice の行は `a.md`（自分の本文）と未コミットの `z.md` だけ。
#[test]
fn other_tenants_rows_never_change_alices_answer_or_planner_input() {
    let with = tenants_world("sql3743t-with", true);
    let without = tenants_world("sql3743t-without", false);
    for entry in [Entry::Simple, Entry::Ext, Entry::Implicit] {
        let (a, pa) = alice_view(&with, entry, Q_BODY);
        let (b, pb) = alice_view(&without, entry, Q_BODY);
        assert_eq!(a, b, "{entry:?}");
        assert_eq!(pa, pb, "{entry:?}: planner input");
        assert_eq!(
            a, "SELECT 2 [a.md,alpha alicebody;z.md,alpha zbody] [InTransaction]",
            "{entry:?}"
        );
        assert!(!pa.is_empty(), "{entry:?}: the planner is consulted");
        for p in &pa {
            for foreign in ["bobsecret", "carolsecret"] {
                assert!(!p.contains(foreign), "{entry:?}: {foreign}");
            }
        }
    }
}

/// (b)(c): 他テナントだけが持つ SCHEMA の表を指す文（`USING PLAN` 本体・`EXPLAIN`）は、誰も持たない世界と SQLSTATE・
/// 文言・Tx の状態まで一致する（存在を漏らさない）。
#[test]
fn naming_another_tenants_schema_object_is_indistinguishable_from_nobody_having_it() {
    let with = tenants_world("sql3743t-s-with", true);
    let without = tenants_world("sql3743t-s-without", false);
    for entry in [Entry::Simple, Entry::Ext, Entry::Implicit] {
        for sql in [Q_SCHEMA, Q_EXPLAIN] {
            let (a, pa) = alice_view(&with, entry, sql);
            let (b, pb) = alice_view(&without, entry, sql);
            assert_eq!(a, b, "{entry:?} {sql}");
            assert_eq!(pa, pb, "{entry:?} {sql}");
            let status = match entry {
                Entry::Simple => "Failed",
                Entry::Ext => "InTransaction",
                Entry::Implicit => "Idle",
            };
            assert_eq!(
                a,
                format!("3F000: schema does not exist: s [{status}]"),
                "{entry:?} {sql}"
            );
        }
    }
}

/// (a) 書き込み側: alice が DDL を積んだ Tx で同じキー（`a.md`）へ書いて COMMIT しても、bob・carol の行・検索結果は変わらず、
/// alice の行も bob・carol へ見えない。COMMIT の前は他セッション・他テナントとも alice の未コミットの行を見ない。
#[test]
fn alices_ddl_tx_writes_stay_invisible_until_commit_and_never_touch_other_tenants() {
    let w = tenants_world("sql3743t-w", true);
    let before = |t: &str| {
        shown(&w.core.execute_sql_in_session(
            &ctx(t),
            &mut engine::sql::mode::SessionState::default(),
            Q_BODY,
        ))
    };
    let (bob0, carol0) = (before("bob"), before("carol"));
    assert_eq!(bob0, "SELECT 1 [a.md,alpha bobsecret]");
    assert_eq!(carol0, "SELECT 1 [a.md,alpha carolsecret]");

    let mut s = operator("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut s, &mut t, ADD_COL);
    ok(
        &w.core,
        "alice",
        &mut s,
        &mut t,
        &ins("a2.md", "alpha alicenew", "a2"),
    );
    // Tx の最中: 自分は見え、別セッション（同じテナント）・別テナントは見ない。
    assert_eq!(
        shown(&run(&w.core, "alice", &mut s, &mut t, Q_BODY)),
        "SELECT 2 [a.md,alpha alicebody;a2.md,alpha alicenew]"
    );
    assert_eq!(
        shown(&w.core.execute_sql_in_session(
            &ctx("alice"),
            &mut engine::sql::mode::SessionState::default(),
            Q_BODY
        )),
        "SELECT 1 [a.md,alpha alicebody]"
    );
    assert_eq!(before("bob"), bob0);
    assert_eq!(before("carol"), carol0);
    ok(&w.core, "alice", &mut s, &mut t, "COMMIT");
    // COMMIT の後にだけ、alice の別セッションから見える。bob・carol は自分の行のまま。
    assert_eq!(
        shown(&w.core.execute_sql_in_session(
            &ctx("alice"),
            &mut engine::sql::mode::SessionState::default(),
            Q_BODY
        )),
        "SELECT 2 [a.md,alpha alicebody;a2.md,alpha alicenew]"
    );
    assert_eq!(before("bob"), bob0);
    assert_eq!(before("carol"), carol0);
}

/// (c) 計画の表示: `EXPLAIN ... USING PLAN` の出力（検索語・モード・エンジン・計画の各行）は、bob・carol の行・定義の有無で変わらず、
/// 他テナントの語彙・件数を含まない。DDL を積んだ alice の Tx で、基準（誰も持たない世界）と全行一致する。
#[test]
fn explain_display_is_independent_of_other_tenants_rows() {
    let with = tenants_world("sql3743t-e-with", true);
    let without = tenants_world("sql3743t-e-without", false);
    let q = "EXPLAIN SELECT path FROM files USING PLAN('find alpha') LIMIT 10";
    let want = "EXPLAIN [search_terms[0]: alpha;path_hint: (none);kind_hint: (none);mode: recall;mode_source: default;engine: (custom_provider);ann_plan: unknown_custom_provider;scalar_plan: plain_scan] [InTransaction]";
    for entry in [Entry::Simple, Entry::Ext, Entry::Implicit] {
        let (a, pa) = alice_view(&with, entry, q);
        let (b, pb) = alice_view(&without, entry, q);
        assert_eq!(a, b, "{entry:?}");
        assert_eq!(a, want, "{entry:?}");
        assert_eq!(pa, pb, "{entry:?}: planner input");
        for foreign in ["bobsecret", "carolsecret"] {
            assert!(!a.contains(foreign), "{entry:?}");
            assert!(pa.iter().all(|p| !p.contains(foreign)), "{entry:?}");
        }
    }
}
