//! write txn に積んだポリシー定義の巻き戻し・未コミットの不可視・世代キャッシュ・テナント越境の単体テスト（SQL-80・RLS-13・Issue #3751）。
//!
//! 土台（ゲートの内側の実行入口とオラクル）は `policy_write_txn_tests`。

use super::policy_write_txn_tests::{
    alice, auto, bypass, ctx_for, exec_ok, fixture, norm, operator, tx_ok, READS,
};
use crate::kernel::CpuScalarProvider;
use crate::storage::Storage;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

use super::EngineCore;

const SCAN: &str = "SELECT id, lang FROM docs";
const B: &str = "ALTER POLICY pa ON docs USING (lang = 'ja')";
const C: &str = "ALTER POLICY pa ON docs USING (lang = 'fr')";

/// autocommit で `ddl` を確定した別 DB の `SCAN`（オラクル）。
fn committed(ddl: &[&str]) -> String {
    let (core, _g) = fixture(true);
    let mut a = alice();
    for d in ddl {
        exec_ok(&core, &mut a, d);
    }
    auto(&core, &mut operator(), SCAN)
}

/// 巻き戻し 5 通り。戻した直後の Tx 内の読みと、その後の確定済みの読みが、期待の定義の結果になる。
#[test]
fn rewind_variants_restore_or_restack_definitions() {
    let a_only = committed(&[]);
    let b_only = committed(&[B]);
    let c_only = committed(&[C]);
    assert_ne!(a_only, b_only);
    assert_ne!(b_only, c_only);

    // (Tx 内の文, 最後の読みの期待, Tx 終了後の確定済みの読みの期待)
    let cases: [(&str, &[&str], &str, &str); 5] = [
        ("commit", &["BEGIN", B, "COMMIT"], &b_only, &b_only),
        ("rollback", &["BEGIN", B, "ROLLBACK"], &a_only, &a_only),
        (
            "rollback_to_before_ddl",
            &["BEGIN", "SAVEPOINT sp", B, "ROLLBACK TO sp", "ROLLBACK"],
            &a_only,
            &a_only,
        ),
        (
            "rollback_to_after_ddl",
            &[
                "BEGIN",
                B,
                "SAVEPOINT sp",
                "DROP POLICY pa ON docs",
                "ROLLBACK TO sp",
                "ROLLBACK",
            ],
            &b_only,
            &a_only,
        ),
        (
            "restack",
            &["BEGIN", "SAVEPOINT sp", B, "ROLLBACK TO sp", C, "ROLLBACK"],
            &c_only,
            &a_only,
        ),
    ];
    for (name, script, _in_tx, after) in cases {
        let (core, _g) = fixture(true);
        let mut a = alice();
        let mut txn = core.new_session_transaction();
        for sql in script {
            tx_ok(&core, &mut a, &mut txn, sql);
        }
        let got = auto(&core, &mut operator(), SCAN);
        let want = if name == "commit" { &b_only } else { after };
        assert_eq!(&got, want, "{name}: committed read");
    }

    // Tx 内（巻き戻した直後。終了前）の読み。
    let in_tx: [(&str, &[&str], &str); 3] = [
        (
            "rollback_to_before_ddl",
            &["SAVEPOINT sp", B, "ROLLBACK TO sp"],
            &a_only,
        ),
        (
            "rollback_to_after_ddl",
            &[
                B,
                "SAVEPOINT sp",
                "DROP POLICY pa ON docs",
                "ROLLBACK TO sp",
            ],
            &b_only,
        ),
        (
            "restack",
            &["SAVEPOINT sp", B, "ROLLBACK TO sp", C],
            &c_only,
        ),
    ];
    for (name, script, want) in in_tx {
        let (core, _g) = fixture(true);
        let mut a = alice();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut a, &mut txn, "BEGIN");
        for sql in script {
            tx_ok(&core, &mut a, &mut txn, sql);
        }
        let got = bypass(&core, &mut operator(), &mut txn, SCAN);
        assert_eq!(&got, want, "{name}: in-txn read");
        tx_ok(&core, &mut a, &mut txn, "ROLLBACK");
    }
}

