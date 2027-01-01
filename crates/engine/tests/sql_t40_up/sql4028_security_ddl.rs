//! 表の DDL を積んだ Tx での、SCHEMA 配下の関係を対象にするトリガ・権限・ポリシーの DDL（Issue #4028。SQL-80・
//! SQL-40 のポインタ。設計記録: `docs/design/explicit-transaction.md` の「#4028 の実装記録」）。
//!
//! 基準（オラクル）は「同じ表の DDL を autocommit で先に確定させた世界の Tx」。各ケースは COMMIT 後に、`public.t` と
//! `s.t` の両方の権限・ポリシー・トリガの有無を同じ順で観測し、Tx の世界とオラクルが完全一致することを確かめる。

use std::sync::Arc;

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};

use crate::sql3746_common::{
    ctx, ext, ext_parse, new_core, shown, tx_as, tx_code, tx_ok, CREATE_ST,
};
use crate::temp_db::CleanupGuard;

const CREATE_PUBLIC_T: &str = "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT)";

/// 所有者（運用者権限つきの束縛ロール。ID 1）。
fn owner() -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    s.bind_role_ids(1, 1);
    s.allow_ddl();
    s
}

/// ACL の対象 `rb`（ID 2）。
fn subject() -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    s.bind_role_ids(2, 2);
    s
}

fn auto(core: &EngineCore, s: &mut SessionState, sql: &str) -> String {
    shown(&core.execute_sql_in_session(&ctx("alice"), s, sql))
}

/// 確定済みの世界。SCHEMA `s`・`s.t`・トリガ関数・ロールと、`rb` への `s` の USAGE を持つ。
fn world(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    let mut o = owner();
    for q in [
        "CREATE ROLE ra",
        "CREATE ROLE rb",
        "CREATE SCHEMA s",
        CREATE_ST,
        "CREATE TABLE audit (tg TEXT)",
        "CREATE FUNCTION rec() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg) VALUES (TG_NAME); RETURN NEW; END $$",
        "GRANT USAGE ON SCHEMA s TO rb",
    ] {
        // `o` が束縛するロール（ID 1）はここで作るので、`CREATE ROLE` は束縛しないセッションで流す。
        let mut unbound = SessionState::default();
        unbound.allow_ddl();
        let who = if q.starts_with("CREATE ROLE") {
            &mut unbound
        } else {
            &mut o
        };
        assert_eq!(auto(&core, who, q), "ok", "{q}");
    }
    (core, g)
}

/// COMMIT 後の観測。`rb` の読み取りの可否（権限・ポリシーの効き）→ 所有者による DROP の成否（ポリシー・トリガの有無）。
fn observe(core: &EngineCore) -> Vec<String> {
    let mut out = Vec::new();
    let mut rb = subject();
    let mut o = owner();
    for t in ["public.t", "s.t"] {
        out.push(format!(
            "select {t}: {}",
            auto(core, &mut rb, &format!("SELECT id FROM {t}"))
        ));
    }
    for t in ["public.t", "s.t"] {
        out.push(format!(
            "drop policy {t}: {}",
            auto(core, &mut o, &format!("DROP POLICY p ON {t}"))
        ));
        out.push(format!(
            "drop trigger {t}: {}",
            auto(core, &mut o, &format!("DROP TRIGGER g ON {t}"))
        ));
    }
    out
}

const TRG: &str = "CREATE TRIGGER g AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION rec()";
const POL: &str = "CREATE POLICY p ON t FOR SELECT USING (true)";

