//! 束縛ロールの主体別の固定と、ACL の対象が DDL 済みの Tx の事前検査へ届く場合の扱い（SQL-80 のポインタ、Issue #3821。
//! 設計記録: `docs/design/explicit-transaction.md`「#3821 の実装記録」）。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;

use crate::sql3746_common::{ctx, ddl_session, ext, new_core, shown, tx_as};
use crate::sql3821_common::{shown_tx, Entry};
use crate::temp_db::CleanupGuard;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Who {
    /// 未束縛ロールの運用者（`allow_ddl`）。
    Operator,
    /// 運用者権限つきの束縛ロール（ID 1）。
    RoleDdl,
    /// 初期ロールの全権限（ID 1。DDL 権限なし）。
    Bootstrap,
    /// `t` に `SELECT, INSERT, UPDATE` を付与された別ロール（ID 2。DDL 権限なし）。
    AclSubject,
}

const ALL: [Who; 4] = [Who::Operator, Who::RoleDdl, Who::Bootstrap, Who::AclSubject];

fn has_ddl(who: Who) -> bool {
    matches!(who, Who::Operator | Who::RoleDdl)
}

fn principal(who: Who) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    match who {
        Who::Operator => s.allow_ddl(),
        Who::RoleDdl => {
            s.bind_role_ids(1, 1);
            s.allow_ddl();
        }
        Who::Bootstrap => {
            s.bind_role_ids(1, 1);
            s.grant_bootstrap_all_privileges();
        }
        Who::AclSubject => s.bind_role_ids(2, 2),
    }
    s
}

/// `ra`（ID 1）・`rb`（ID 2）を作り、`ra` が `t`・`u` を作って `t` を `rb` へ付与した世界。`setup` は `ra` が流す。
fn role_world(label: &str, setup: &[&str]) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    let mut op = ddl_session();
    assert!(op.bind_resolution_tenant("alice"));
    for q in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        core.execute_sql_in_session(&ctx("alice"), &mut op, q)
            .unwrap_or_else(|e| panic!("{q}: {e:?}"));
    }
    let mut ra = principal(Who::RoleDdl);
    for q in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, m BIGINT)",
        "INSERT INTO t (id, n) VALUES (1, 10), (2, 20)",
        "GRANT SELECT, INSERT, UPDATE ON t TO rb",
    ]
    .iter()
    .chain(setup.iter())
    {
        core.execute_sql_in_session(&ctx("alice"), &mut ra, q)
            .unwrap_or_else(|e| panic!("{q}: {e:?}"));
    }
    (core, g)
}

/// 代表の形。0: 別名の受理、1: CHECK OPTION の受理、2: 別名の過多、3: 別名の重複、4: 存在しない列。
const FORMS: &[&str] = &[
    "CREATE VIEW v (a, b) AS SELECT id, n FROM t",
    "CREATE VIEW v AS SELECT id, n FROM t WHERE n > 0 WITH CHECK OPTION",
    "CREATE VIEW v (a, b, c) AS SELECT id, n FROM t",
    "CREATE VIEW v (a, a) AS SELECT id, n FROM t",
    "CREATE VIEW v AS SELECT id, nosuch FROM t WHERE nosuch > 0 WITH CHECK OPTION",
];

/// DDL 権限の有無ごとの期待する SQLSTATE（`FORMS` の順）。権限の無い主体は、構文だけで決まる形（過多・重複）以外は
/// 列の有無によらず `42501` になる。
const EXPECT_DDL: [&str; 5] = ["ok", "ok", "42601", "42701", "42703"];
const EXPECT_NO_DDL: [&str; 5] = ["42501", "42501", "42601", "42701", "42501"];

fn code_of(shown: &str) -> &str {
    let head = shown.split(':').next().unwrap_or("");
    head.split(' ').next().unwrap_or("")
}

fn in_tx(who: Who, setups: &[&str], sql: &str, entry: Entry) -> Vec<String> {
    let (core, _g) = role_world("sql3821-ro", &[]);
    let mut s = principal(who);
    let mut txn = core.new_session_transaction();
    tx_as(&core, "alice", &mut s, &mut txn, "BEGIN").expect("BEGIN");
    let mut out = Vec::new();
    for d in setups {
        out.push(shown_tx(&tx_as(&core, "alice", &mut s, &mut txn, d), &txn));
    }
    let r = match entry {
        Entry::Simple => tx_as(&core, "alice", &mut s, &mut txn, sql),
        _ => ext(&core, "alice", &mut s, &mut txn, sql),
    };
    out.push(shown_tx(&r, &txn));
    out
}

fn autocommit(who: Who, sql: &str) -> String {
    let (core, _g) = role_world("sql3821-ra", &[]);
    shown(&core.execute_sql_in_session(&ctx("alice"), &mut principal(who), sql))
}

