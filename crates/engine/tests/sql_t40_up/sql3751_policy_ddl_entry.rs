//! ポリシー・行セキュリティの DDL を積んだ Tx の後続文が、適用点の棚卸し後も受理されないことの結合テスト
//! （Issue #3751。SQL-80・RLS-13 のポインタ。設計記録: `docs/design/explicit-transaction.md`「#3751 の実装記録」）。
//!
//! 適用点が write txn を読むことは `core/policy_write_txn_tests.rs` が固定する。ここは入口の受理を広げていないことだけを確かめる。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::sql::transaction::TransactionStatus;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const FIXED: &str = "this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet";

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn operator() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn alice() -> SessionState {
    let mut s = operator();
    s.bind_role_ids(1, 1);
    s
}

fn bob() -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(2, 2);
    s
}

/// `enabled` は確定済みの ENABLE の有無（同じ状態への ENABLE・DISABLE は何も変えず印を立てない）。
fn fixture(enabled: bool) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql3751_policy_ddl_entry");
    let guard = CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    );
    let mut op = operator();
    for sql in ["CREATE ROLE alice", "CREATE ROLE bob"] {
        core.execute_sql_in_session(&ctx(), &mut op, sql)
            .expect("create role");
    }
    let mut a = alice();
    let mut setup = vec![
        "CREATE TABLE docs (id BIGINT PRIMARY KEY, lang TEXT, embedding VECTOR(2) NOT NULL)",
        "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON docs TO bob",
        "INSERT INTO docs (id, lang, embedding) VALUES (1, 'en', '[1,0]'), (2, 'ja', '[0,1]')",
        "CREATE POLICY pa ON docs FOR ALL USING (lang = 'en')",
    ];
    if enabled {
        setup.push("ALTER TABLE docs ENABLE ROW LEVEL SECURITY");
    }
    for sql in setup {
        if let Err(e) = core.execute_sql_in_session(&ctx(), &mut a, sql) {
            panic!("{sql}: {} {e}", e.wire_code());
        }
    }
    (core, guard)
}

/// (DDL, 確定済みが ENABLE 済みか)
const DDLS: [(&str, bool); 6] = [
    ("CREATE POLICY pb ON docs FOR ALL USING (lang = 'ja')", true),
    ("ALTER POLICY pa ON docs USING (lang = 'ja')", true),
    ("DROP POLICY pa ON docs", true),
    ("ALTER TABLE docs ENABLE ROW LEVEL SECURITY", false),
    ("ALTER TABLE docs DISABLE ROW LEVEL SECURITY", true),
    ("ALTER TABLE docs FORCE ROW LEVEL SECURITY", true),
];

const FOLLOWERS: [&str; 13] = [
    "SELECT id, lang FROM docs",
    "SELECT count(*) FROM docs",
    "SELECT lang, count(*) FROM docs GROUP BY lang",
    "SELECT id, row_number() OVER (ORDER BY id) FROM docs",
    "SELECT a.id FROM docs a JOIN docs b ON a.lang = b.lang",
    "SELECT id FROM docs UNION ALL SELECT id FROM docs",
    "SELECT id FROM docs ORDER BY embedding <=> '[1,0]' LIMIT 5",
    "INSERT INTO docs (id, lang, embedding) VALUES (9, 'en', '[1,1]')",
    "UPDATE docs SET lang = 'en' WHERE id > 0",
    "DELETE FROM docs WHERE id > 0",
    "TRUNCATE docs",
    "EXPLAIN SELECT id FROM docs",
    "EXPLAIN SELECT id FROM docs ORDER BY embedding <=> '[1,0]' LIMIT 5",
];

/// 6 種の DDL のどれを積んでも、どの主体の後続文も固定文言の `0A000` になり、`ROLLBACK` の後は定義が元のまま。
// tracked: #3713
#[test]
fn followers_stay_rejected_after_every_policy_ddl_for_every_subject() {
    for (ddl, enabled) in DDLS {
        let (core, _g) = fixture(enabled);
        let mut want_op = operator();
        let confirmed = format!(
            "{:?}",
            core.execute_sql_in_session(&ctx(), &mut want_op, "SELECT id, lang FROM docs")
                .expect("confirmed read")
        );
        for subject in [operator, alice, bob] {
            for follower in FOLLOWERS {
                let mut a = alice();
                let mut txn = core.new_session_transaction();
                core.execute_sql_in_txn(&ctx(), &mut a, &mut txn, "BEGIN")
                    .expect("begin");
                core.execute_sql_in_txn(&ctx(), &mut a, &mut txn, ddl)
                    .unwrap_or_else(|e| panic!("{ddl}: {e}"));
                let mut s = subject();
                let e = core
                    .execute_sql_in_txn(&ctx(), &mut s, &mut txn, follower)
                    .expect_err(&format!("{ddl}: {follower} must be rejected"));
                assert_eq!(e.wire_code(), "0A000", "{ddl}: {follower}");
                let msg = e.to_string();
                assert!(msg.contains(FIXED), "{ddl}: {follower}: {msg}");
                assert!(!msg.contains("docs"), "{ddl}: {follower}: {msg}");
                assert_eq!(txn.status(), TransactionStatus::Failed);
                core.execute_sql_in_txn(&ctx(), &mut a, &mut txn, "ROLLBACK")
                    .expect("rollback");
            }
        }
        let mut op = operator();
        let after = format!(
            "{:?}",
            core.execute_sql_in_session(&ctx(), &mut op, "SELECT id, lang FROM docs")
                .expect("read after rollback")
        );
        assert_eq!(after, confirmed, "{ddl}");
    }
}

/// ポリシー DDL を積んでいない Tx は従来どおり受理され、autocommit と同じ結果になる。
#[test]
fn txn_without_policy_ddl_reads_like_autocommit() {
    let (core, _g) = fixture(true);
    for follower in FOLLOWERS.iter().take(7) {
        let mut op = operator();
        let want = core.execute_sql_in_session(&ctx(), &mut op, follower);
        let mut s = operator();
        let mut txn = core.new_session_transaction();
        core.execute_sql_in_txn(&ctx(), &mut s, &mut txn, "BEGIN")
            .expect("begin");
        let got = core.execute_sql_in_txn(&ctx(), &mut s, &mut txn, follower);
        assert_eq!(format!("{got:?}"), format!("{want:?}"), "{follower}");
        core.execute_sql_in_txn(&ctx(), &mut s, &mut txn, "ROLLBACK")
            .expect("rollback");
    }
}