/// 比べる DDL 列（未修飾名）。
const DDLS: &[&[&str]] = &[
    &["GRANT SELECT ON t TO rb"],
    &["GRANT SELECT ON t TO rb", "REVOKE SELECT ON t FROM rb"],
    &[TRG],
    &[POL],
    &[
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        POL,
        "ALTER TABLE t FORCE ROW LEVEL SECURITY",
    ],
    &[
        TRG,
        "DROP TRIGGER g ON t",
        POL,
        "ALTER POLICY p ON t RENAME TO p2",
        "DROP POLICY p2 ON t",
    ],
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Entry {
    Simple,
    Ext,
}

fn run_in_tx<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    entry: Entry,
    sql: &str,
) -> String {
    let r = match entry {
        Entry::Simple => tx_as(core, "alice", s, t, sql),
        Entry::Ext => ext(core, "alice", s, t, sql),
    };
    shown(&r)
}

/// 同じ DDL 列を、オラクル（public.t を先に確定）と Tx 内（public.t を同じ Tx で作る）で流して比べる。
fn compare(label: &str, path: &str, ddls: &[&str], entry: Entry) {
    let tag = format!("{label}-{path}-{entry:?}").replace([' ', ','], "");
    let (oc, _g1) = world(&format!("sql4028-o-{tag}"));
    let mut o = owner();
    assert_eq!(auto(&oc, &mut o, CREATE_PUBLIC_T), "ok");
    let mut t = oc.new_session_transaction();
    tx_ok(&oc, &mut o, &mut t, "BEGIN");
    tx_ok(&oc, &mut o, &mut t, &format!("SET search_path TO {path}"));
    let want: Vec<String> = ddls
        .iter()
        .map(|q| run_in_tx(&oc, &mut o, &mut t, entry, q))
        .collect();
    let want_status = t.status();
    // 共有 public 表へのトリガは autocommit でも `0A000`。その形は両者の拒否の一致だけを比べる。
    let end = if want_status == TransactionStatus::InTransaction {
        "COMMIT"
    } else {
        "ROLLBACK"
    };
    tx_ok(&oc, &mut o, &mut t, end);
    let want_obs = observe(&oc);

    let (c, _g2) = world(&format!("sql4028-t-{tag}"));
    let mut o = owner();
    let mut t = c.new_session_transaction();
    tx_ok(&c, &mut o, &mut t, "BEGIN");
    tx_ok(&c, &mut o, &mut t, &format!("SET search_path TO {path}"));
    tx_ok(&c, &mut o, &mut t, CREATE_PUBLIC_T);
    let got: Vec<String> = ddls
        .iter()
        .map(|q| run_in_tx(&c, &mut o, &mut t, entry, q))
        .collect();
    assert_eq!(t.status(), want_status, "{tag}: {got:?}");
    tx_ok(&c, &mut o, &mut t, end);
    assert_eq!(got, want, "{tag}");
    if want_status == TransactionStatus::InTransaction {
        assert_eq!(observe(&c), want_obs, "{tag}");
    }
    assert!(
        want_status != TransactionStatus::InTransaction || got.iter().all(|r| r == "ok"),
        "{tag}: expected every DDL to be accepted: {got:?}"
    );
}

/// P0: `search_path = s, public` と `public, s` の両方で、DDL の対象がオラクルと同じ表になる。
#[test]
fn security_ddl_after_table_ddl_matches_the_committed_oracle() {
    for path in ["s, public", "public, s"] {
        for (i, ddls) in DDLS.iter().enumerate() {
            for entry in [Entry::Simple, Entry::Ext] {
                compare(&format!("m{i}"), path, ddls, entry);
            }
        }
    }
}