/// 主体 × 形 × {簡易, 拡張}。DDL を積まない Tx の結果は autocommit と一致し、絶対値の表に一致する。
/// DDL 権限のある主体は DDL を積んだ Tx でも同じ表になり、無い主体は先行 DDL が `42501` で積めない。
#[test]
fn principals_result_table() {
    for who in ALL {
        let expect = if has_ddl(who) {
            EXPECT_DDL
        } else {
            EXPECT_NO_DDL
        };
        for (i, sql) in FORMS.iter().enumerate() {
            let auto = autocommit(who, sql);
            assert_eq!(code_of(&auto), expect[i], "{who:?} autocommit f{i}: {auto}");
            for entry in [Entry::Simple, Entry::Ext] {
                let plain = in_tx(who, &[], sql, entry);
                assert_eq!(
                    code_of(&plain[0]),
                    expect[i],
                    "{who:?} {entry:?} f{i}: {plain:?}"
                );
                // autocommit と文言まで一致する（Tx の状態の印を除く）。
                let bare = plain[0]
                    .rsplit_once(" [")
                    .map_or(plain[0].as_str(), |(b, _)| b);
                assert_eq!(bare, auto, "{who:?} {entry:?} f{i}");
                let stacked = in_tx(who, &["CREATE SEQUENCE zz"], sql, entry);
                if has_ddl(who) {
                    assert_eq!(code_of(&stacked[0]), "ok", "{who:?} {entry:?}");
                    assert_eq!(code_of(&stacked[1]), expect[i], "{who:?} {entry:?} f{i}");
                } else {
                    assert!(
                        stacked[0].starts_with("42501: permission denied"),
                        "{who:?}: {stacked:?}"
                    );
                }
            }
        }
    }
}

/// DDL 権限の無い主体の `42501` は、基表の有無・列の有無によらず同じ文言になる（存在の判別手段にならない）。
#[test]
fn unprivileged_denial_does_not_depend_on_objects() {
    let forms = [
        "CREATE VIEW v (a, b) AS SELECT id, n FROM t",
        "CREATE VIEW v (a, b) AS SELECT id, nosuch FROM t",
        "CREATE VIEW v (a, b) AS SELECT id, n FROM nosuch",
    ];
    for who in [Who::Bootstrap, Who::AclSubject] {
        for entry in [Entry::Simple, Entry::Ext] {
            let got: Vec<String> = forms
                .iter()
                .map(|f| in_tx(who, &[], f, entry).remove(0))
                .collect();
            assert!(
                got[0].starts_with("42501: permission denied"),
                "{who:?}: {got:?}"
            );
            assert!(
                got.iter().all(|g| *g == got[0]),
                "{who:?} {entry:?}: {got:?}"
            );
        }
    }
}

/// 所有する表への実際に変わる `GRANT`（guarded）と所有する SCHEMA の `DROP SCHEMA`（`schema_changed`）で ACL の対象が
/// DDL 済みの Tx に届いた後の `CREATE VIEW`。所有者相当（`RoleDdl`）を対照に、測った結果を絶対値で固定する。
/// 拒否は固定文言で、対象の有無・他の主体の情報を含まない。
// tracked: #4355, #3533
// 経緯は同文書の「#3818 の実装記録」「#3821 の実装記録」（#4328 で未対応へ改めた。#4343 で ACL の対象の拡張クエリも主体に依らないゲートの結果になった）。
#[test]
fn acl_subject_reaching_ddl_marked_transaction_is_fixed() {
    const AFTER_GUARDED: &str = "0A000: not supported inside an explicit transaction: CREATE VIEW with column aliases or CHECK OPTION is not supported after DDL inside a transaction block yet";
    const AFTER_SCHEMA: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet";
    // (名前, 事前の ra の DDL, ACL の対象が積む DDL, 形 0・1 の ACL の対象の期待, 所有者相当の期待)
    let rows: [(&str, &[&str], &str, &str, &str); 2] = [
        (
            "guarded grant",
            &["CREATE TABLE td (n INTEGER)", "ALTER TABLE td OWNER TO rb"],
            "GRANT SELECT ON td TO ra",
            "42501: permission denied",
            AFTER_GUARDED,
        ),
        (
            "schema_changed drop schema",
            &["CREATE SCHEMA so", "ALTER SCHEMA so OWNER TO rb"],
            "DROP SCHEMA so",
            AFTER_SCHEMA,
            AFTER_SCHEMA,
        ),
    ];
    for (name, setup, ddl, want_acl, want_ra) in rows {
        for (who, want) in [(Who::AclSubject, want_acl), (Who::RoleDdl, want_ra)] {
            for entry in [Entry::Simple, Entry::Ext] {
                for (i, form) in FORMS.iter().enumerate() {
                    let (core, _g) = role_world("sql3821-rr", setup);
                    let mut s = principal(who);
                    let mut txn = core.new_session_transaction();
                    tx_as(&core, "alice", &mut s, &mut txn, "BEGIN").expect("BEGIN");
                    let d = tx_as(&core, "alice", &mut s, &mut txn, ddl);
                    assert!(
                        d.is_ok(),
                        "{name} {who:?}: the ddl must be reachable: {d:?}"
                    );
                    let r = match entry {
                        Entry::Simple => tx_as(&core, "alice", &mut s, &mut txn, form),
                        _ => ext(&core, "alice", &mut s, &mut txn, form),
                    };
                    let text = shown_tx(&r, &txn);
                    match i {
                        0 | 1 => assert!(
                            text.starts_with(want),
                            "{name} {who:?} {entry:?} f{i}: {text}"
                        ),
                        2 => assert!(
                            text.starts_with("42601: "),
                            "{name} {who:?} {entry:?}: {text}"
                        ),
                        3 => assert!(
                            text.starts_with("42701: "),
                            "{name} {who:?} {entry:?}: {text}"
                        ),
                        _ => {}
                    }
                    for leak in ["td", "rb", "nosuch"] {
                        if i < 2 {
                            assert!(
                                !text.contains(leak),
                                "{name} {who:?} {entry:?} f{i}: {text}"
                            );
                        }
                    }
                }
            }
        }
    }
}
