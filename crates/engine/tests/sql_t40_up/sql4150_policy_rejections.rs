//! `Policy` だけを積んだ Tx で残る拒否と、他テナントに依らない応答の結合テスト（Issue #4150。SQL-80・RLS-13 のポインタ。
//! 設計記録: `docs/design/explicit-transaction.md`「#4150 の実装記録」）。
//! 受理の範囲は許可リストで絞る。確定済みのカタログや独自の read txn を読む形は、固定文言の `0A000` のまま。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};

use crate::sql3737_txn_update_delete_triggers::ddl_session_for;
use crate::sql3746_common::{ctx, ext_execute, ext_parse, new_core};
use crate::sql4150_policy_followers::{alice, world};

const FIXED: &str = "this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet";
const POLICY: &str = "ALTER POLICY pa ON docs USING (lang = 'ja')";

fn begin<'a>(core: &'a EngineCore, s: &mut SessionState, ddls: &[&str]) -> SessionTransaction<'a> {
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("t1"), s, &mut txn, "BEGIN")
        .expect("begin");
    for d in ddls {
        core.execute_sql_in_txn(&ctx("t1"), s, &mut txn, d)
            .unwrap_or_else(|e| panic!("{d}: {e}"));
    }
    txn
}

/// 許可リストの外の形は、固定文言の `0A000`（名前を含まない）で Tx が `Failed` になる。
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#4155 の整理記録」
#[test]
fn forms_outside_the_allowlist_stay_rejected() {
    let forms = [
        "CREATE TABLE ctas AS SELECT id FROM docs",
        "UPDATE docs SET lang = 'en' FROM sink WHERE docs.id = sink.id",
        "DELETE FROM docs USING sink WHERE docs.id = sink.id",
        "MERGE INTO docs USING sink ON docs.id = sink.id WHEN MATCHED THEN DELETE",
        "WITH d AS (DELETE FROM docs RETURNING id) SELECT id FROM d",
        "DECLARE c CURSOR FOR SELECT id FROM docs",
        "EXPLAIN UPDATE docs SET lang = 'en' FROM sink WHERE docs.id = sink.id",
    ];
    let (core, _g) = world("sql4150_rej", true);
    for form in forms {
        let mut s = alice();
        let mut txn = begin(&core, &mut s, &[POLICY]);
        let e = core
            .execute_sql_in_txn(&ctx("t1"), &mut s, &mut txn, form)
            .expect_err(form);
        assert_eq!(e.wire_code(), "0A000", "{form}");
        let msg = e.to_string();
        assert!(msg.contains(FIXED), "{form}: {msg}");
        assert!(
            !msg.contains("docs") && !msg.contains("sink"),
            "{form}: {msg}"
        );
        assert_eq!(txn.status(), TransactionStatus::Failed, "{form}");
    }
}

/// `Policy` と未結線の印（ロール）が混ざった Tx は、従来どおり固定文言の `0A000`。
// intentional: docs/design/explicit-transaction.md
#[test]
fn mixture_with_an_unwired_kind_stays_rejected() {
    let (core, _g) = world("sql4150_mix", true);
    for q in ["SELECT id FROM docs", "COPY docs TO STDOUT"] {
        let mut s = alice();
        let mut txn = begin(&core, &mut s, &[POLICY, "CREATE ROLE dave"]);
        let e = if q.starts_with("COPY") {
            core.begin_copy_in_txn(&ctx("t1"), &s, &mut txn, q)
                .map(|_| ())
                .expect_err(q)
        } else {
            core.execute_sql_in_txn(&ctx("t1"), &mut s, &mut txn, q)
                .map(|_| ())
                .expect_err(q)
        };
        assert_eq!(e.wire_code(), "0A000", "{q}");
        assert!(e.to_string().contains(FIXED), "{q}: {e}");
    }
}

/// `Policy` と空の `CREATE SCHEMA` が混ざった Tx は、SELECT と同じく COPY も SCHEMA の文言の `0A000` で閉じる。
// intentional: docs/design/explicit-transaction.md
#[test]
fn mixture_with_an_empty_schema_rejects_copy_like_select() {
    let (core, _g) = world("sql4150_mix_schema", true);
    for q in ["SELECT id FROM docs", "COPY docs TO STDOUT"] {
        let mut s = alice();
        let mut txn = begin(&core, &mut s, &[POLICY, "CREATE SCHEMA sx"]);
        let e = if q.starts_with("COPY") {
            core.begin_copy_in_txn(&ctx("t1"), &s, &mut txn, q)
                .map(|_| ())
                .expect_err(q)
        } else {
            core.execute_sql_in_txn(&ctx("t1"), &mut s, &mut txn, q)
                .map(|_| ())
                .expect_err(q)
        };
        assert_eq!(e.wire_code(), "0A000", "{q}");
    }
}