/// 失敗した文の後は `ROLLBACK` で部分適用が残らない。
#[test]
fn failed_statement_leaves_no_partial_definition() {
    let a_only = committed(&[]);
    for bad in [
        "CREATE POLICY px ON nosuch FOR ALL USING (lang = 'en')",
        "CREATE POLICY pa ON docs FOR ALL USING (lang = 'ja')",
    ] {
        let (core, _g) = fixture(true);
        let mut a = alice();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut a, &mut txn, "BEGIN");
        tx_ok(&core, &mut a, &mut txn, B);
        assert!(core
            .execute_sql_in_txn(&super::policy_write_txn_tests::ctx(), &mut a, &mut txn, bad)
            .is_err());
        tx_ok(&core, &mut a, &mut txn, "ROLLBACK");
        assert_eq!(auto(&core, &mut operator(), SCAN), a_only, "{bad}");
    }
}

/// 未コミットの定義は他セッションから見えず、COMMIT の後にだけ見える。
#[test]
fn uncommitted_definitions_are_invisible_until_commit() {
    let a_only = committed(&[]);
    let b_only = committed(&[B]);
    let (core, _g) = fixture(true);
    let mut a = alice();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut a, &mut txn, "BEGIN");
    tx_ok(&core, &mut a, &mut txn, B);
    assert_eq!(auto(&core, &mut operator(), SCAN), a_only);
    let mut other = core.new_session_transaction();
    let mut op = operator();
    tx_ok(&core, &mut op, &mut other, "BEGIN");
    let r = norm(core.execute_sql_in_txn(
        &super::policy_write_txn_tests::ctx(),
        &mut op,
        &mut other,
        SCAN,
    ));
    assert_eq!(r, a_only);
    tx_ok(&core, &mut op, &mut other, "ROLLBACK");
    tx_ok(&core, &mut a, &mut txn, "COMMIT");
    assert_eq!(auto(&core, &mut operator(), SCAN), b_only);
}

/// ROLLBACK の後に別セッションが世代を進めても、積んだ定義の結果が世代キーのキャッシュ経由で漏れない。
#[test]
fn rolled_back_definition_never_reaches_generation_caches() {
    let (core, _g) = fixture(true);
    let mut op = operator();
    // 確定済みの経路でキャッシュを温める。
    for (_, q) in READS {
        let _ = auto(&core, &mut op, q);
    }
    let mut a = alice();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut a, &mut txn, "BEGIN");
    tx_ok(&core, &mut a, &mut txn, B);
    for (_, q) in READS {
        let _ = bypass(&core, &mut operator(), &mut txn, q);
    }
    tx_ok(&core, &mut a, &mut txn, "ROLLBACK");
    // ROLLBACK 直後（世代が進む前）の同一世代キャッシュにも、積んだ定義が混ざらない。
    let (oracle_core, _og) = fixture(true);
    for (shape, q) in READS {
        assert_eq!(
            auto(&core, &mut operator(), q),
            auto(&oracle_core, &mut operator(), q),
            "{shape} right after ROLLBACK"
        );
    }
    exec_ok(
        &core,
        &mut a,
        "INSERT INTO docs (id, lang, embedding) VALUES (5, 'en', '[0.8,0.2]')",
    );

    let mut oa = alice();
    exec_ok(
        &oracle_core,
        &mut oa,
        "INSERT INTO docs (id, lang, embedding) VALUES (5, 'en', '[0.8,0.2]')",
    );
    for (shape, q) in READS {
        for _ in 0..2 {
            assert_eq!(
                auto(&core, &mut operator(), q),
                auto(&oracle_core, &mut operator(), q),
                "{shape}"
            );
        }
    }
}

