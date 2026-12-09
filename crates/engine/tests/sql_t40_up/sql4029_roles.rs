//! SCHEMA 配下の索引・`DROP TABLE`・`ALTER TABLE` の束縛ロールの主体別の固定と、同じ Tx の `REVOKE` の後の `42501` の
//! 到達性の実測（SQL-80・TABLE-27 のポインタ、Issue #4029。設計記録: `docs/design/explicit-transaction.md`「#4029 の実装記録」）。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;

use crate::sql3746_common::{ctx, ddl_session, ext, shown, tx_as};
use crate::sql4029_common::{world, Entry};
use crate::temp_db::CleanupGuard;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Who {
    /// 運用者権限つきの束縛ロール（ID 1）。
    RoleDdl,
    /// 初期ロールの全権限（ID 1。DDL 権限なし）。
    Bootstrap,
    /// DDL 権限のみの別ロール（ID 2。ACL の付与なし）。
    DdlOnly,
    /// 権限なしの別ロール（ID 2）。
    NoPriv,
    /// DDL 権限なしで SCHEMA の USAGE だけを持つ別ロール（ID 2）。
    NoDdlWithUsage,
}

const ALL: [Who; 5] = [
    Who::RoleDdl,
    Who::Bootstrap,
    Who::DdlOnly,
    Who::NoPriv,
    Who::NoDdlWithUsage,
];

fn has_ddl(who: Who) -> bool {
    matches!(who, Who::RoleDdl | Who::DdlOnly)
}

const DENIED: &str = "42501: permission denied";

fn principal(who: Who) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    match who {
        Who::RoleDdl => {
            s.bind_role_ids(1, 1);
            s.allow_ddl();
        }
        Who::Bootstrap => {
            s.bind_role_ids(1, 1);
            s.grant_bootstrap_all_privileges();
        }
        Who::DdlOnly => {
            s.bind_role_ids(2, 2);
            s.allow_ddl();
        }
        Who::NoPriv | Who::NoDdlWithUsage => s.bind_role_ids(2, 2),
    }
    s
}

/// 運用者が `ra`（ID 1）・`rb`（ID 2）・SCHEMA `s`・表 `s.t`・索引 `s.i` を作った世界。
fn role_world(who: Who) -> (EngineCore, CleanupGuard) {
    let (core, g) = world("sql4029-roles", false);
    let mut op = ddl_session();
    for q in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        core.execute_sql_in_session(&ctx("alice"), &mut op, q)
            .unwrap_or_else(|e| panic!("{q}: {e:?}"));
    }
    if who == Who::NoDdlWithUsage {
        let mut owner = principal(Who::RoleDdl);
        core.execute_sql_in_session(&ctx("alice"), &mut owner, "GRANT USAGE ON SCHEMA s TO rb")
            .expect("grant usage");
    }
    (core, g)
}

const FORMS: &[&str] = &[
    "CREATE INDEX i2 ON s.t (body)",
    "CREATE UNIQUE INDEX u ON s.t (id)",
    "CREATE INDEX i2 ON s.nosuch (body)",
    "CREATE INDEX i2 ON nosuch.t (body)",
    "DROP INDEX s.i",
    "DROP INDEX s.nosuch",
    "DROP INDEX IF EXISTS s.nosuch",
    "DROP TABLE s.t",
    "DROP TABLE s.nosuch",
    "DROP TABLE nosuch.t",
    "DROP TABLE IF EXISTS s.t",
    "ALTER TABLE s.t ADD COLUMN c2 INTEGER",
    "ALTER TABLE s.t ALTER COLUMN body SET NOT NULL",
    "ALTER TABLE s.nosuch ADD COLUMN c2 INTEGER",
    "ALTER TABLE nosuch.t ADD COLUMN c2 INTEGER",
];

fn in_tx(who: Who, sql: &str, entry: Entry) -> String {
    let (core, _g) = role_world(who);
    let mut s = principal(who);
    let mut txn = core.new_session_transaction();
    tx_as(&core, "alice", &mut s, &mut txn, "BEGIN").expect("BEGIN");
    let r = match entry {
        Entry::Simple => tx_as(&core, "alice", &mut s, &mut txn, sql),
        _ => ext(&core, "alice", &mut s, &mut txn, sql),
    };
    shown(&r)
}