/// `TO` に名前付きロールを書いた DDL は、autocommit と同じ拒否（後続文には届かない）。
#[test]
fn named_role_target_is_rejected_like_autocommit() {
    let (core, _g) = world("sql4150_to", true);
    let ddl = "CREATE POLICY pr ON docs FOR ALL TO bob USING (true)";
    let mut a = alice();
    let want = core
        .execute_sql_in_session(&ctx("t1"), &mut a, ddl)
        .expect_err("autocommit");
    let mut s = alice();
    let mut txn = begin(&core, &mut s, &[]);
    let got = core
        .execute_sql_in_txn(&ctx("t1"), &mut s, &mut txn, ddl)
        .expect_err("txn");
    assert_eq!(got.wire_code(), want.wire_code());
    assert_eq!(got.to_string(), want.to_string());
}

/// ポリシー DDL の前に Parse した文は、DDL の後の Execute で再照合・再 Bind され、新しいポリシーに従う
/// （確定済みの古いポリシーの結果では通らない）。
#[test]
fn statement_parsed_before_the_policy_ddl_follows_the_new_policy() {
    let (core, _g) = world("sql4150_prebind", true);
    let mut s = alice();
    let mut txn = begin(&core, &mut s, &[]);
    let prepared = ext_parse(&core, &mut s, &mut txn, "SELECT id FROM docs").expect("parse");
    core.execute_sql_in_txn(&ctx("t1"), &mut s, &mut txn, POLICY)
        .expect("ddl");
    let got = format!(
        "{:?}",
        ext_execute(&core, "t1", &mut s, &mut txn, &prepared)
    );
    core.execute_sql_in_txn(&ctx("t1"), &mut s, &mut txn, "ROLLBACK")
        .expect("rollback");
    let mut s2 = alice();
    let mut txn2 = begin(&core, &mut s2, &[POLICY]);
    let want = format!(
        "{:?}",
        core.execute_sql_in_txn(&ctx("t1"), &mut s2, &mut txn2, "SELECT id FROM docs")
    );
    assert_eq!(got, want);
    assert!(
        got.contains("SignedInteger(2)") && !got.contains("SignedInteger(1)"),
        "{got}"
    );
}

/// 3 テナントが同名の SCHEMA・表・ポリシーを持つとき、alice の Tx の DDL と後続文は他テナントの有無に影響されず、
/// 他テナントの断面は DDL の前後・COMMIT・ROLLBACK で変わらない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn tenants_stay_isolated() {
    let (core, _g) = new_core("sql4150_tenants");
    let (solo, _gs) = new_core("sql4150_tenants_solo");
    let setup = |core: &EngineCore, t: &str, base: i64| {
        let mut o = ddl_session_for(t);
        for q in [
            "CREATE SCHEMA s".to_string(),
            "CREATE TABLE s.docs (id BIGINT PRIMARY KEY, lang TEXT)".to_string(),
            format!(
                "INSERT INTO s.docs (id, lang) VALUES ({base}, 'en'), ({}, 'ja')",
                base + 1
            ),
            "CREATE POLICY pa ON s.docs FOR ALL USING (lang = 'en')".to_string(),
            "ALTER TABLE s.docs ENABLE ROW LEVEL SECURITY".to_string(),
        ] {
            core.execute_sql_in_session(&ctx(t), &mut o, &q)
                .unwrap_or_else(|e| panic!("{t}: {q}: {e}"));
        }
    };
    setup(&core, "alice", 10);
    setup(&core, "bob", 20);
    setup(&core, "carol", 30);
    setup(&solo, "alice", 10);
    let read = |core: &EngineCore, t: &str| {
        let mut s = ddl_session_for(t);
        format!(
            "{:?}",
            core.execute_sql_in_session(&ctx(t), &mut s, "SELECT id, lang FROM s.docs ORDER BY id")
        )
    };
    let bob_before = read(&core, "bob");
    let carol_before = read(&core, "carol");
    for end in ["ROLLBACK", "COMMIT"] {
        let mut insides = Vec::new();
        for c in [&core, &solo] {
            let mut s = ddl_session_for("alice");
            let mut txn = c.new_session_transaction();
            for q in [
                "BEGIN",
                "ALTER POLICY pa ON s.docs USING (lang = 'ja')",
                "DROP POLICY pa ON s.docs",
                "CREATE POLICY pc ON s.docs FOR ALL USING (lang = 'ja')",
            ] {
                c.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, q)
                    .unwrap_or_else(|e| panic!("{q}: {e}"));
            }
            let mut r = ddl_session_for("alice");
            let inside = format!(
                "{:?}",
                c.execute_sql_in_txn(
                    &ctx("alice"),
                    &mut r,
                    &mut txn,
                    "SELECT id, lang FROM s.docs ORDER BY id"
                )
            );
            assert!(!inside.contains("not supported"), "{inside}");
            insides.push(inside);
            c.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, end)
                .unwrap();
        }
        assert_eq!(insides[0], insides[1], "{end}");
        assert_eq!(read(&core, "alice"), read(&solo, "alice"), "{end}");
        assert_eq!(read(&core, "bob"), bob_before, "{end}");
        assert_eq!(read(&core, "carol"), carol_before, "{end}");
    }
}