/// 3 テナントの境界。他テナントの行・定義・SCHEMA の有無で、alice の応答が変わらない。
#[test]
fn other_tenants_do_not_influence_or_observe_the_txn() {
    let sqls_ddl = [
        "CREATE POLICY pz ON zz.docs FOR ALL USING (lang = 'en')",
        "ALTER TABLE zz.docs ENABLE ROW LEVEL SECURITY",
        B,
    ];
    let mut worlds: Vec<(Vec<String>, String)> = Vec::new();
    for populated in [false, true] {
        let path = unique_db_path("policy_write_txn_tenants");
        let _g = CleanupGuard(path.clone());
        let core = EngineCore::from_storage(
            Storage::open(&path).expect("open"),
            Box::new(CpuScalarProvider),
        );
        let t1 = ctx_for("t1");
        let mut op = operator();
        core.execute_sql_in_session(&t1, &mut op, "CREATE ROLE alice")
            .expect("role");
        let mut a = alice();
        for sql in [
            "CREATE TABLE docs (id BIGINT PRIMARY KEY, lang TEXT, embedding VECTOR(2) NOT NULL)",
            "INSERT INTO docs (id, lang, embedding) VALUES (1, 'en', '[1,0]'), (3, 'ja', '[0,1]')",
            "CREATE POLICY pa ON docs FOR ALL USING (lang = 'en')",
            "ALTER TABLE docs ENABLE ROW LEVEL SECURITY",
        ] {
            core.execute_sql_in_session(&t1, &mut a, sql)
                .expect("t1 setup");
        }
        let mut t2_before = String::new();
        if populated {
            for t in ["t2", "t3"] {
                let c = ctx_for(t);
                let mut o = operator();
                for sql in [
                    "CREATE SCHEMA zz",
                    "INSERT INTO docs (id, lang, embedding) VALUES (1, 'ja', '[1,0]'), (2, 'ja', '[0,1]'), (9, 'en', '[1,1]')",
                    "CREATE POLICY pa ON docs FOR ALL USING (lang = 'ja')",
                    "ALTER TABLE docs ENABLE ROW LEVEL SECURITY",
                ] {
                    core.execute_sql_in_session(&c, &mut o, sql).expect("tenant setup");
                }
            }
            t2_before = norm(core.execute_sql_in_session(&ctx_for("t2"), &mut operator(), SCAN));
        }
        let mut out = Vec::new();
        // 他テナントの SCHEMA を指す DDL は t1 では失敗する。失敗は文ごとの Tx に分け、後続を 25P02 にしない。
        for d in &sqls_ddl[..2] {
            let mut txn = core.new_session_transaction();
            core.execute_sql_in_txn(&t1, &mut a, &mut txn, "BEGIN")
                .expect("begin");
            out.push(norm(core.execute_sql_in_txn(&t1, &mut a, &mut txn, d)));
            let _ = core.execute_sql_in_txn(&t1, &mut a, &mut txn, "ROLLBACK");
        }
        // 成功する Tx では定義を積んだ後の読みを必ず比べる。
        let mut txn = core.new_session_transaction();
        core.execute_sql_in_txn(&t1, &mut a, &mut txn, "BEGIN")
            .expect("begin");
        out.push(norm(core.execute_sql_in_txn(&t1, &mut a, &mut txn, B)));
        assert_eq!(
            txn.status(),
            crate::sql::transaction::TransactionStatus::InTransaction,
            "B must succeed in t1"
        );
        out.push(bypass(&core, &mut operator(), &mut txn, SCAN));
        let _ = core.execute_sql_in_txn(&t1, &mut a, &mut txn, "ROLLBACK");
        for d in sqls_ddl {
            out.push(norm(core.execute_sql_in_session(&t1, &mut a, d)));
        }
        if populated {
            let t2_after = norm(core.execute_sql_in_session(&ctx_for("t2"), &mut operator(), SCAN));
            assert_eq!(t2_before, t2_after, "t2 view must not change");
            assert!(!t2_after.contains("en"), "t2 keeps its own policy");
        }
        worlds.push((out, String::new()));
    }
    assert_eq!(
        worlds[0].0, worlds[1].0,
        "t1 responses must not depend on other tenants"
    );
}