fn autocommit(who: Who, sql: &str) -> String {
    let (core, _g) = role_world(who);
    shown(&auto_as_principal(&core, who, sql))
}

fn auto_as_principal(
    core: &EngineCore,
    who: Who,
    sql: &str,
) -> Result<engine::sql::SqlOutcome, engine::sql::allowlist::SqlSurfaceError> {
    core.execute_sql_in_session(&ctx("alice"), &mut principal(who), sql)
}

/// 5 主体 × 3 種の DDL の各形 × {簡易クエリ, 拡張クエリ}。結果（SQLSTATE・文言）は autocommit と一致する。
#[test]
fn principals_match_autocommit_for_every_entry() {
    for who in ALL {
        for sql in FORMS {
            let want = autocommit(who, sql);
            for entry in [Entry::Simple, Entry::Ext] {
                assert_eq!(in_tx(who, sql, entry), want, "{who:?} {entry:?}: {sql}");
            }
        }
    }
}

/// DDL 権限の無い主体は、対象の表・索引・SCHEMA 内の名前の有無によらず同じ拒否になる。
/// SCHEMA 自体が無い形（`nosuch.*`）は autocommit と同じく名前解決の応答（`3F000`）で、Tx でも変わらない。
#[test]
fn unprivileged_principals_get_the_same_denial_regardless_of_objects() {
    let schema_missing = |sql: &str| sql.contains("nosuch.");
    for who in ALL.into_iter().filter(|w| !has_ddl(*w)) {
        for sql in FORMS {
            for entry in [Entry::Simple, Entry::Ext] {
                let got = in_tx(who, sql, entry);
                if schema_missing(sql) {
                    assert_eq!(
                        got, "3F000: schema does not exist: nosuch",
                        "{who:?}: {sql}"
                    );
                } else {
                    assert_eq!(got, DENIED, "{who:?} {entry:?}: {sql}");
                }
            }
        }
    }
}

/// DDL 権限のある主体の不在の応答は autocommit と同じ SQLSTATE（`42P01`・`42704`・`3F000`）。
#[test]
fn ddl_principals_get_the_same_absence_codes() {
    for who in ALL.into_iter().filter(|w| has_ddl(*w)) {
        let code = |sql: &str| in_tx(who, sql, Entry::Simple);
        assert!(code("DROP TABLE s.nosuch").starts_with("42P01"), "{who:?}");
        assert!(code("DROP INDEX s.nosuch").starts_with("42704"), "{who:?}");
        assert!(code("DROP TABLE nosuch.t").starts_with("3F000"), "{who:?}");
        assert_eq!(code("DROP INDEX IF EXISTS s.nosuch"), "ok", "{who:?}");
    }
}

/// 判定順: 権限の検査が未対応形の拒否より先。権限の無い主体には未対応形も `42501`（形の有無を返さない）。
/// DDL 権限のある主体では Tx だけが固定文言で拒否し、autocommit は別の応答になる。
// tracked: #3714
#[test]
fn permission_check_precedes_unsupported_alter_form() {
    let sql = "ALTER TABLE s.t ADD COLUMN m s.mood";
    for who in ALL {
        for entry in [Entry::Simple, Entry::Ext] {
            let got = in_tx(who, sql, entry);
            if has_ddl(who) {
                assert!(got.starts_with("0A000"), "{who:?} {entry:?}: {got}");
                assert_ne!(autocommit(who, sql), got, "{who:?} {entry:?}");
            } else {
                assert_eq!(got, DENIED, "{who:?} {entry:?}");
                assert_eq!(autocommit(who, sql), DENIED);
            }
        }
    }
}

/// `DROP EXPRESSION`（Issue #3715）は Tx でも受理され、全主体・全入口で autocommit と同じ応答になる
/// （権限の無い主体は `42501` が先）。
#[test]
fn drop_expression_matches_autocommit_for_every_principal() {
    let sql = "ALTER TABLE s.t ALTER COLUMN body DROP EXPRESSION";
    for who in ALL {
        for entry in [Entry::Simple, Entry::Ext] {
            let got = in_tx(who, sql, entry);
            if has_ddl(who) {
                assert_eq!(
                    got, "55000: column is not a stored generated column",
                    "{who:?} {entry:?}"
                );
            } else {
                assert_eq!(got, DENIED, "{who:?} {entry:?}");
            }
            assert_eq!(autocommit(who, sql), got, "{who:?} {entry:?}");
        }
    }
}