/// 同じ Tx で足した列を指す `UPDATE OF` が受理され、COMMIT 後に発火する。
#[test]
fn update_of_a_column_added_in_the_same_tx_is_accepted() {
    let (core, _g) = world("sql4028-updof");
    let mut o = owner();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut o, &mut t, "BEGIN");
    tx_ok(
        &core,
        &mut o,
        &mut t,
        "ALTER TABLE s.t ADD COLUMN q INTEGER",
    );
    tx_ok(
        &core,
        &mut o,
        &mut t,
        "CREATE TRIGGER a_of AFTER UPDATE OF q ON s.t FOR EACH ROW EXECUTE FUNCTION rec()",
    );
    assert_eq!(t.status(), TransactionStatus::InTransaction);
    tx_ok(&core, &mut o, &mut t, "COMMIT");
    assert_eq!(
        auto(
            &core,
            &mut o,
            "INSERT INTO s.t (id, q) VALUES (1, 1) USING OPERATION_ID 'u1'"
        ),
        "ok"
    );
    assert_eq!(
        auto(&core, &mut o, "UPDATE s.t SET q = 2 WHERE id = 1"),
        "ok"
    );
    assert_eq!(
        auto(&core, &mut o, "DROP TRIGGER a_of ON s.t"),
        "ok",
        "the trigger must exist after COMMIT"
    );
}

/// 後続の非 DDL 文は従来どおり固定文言の `0A000`。
// tracked: #3533
#[test]
fn later_statements_stay_guarded() {
    let (core, _g) = world("sql4028-guarded");
    let mut o = owner();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut o, &mut t, "BEGIN");
    tx_ok(
        &core,
        &mut o,
        &mut t,
        "CREATE TABLE s.t2 (id BIGINT PRIMARY KEY)",
    );
    tx_ok(&core, &mut o, &mut t, "GRANT SELECT ON s.t TO rb");
    assert_eq!(
        tx_code(&core, &mut o, &mut t, "SELECT id FROM s.t"),
        "0A000"
    );
    assert_eq!(t.status(), TransactionStatus::Failed);
}

/// SAVEPOINT への ROLLBACK と ROLLBACK の後に何も残らない。
#[test]
fn rollback_to_savepoint_and_rollback_leave_nothing() {
    let (core, _g) = world("sql4028-rollback");
    let mut o = owner();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut o, &mut t, "BEGIN");
    tx_ok(&core, &mut o, &mut t, "SAVEPOINT a");
    tx_ok(
        &core,
        &mut o,
        &mut t,
        "CREATE TABLE s.t2 (id BIGINT PRIMARY KEY)",
    );
    tx_ok(&core, &mut o, &mut t, "SAVEPOINT b");
    tx_ok(
        &core,
        &mut o,
        &mut t,
        "CREATE TRIGGER g AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION rec()",
    );
    tx_ok(&core, &mut o, &mut t, "ROLLBACK TO b");
    assert_eq!(
        tx_code(&core, &mut o, &mut t, "DROP TRIGGER g ON s.t"),
        "42704"
    );
    tx_ok(&core, &mut o, &mut t, "ROLLBACK");
    let mut o2 = owner();
    assert!(auto(&core, &mut o2, "DROP TRIGGER g ON s.t").starts_with("42704"));
}

/// 同じ Tx で `USAGE` を取り消した付与者（`GRANT OPTION` つきの束縛ロール）は、古い権限で通らない。
/// 基準は「取り消しを先に確定させた世界」。
#[test]
fn usage_revoked_in_the_same_tx_matches_the_committed_oracle() {
    for target in ["s.t", "t"] {
        let sql = format!("GRANT SELECT ON {target} TO ra");
        let prep = |core: &EngineCore| {
            let mut o = owner();
            assert_eq!(
                auto(core, &mut o, "GRANT SELECT ON s.t TO rb WITH GRANT OPTION"),
                "ok"
            );
        };
        let (oc, _g1) = world(&format!("sql4028-uo-{}", target.len()));
        prep(&oc);
        let mut o = owner();
        assert_eq!(auto(&oc, &mut o, "REVOKE USAGE ON SCHEMA s FROM rb"), "ok");
        let mut rb = subject();
        let mut t = oc.new_session_transaction();
        tx_ok(&oc, &mut rb, &mut t, "BEGIN");
        tx_ok(&oc, &mut rb, &mut t, "SET search_path TO s, public");
        let want = shown(&tx_as(&oc, "alice", &mut rb, &mut t, &sql));

        let (c, _g2) = world(&format!("sql4028-ut-{}", target.len()));
        prep(&c);
        let mut o = owner();
        let mut rb = subject();
        let mut t = c.new_session_transaction();
        tx_ok(&c, &mut o, &mut t, "BEGIN");
        tx_ok(&c, &mut o, &mut t, "SET search_path TO s, public");
        tx_ok(
            &c,
            &mut o,
            &mut t,
            "CREATE TABLE s.t2 (id BIGINT PRIMARY KEY)",
        );
        tx_ok(&c, &mut o, &mut t, "REVOKE USAGE ON SCHEMA s FROM rb");
        let got = shown(&tx_as(&c, "alice", &mut rb, &mut t, &sql));
        assert_eq!(got, want, "{target}");
        assert!(
            got.starts_with("42501") || got.starts_with("3F000") || got.starts_with("42P01"),
            "{target}: {got}"
        );
    }
}