/// 同じ Tx の `REVOKE` の後の `42501` が SQL 経由で観測できる主体の構成は作れない（実測）。
/// - DDL 権限のある主体は所有者相当で、SCHEMA の USAGE を引かない（`REVOKE` の後も通る。autocommit と一致）。
/// - DDL 権限の無い主体（初期ロールの全権限・非 DDL ロール。SCHEMA・表の所有者にしても）は DDL の入口で拒否される。
/// - `SET ROLE` は運用者権限つきの束縛ロールにも通らない。
///
/// 再判定の `42501` は `core/txn_ddl/schema_recheck_tests.rs` の単体テストが固定する。
#[test]
fn revoke_then_denial_is_not_reachable_through_sql() {
    const DDLS: [&str; 4] = [
        "DROP TABLE s.t",
        "CREATE INDEX i2 ON s.t (body)",
        "ALTER TABLE s.t ADD COLUMN c2 INTEGER",
        "DROP INDEX s.i",
    ];
    for sql in DDLS {
        // 同じ Tx に所有者が REVOKE を積み、DDL 権限のみの別ロールが DDL を流す。
        let (core, _g) = role_world(Who::NoDdlWithUsage);
        let mut owner = principal(Who::RoleDdl);
        let mut rb = principal(Who::DdlOnly);
        let mut txn = core.new_session_transaction();
        tx_as(&core, "alice", &mut owner, &mut txn, "BEGIN").expect("BEGIN");
        let revoke = tx_as(
            &core,
            "alice",
            &mut owner,
            &mut txn,
            "REVOKE USAGE ON SCHEMA s FROM rb",
        );
        assert_eq!(shown(&revoke), "ok");
        let in_txn = shown(&tx_as(&core, "alice", &mut rb, &mut txn, sql));
        // 比較対象: REVOKE を確定させた autocommit の世界。
        let (oracle, _go) = role_world(Who::NoDdlWithUsage);
        auto_principal_ok(&oracle, Who::RoleDdl, "REVOKE USAGE ON SCHEMA s FROM rb");
        let want = shown(&auto_as_principal(&oracle, Who::DdlOnly, sql));
        assert_eq!(in_txn, want, "{sql}");
        assert!(!in_txn.starts_with("42501"), "{sql}: {in_txn}");
        assert_eq!(
            shown(&tx_as(&core, "alice", &mut owner, &mut txn, "COMMIT")),
            "ok"
        );
    }
    // 所有者にしても DDL 権限が無ければ入口で拒否される（Tx も autocommit も）。
    for sql in DDLS {
        let (core, _g) = role_world(Who::NoPriv);
        for q in [
            "ALTER SCHEMA s OWNER TO rb",
            "ALTER TABLE s.t OWNER TO rb",
            "GRANT USAGE, CREATE ON SCHEMA s TO rb",
        ] {
            auto_principal_ok(&core, Who::RoleDdl, q);
        }
        let mut rb = principal(Who::NoPriv);
        let mut txn = core.new_session_transaction();
        tx_as(&core, "alice", &mut rb, &mut txn, "BEGIN").expect("BEGIN");
        assert_eq!(
            shown(&tx_as(&core, "alice", &mut rb, &mut txn, sql)),
            DENIED,
            "{sql}"
        );
        assert_eq!(
            shown(&auto_as_principal(&core, Who::NoPriv, sql)),
            DENIED,
            "{sql}"
        );
    }
    // `SET ROLE` は通らず、同じ Tx の後続の DDL は中止された Tx で拒否される。
    let (core, _g) = role_world(Who::RoleDdl);
    let mut s = principal(Who::RoleDdl);
    let mut txn = core.new_session_transaction();
    tx_as(&core, "alice", &mut s, &mut txn, "BEGIN").expect("BEGIN");
    assert_eq!(
        shown(&tx_as(&core, "alice", &mut s, &mut txn, "SET ROLE rb")),
        DENIED
    );
    assert_eq!(
        shown(&auto_as_principal(&core, Who::RoleDdl, "SET ROLE rb")),
        DENIED
    );
}

fn auto_principal_ok(core: &EngineCore, who: Who, sql: &str) {
    auto_as_principal(core, who, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}