/// DDL より前に Bind した portal は、表の DDL の後に権限系 DDL を実行すると固定文言の `0A000`。
// intentional: docs/design/explicit-transaction.md
// 根拠は同書の「#4028 の実装記録」の D-D。
#[test]
fn portal_bound_before_table_ddl_is_rejected() {
    let (core, _g) = world("sql4028-extbefore");
    let mut o = owner();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut o, &mut t, "BEGIN");
    tx_ok(&core, &mut o, &mut t, "SET search_path TO public, s");
    tx_ok(
        &core,
        &mut o,
        &mut t,
        "CREATE TABLE s.t2 (id BIGINT PRIMARY KEY)",
    );
    let prepared: Arc<_> =
        ext_parse(&core, &mut o, &mut t, "GRANT SELECT ON t TO rb").expect("parse");
    let refreshed = core
        .refresh_prepared_in_txn(&o, &t, &prepared)
        .expect("refresh");
    let parsed = core
        .bind_refreshed_in_txn(&o, &t, &refreshed, &[])
        .expect("bind");
    tx_ok(&core, &mut o, &mut t, CREATE_PUBLIC_T);
    let r = core.execute_prepared_in_txn(&ctx("alice"), &mut o, &mut t, &refreshed, &parsed);
    let e = r.expect_err("must be rejected");
    assert_eq!(e.wire_code(), "0A000");
    assert!(e.to_string().contains("bound before DDL"), "{e}");
    assert_eq!(t.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut o, &mut t, "ROLLBACK");
    let mut rb = subject();
    assert!(auto(&core, &mut rb, "SELECT id FROM s.t").starts_with("42501"));
}

/// 同じ Tx で SCHEMA 配下の関係を作った後に Parse した portal でも、権限・トリガ・ポリシー・行セキュリティの DDL を
/// 簡易クエリと同じく受理し、COMMIT 後に効く。
#[test]
fn extended_security_ddl_after_schema_relation_create_is_accepted() {
    let (core, _g) = world("sql4028-extafter");
    let mut o = owner();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut o, &mut t, "BEGIN");
    tx_ok(
        &core,
        &mut o,
        &mut t,
        "CREATE TABLE s.t2 (id BIGINT PRIMARY KEY)",
    );
    for q in [
        "GRANT SELECT ON s.t TO rb",
        "CREATE TRIGGER g AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION rec()",
        "ALTER TABLE s.t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON s.t FOR SELECT USING (true)",
    ] {
        let r = shown(&ext(&core, "alice", &mut o, &mut t, q));
        assert!(r.starts_with("ok"), "{q}: {r}");
        assert_eq!(t.status(), TransactionStatus::InTransaction, "{q}");
    }
    tx_ok(&core, &mut o, &mut t, "COMMIT");
    let mut o2 = owner();
    assert_eq!(auto(&core, &mut o2, "DROP TRIGGER g ON s.t"), "ok");
    assert_eq!(auto(&core, &mut o2, "DROP POLICY p ON s.t"), "ok");
}
