//! DDL を積んだ明示 Tx の `SET ROLE`・`RESET ROLE` と、切り替え中の現在ロールの実在確認（Issue #4354。
//! SQL-80・SQL-39・SQL-40・RLS-12 のポインタ。設計記録: `docs/design/explicit-transaction.md` の「#4354 の実装記録」）。
//!
//! 固定する内容。
//! - 同じ Tx の付与・剥奪・作成・削除を反映し、セッションのロールからの `SET` オプション付きの付与だけで判定する
//!   （PostgreSQL 17 の実測は同じ文書の「#4352 の設計案」の表）。
//! - 切り替えた後の後続文は、同じ DDL を autocommit で先に確定させた世界（オラクル）と同じ結果か、固定文言の `0A000`。
//! - 他テナントのロールは、在っても無くても同じ応答。
//! - 巻き戻しで切り替えが戻り、破棄した Tx が払い出したロール ID は再利用しない。
//! - 別のセッションが現在ロールを削除したら、どの入口からも固定文言の `42501`。

use engine::core::{CopyPlan, EngineCore};
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};

use crate::sql4039_common::{ctx, owner, ra_id, run, step, step_ok, verdict, world};

const DENIED: &str = "42501|";
const SWITCHED: &str = "SetRole";

/// 解決テナントを束縛した `ra`（拡張クエリの入口は解決テナントが要る）。
fn session() -> SessionState {
    let mut s = owner(0);
    assert!(s.bind_resolution_tenant("alice"));
    s
}

fn expect<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
    prefix: &str,
) {
    let got = step(core, "alice", s, t, sql);
    assert!(got.starts_with(prefix), "{sql}: want {prefix}, got {got}");
}

/// PostgreSQL 17 の実測（設計案の表の 1a〜4c・8d）と同じ形を 1 セッションで流す。`(文, 期待の先頭, 現在ロールが
/// セッションのロールから離れているか)`。
#[test]
fn membership_changes_of_the_same_transaction_decide_the_switch() {
    type Step = (&'static str, &'static str, bool);
    let cases: &[(&str, &[&str], &[Step])] = &[
        (
            "1a",
            &[],
            &[
                ("GRANT rc TO ra WITH SET TRUE", "", false),
                ("SET ROLE rc", SWITCHED, true),
                ("RESET ROLE", SWITCHED, false),
            ],
        ),
        (
            "1b",
            &[],
            &[
                ("GRANT rc TO ra WITH SET FALSE", "", false),
                ("SET ROLE rc", DENIED, false),
            ],
        ),
        (
            "1c",
            &[],
            &[
                ("GRANT rc TO ra WITH INHERIT FALSE, SET TRUE", "", false),
                ("SET ROLE rc", SWITCHED, true),
            ],
        ),
        (
            "1d",
            &["GRANT rc TO ra WITH SET FALSE"],
            &[
                ("GRANT rc TO ra WITH SET TRUE", "", false),
                ("SET ROLE rc", SWITCHED, true),
            ],
        ),
        (
            "2",
            &["GRANT rc TO ra"],
            &[
                ("REVOKE rc FROM ra", "", false),
                ("SET ROLE rc", DENIED, false),
            ],
        ),
        (
            "2b",
            &["GRANT rc TO ra"],
            &[
                ("SET ROLE rc", SWITCHED, true),
                ("RESET ROLE", SWITCHED, false),
                ("REVOKE rc FROM ra", "", false),
                ("SET ROLE rc", DENIED, false),
            ],
        ),
        (
            "3a",
            &[],
            &[("CREATE ROLE n", "", false), ("SET ROLE n", DENIED, false)],
        ),
        (
            "3c",
            &[],
            &[
                ("CREATE ROLE n", "", false),
                ("GRANT n TO ra WITH SET TRUE", "", false),
                ("SET ROLE n", SWITCHED, true),
            ],
        ),
        (
            "8d",
            &[],
            &[
                ("CREATE ROLE n", "", false),
                ("GRANT n TO ra", "", false),
                ("DROP ROLE n", "", false),
                ("SET ROLE n", "42704|", false),
            ],
        ),
    ];
    for (name, pre, steps) in cases {
        let (core, _g) = world(&format!("sql4354-pg-{name}"), false);
        let mut s = session();
        for sql in *pre {
            run(&core, "alice", &mut s, sql);
        }
        let mut t = core.new_session_transaction();
        step_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        for (sql, prefix, switched) in *steps {
            expect(&core, &mut s, &mut t, sql, prefix);
            assert_eq!(
                s.current_role_id() != Some(ra_id(0)),
                *switched,
                "{name}: {sql}"
            );
        }
        step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
        assert_eq!(s.current_role_id(), Some(ra_id(0)), "{name}");
    }
}

/// `ROLLBACK TO` は切り替えと、同じ区間の付与・作成を一緒に戻す（実測 4・4b・4c・5）。`COMMIT` は切り替えを残し、
/// `ROLLBACK` は戻す（実測 6）。
#[test]
fn rollback_restores_the_switch_together_with_the_memberships() {
    let (core, _g) = world("sql4354-savepoint", false);
    let mut s = session();
    let mut t = core.new_session_transaction();
    for sql in [
        "BEGIN",
        "SAVEPOINT sa",
        "GRANT rc TO ra",
        "SAVEPOINT sb",
        "CREATE ROLE n5",
        "GRANT n5 TO ra",
        "SAVEPOINT sc",
    ] {
        step_ok(&core, "alice", &mut s, &mut t, sql);
    }
    expect(&core, &mut s, &mut t, "SET ROLE n5", SWITCHED);
    step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO sc");
    assert_eq!(s.current_role_id(), Some(ra_id(0)));
    expect(&core, &mut s, &mut t, "SET ROLE n5", SWITCHED);
    step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO sb");
    assert_eq!(s.current_role_id(), Some(ra_id(0)));
    expect(&core, &mut s, &mut t, "SET ROLE rc", SWITCHED);
    expect(&core, &mut s, &mut t, "RESET ROLE", SWITCHED);
    expect(&core, &mut s, &mut t, "SET ROLE n5", "42704|");
    step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO sa");
    expect(&core, &mut s, &mut t, "SET ROLE rc", DENIED);
    step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");

    for (end, switched) in [("ROLLBACK", false), ("COMMIT", true)] {
        for sql in ["BEGIN", "GRANT rc TO ra", "SET ROLE rc", end] {
            step_ok(&core, "alice", &mut s, &mut t, sql);
        }
        assert_eq!(s.current_role_id() != Some(ra_id(0)), switched, "{end}");
    }
}

/// 切り替えた後にメンバーシップを剥奪しても、現在ロールは再検査しない（実測 7）。戻した後は切り替えられない。
#[test]
fn revoking_the_membership_does_not_recheck_the_current_role() {
    let (core, _g) = world("sql4354-revoke-after-switch", false);
    let mut s = session();
    let mut other = session();
    run(&core, "alice", &mut s, "GRANT rc TO ra");
    let mut t = core.new_session_transaction();
    step_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    expect(&core, &mut s, &mut t, "SET ROLE rc", SWITCHED);
    let switched = s.current_role_id();
    // 同じ Tx へ、切り替えていないセッションで剥奪を積む。
    step_ok(&core, "alice", &mut other, &mut t, "REVOKE rc FROM ra");
    expect(&core, &mut s, &mut t, "SELECT current_user", "rows");
    assert_eq!(s.current_role_id(), switched);
    expect(&core, &mut s, &mut t, "RESET ROLE", SWITCHED);
    expect(&core, &mut s, &mut t, "SET ROLE rc", DENIED);
    step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
}

/// 権限・ポリシーの DDL を積んだ Tx で閉じる形は、切り替えの有無に依らない従来の後続文ゲート。
const DECLARE_T: &str = "DECLARE cur CURSOR FOR SELECT a FROM t";

/// `FOLLOWERS` のうち固定文言の `0A000` になる `(世界, 文)`。ここに無い形は受理して一致する。
const CLOSED_FOLLOWERS: &[(&str, &str)] = &[
    ("table-and-usage-grant", DECLARE_T),
    ("table-and-usage-revoke", DECLARE_T),
    ("restrictive-policy-for-a-group", DECLARE_T),
];

/// 切り替えた後の後続文は、同じ DDL を先に確定させた世界と同じ結果。閉じる形は [`CLOSED_FOLLOWERS`] で固定する。
// tracked: #3533
// intentional: docs/design/explicit-transaction.md
#[test]
fn followers_after_the_switch_match_the_committed_oracle() {
    let cases: &[(&str, &[&str], &[&str])] = &[
        ("create-table", &[], &["CREATE TABLE late (a TEXT)"]),
        ("add-column", &[], &["ALTER TABLE t ADD COLUMN b TEXT"]),
        (
            "table-and-revoke",
            &[],
            &["CREATE TABLE late (a TEXT)", "REVOKE SELECT ON t FROM rb"],
        ),
        (
            "table-and-usage-grant",
            &[],
            &[
                "CREATE TABLE late (a TEXT)",
                "GRANT USAGE ON SCHEMA s TO rb",
            ],
        ),
        (
            "table-and-usage-revoke",
            &["GRANT USAGE ON SCHEMA s TO rb"],
            &[
                "CREATE TABLE late (a TEXT)",
                "REVOKE USAGE ON SCHEMA s FROM rb",
            ],
        ),
        (
            "table-and-membership-revoke",
            &["GRANT SELECT ON t TO grp", "REVOKE SELECT ON t FROM rb"],
            &["CREATE TABLE late (a TEXT)", "REVOKE grp FROM rb"],
        ),
        (
            "restrictive-policy-for-a-group",
            &[],
            &[
                "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
                "CREATE POLICY p0 ON t FOR SELECT USING (true)",
                "CREATE POLICY p1 ON t AS RESTRICTIVE TO grp USING (a = 'none')",
            ],
        ),
    ];
    const FOLLOWERS: &[&str] = &[
        "SELECT a FROM t",
        "SELECT count(*) FROM t",
        "SELECT a FROM s.t",
        "INSERT INTO t (a) VALUES ('i')",
        "UPDATE t SET a = 'u'",
        "DELETE FROM t",
        "TRUNCATE t",
        "EXPLAIN SELECT a FROM t",
        "COPY t TO STDOUT",
        "SELECT current_user",
        "DECLARE cur CURSOR FOR SELECT a FROM t",
    ];
    for (name, pre, ddls) in cases {
        let observe = |target: bool| -> Vec<String> {
            let (core, _g) = world(&format!("sql4354-oracle-{name}-{target}"), false);
            let mut a = session();
            run(&core, "alice", &mut a, "GRANT rb TO ra");
            for sql in *pre {
                run(&core, "alice", &mut a, sql);
            }
            if !target {
                for sql in *ddls {
                    run(&core, "alice", &mut a, sql);
                }
            }
            FOLLOWERS
                .iter()
                .map(|follower| {
                    let mut s = session();
                    let mut t = core.new_session_transaction();
                    step_ok(&core, "alice", &mut s, &mut t, "BEGIN");
                    if target {
                        for sql in *ddls {
                            step_ok(&core, "alice", &mut s, &mut t, sql);
                        }
                    }
                    expect(&core, &mut s, &mut t, "SET ROLE rb", SWITCHED);
                    let got = step(&core, "alice", &mut s, &mut t, follower);
                    step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
                    got
                })
                .collect()
        };
        let oracle = observe(false);
        let stacked = observe(true);
        // 両世界が同じ拒否で一致しても通らないよう、成功するはずの代表の文は行を返すことを確かめる。
        if matches!(
            *name,
            "create-table" | "add-column" | "table-and-usage-grant"
        ) {
            let mut expected = vec![
                "SELECT a FROM t",
                "SELECT count(*) FROM t",
                "SELECT current_user",
            ];
            if *name == "table-and-usage-grant" {
                expected.push("SELECT a FROM s.t");
            }
            for (follower, want) in FOLLOWERS.iter().zip(&oracle) {
                if expected.contains(follower) {
                    assert!(want.starts_with("rows [["), "{name}: {follower}: {want}");
                }
            }
        }
        for ((follower, want), got) in FOLLOWERS.iter().zip(&oracle).zip(&stacked) {
            if CLOSED_FOLLOWERS.contains(&(*name, *follower)) {
                assert!(got.starts_with("0A000|"), "{name}: {follower}: {got}");
            } else {
                assert_eq!(got, want, "{name}: {follower}");
            }
        }
    }
}

/// 同じ Tx で作り直した表は、先に確定させた世界と同じく付与が無ければ `42501`、付与すれば読める（旧い表への付与は
/// 引き継がない）。同じ Tx で新しい名前に作った表は、付与しても `42P01`（意図的な差）。
#[test]
fn tables_created_in_the_same_transaction_as_seen_by_the_switched_role() {
    let (core, _g) = world("sql4354-recreate", false);
    let mut s = session();
    run(&core, "alice", &mut s, "GRANT rb TO ra");
    let recreate: &[&str] = &["DROP TABLE t", "CREATE TABLE t (a TEXT)"];
    let fresh: &[&str] = &["CREATE TABLE fresh (a TEXT)"];
    for (ddls, grant, table, want) in [
        (recreate, None, "t", "42501|"),
        (recreate, Some("GRANT SELECT ON t TO rb"), "t", "rows []"),
        (fresh, None, "fresh", "42P01|"),
        (
            fresh,
            Some("GRANT SELECT ON fresh TO rb"),
            "fresh",
            "42P01|",
        ),
    ] {
        let mut t = core.new_session_transaction();
        step_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        for sql in ddls.iter().copied().chain(grant) {
            step_ok(&core, "alice", &mut s, &mut t, sql);
        }
        expect(&core, &mut s, &mut t, "SET ROLE rb", SWITCHED);
        expect(
            &core,
            &mut s,
            &mut t,
            &format!("SELECT a FROM {table}"),
            want,
        );
        step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    }
}

/// 他テナント（bob・carol）にだけ在るロールは、DDL の後の `SET ROLE` でも不在と同じ応答と Tx の状態になる。
/// 同じ名前を自テナントで作れば、自テナントの権限だけで判定する。
#[test]
fn other_tenant_roles_are_indistinguishable_from_missing_ones() {
    let observe = |others_have_role: bool| -> Vec<String> {
        let (core, _g) = world(&format!("sql4354-tenant-{others_have_role}"), true);
        if others_have_role {
            for (i, tenant) in [(1usize, "bob"), (2, "carol")] {
                let mut a = owner(i);
                run(&core, tenant, &mut a, "CREATE ROLE elsewhere");
                run(&core, tenant, &mut a, "GRANT elsewhere TO ra");
            }
        }
        let mut s = session();
        let mut t = core.new_session_transaction();
        let mut out = Vec::new();
        for sql in [
            "BEGIN",
            "CREATE TABLE late (a TEXT)",
            "SAVEPOINT a",
            "SET ROLE elsewhere",
            "ROLLBACK TO a",
            "CREATE ROLE elsewhere",
            "GRANT elsewhere TO ra",
            "SET ROLE elsewhere",
            "SELECT a FROM t",
            "ROLLBACK",
        ] {
            let got = step(&core, "alice", &mut s, &mut t, sql);
            out.push(format!("{got} [{:?}]", t.status()));
        }
        out
    };
    let without = observe(false);
    assert_eq!(without, observe(true));
    assert!(without[3].starts_with("42704|"), "{without:?}");
    assert!(without[7].starts_with(SWITCHED), "{without:?}");
    assert!(without[8].starts_with(DENIED), "{without:?}");
}

/// 破棄した Tx が払い出したロール ID は、後の `CREATE ROLE`（別のセッションを含む）が再利用しない。
#[test]
fn role_ids_of_discarded_transactions_are_not_reused() {
    let (core, _g) = world("sql4354-role-ids", false);
    let mut setup = session();
    run(
        &core,
        "alice",
        &mut setup,
        "CREATE TABLE p (id BIGINT PRIMARY KEY)",
    );
    run(
        &core,
        "alice",
        &mut setup,
        "CREATE TABLE c (parent_id BIGINT REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
    );
    let mut highest = 0u64;
    for (n, end) in [
        "rollback",
        "rollback-to",
        "commit-failure",
        "implicit-abort",
        "drop-transaction",
    ]
    .iter()
    .enumerate()
    {
        let mut s = session();
        let role = format!("gone{n}");
        let create = format!("CREATE ROLE {role}");
        let grant = format!("GRANT {role} TO ra");
        let set = format!("SET ROLE {role}");
        let mut t = core.new_session_transaction();
        if *end == "implicit-abort" {
            core.begin_implicit_transaction_for(&mut t, &s, &[&create, &grant, &set])
                .expect("begin implicit");
        } else {
            step_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        }
        if *end == "rollback-to" {
            step_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT a");
        }
        if *end == "commit-failure" {
            step_ok(
                &core,
                "alice",
                &mut s,
                &mut t,
                "INSERT INTO c (parent_id) VALUES (99)",
            );
        }
        step_ok(&core, "alice", &mut s, &mut t, &create);
        step_ok(&core, "alice", &mut s, &mut t, &grant);
        step_ok(&core, "alice", &mut s, &mut t, &set);
        let discarded = s.current_role_id().expect("switched");
        assert!(discarded > highest, "{end}: {discarded} <= {highest}");
        highest = discarded;
        match *end {
            "rollback" => {
                step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
                assert_eq!(s.current_role_id(), Some(ra_id(0)));
            }
            "rollback-to" => {
                step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO a");
                assert_eq!(s.current_role_id(), Some(ra_id(0)));
                step_ok(&core, "alice", &mut s, &mut t, "COMMIT");
            }
            "commit-failure" => {
                expect(&core, &mut s, &mut t, "COMMIT", "23503|");
                assert_eq!(s.current_role_id(), Some(ra_id(0)));
            }
            "implicit-abort" => t.abort_implicit(),
            _ => drop(t),
        }
        // 別のセッションが次に作るロールは、破棄した ID より大きい。
        let mut next = session();
        let kept = format!("kept{n}");
        run(&core, "alice", &mut next, &format!("CREATE ROLE {kept}"));
        run(&core, "alice", &mut next, &format!("GRANT {kept} TO ra"));
        run(&core, "alice", &mut next, &format!("SET ROLE {kept}"));
        let id = next.current_role_id().expect("switched");
        assert!(id > highest, "{end}: {id} <= {highest}");
        highest = id;
    }
}

/// 別のセッションが現在ロールを削除したら、実行・Parse・Describe・`COPY`・カーソルのどの入口からも `42501`。
/// `SET ROLE`・`RESET ROLE`・トランザクション制御は通り、切り替えていないセッションは影響を受けない。
#[test]
fn a_role_dropped_by_another_session_is_refused_at_every_entry() {
    let (core, _g) = world("sql4354-dropped", false);
    let mut admin = session();
    for sql in [
        "GRANT SELECT, INSERT ON t TO PUBLIC",
        "CREATE ROLE gone",
        "GRANT gone TO ra",
        "GRANT grp TO ra",
    ] {
        run(&core, "alice", &mut admin, sql);
    }
    let cx = ctx("alice");
    let mut s = session();
    run(&core, "alice", &mut s, "SET ROLE gone");

    // 削除の前に作った準備済み文・束縛済みの文・持ち越すカーソル。
    let select = "SELECT a FROM t";
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(&s, select, &[])
        .expect("parse before drop");
    let parsed = core
        .bind_prepared_in_session(&s, &prepared, &[])
        .expect("bind before drop");
    let mut held = core.new_session_transaction();
    for sql in [
        "BEGIN",
        "DECLARE h CURSOR WITH HOLD FOR SELECT a FROM t",
        "COMMIT",
    ] {
        step_ok(&core, "alice", &mut s, &mut held, sql);
    }
    let mut copying = core.new_session_transaction();
    step_ok(&core, "alice", &mut s, &mut copying, "BEGIN");
    let batch = match core.begin_copy_in_txn(&cx, &s, &mut copying, "COPY t (a) FROM STDIN") {
        Ok(CopyPlan::From(mut c)) => {
            c.feed(b"n\n").expect("feed");
            c.finish().expect("finish")
        }
        _ => panic!("COPY FROM must start before the drop"),
    };

    run(&core, "alice", &mut admin, "DROP ROLE gone");

    let denied = |r: Result<(), engine::sql::allowlist::SqlSurfaceError>, entry: &str| {
        let e = r.expect_err(entry);
        assert_eq!(e.wire_code(), "42501", "{entry}: {e}");
        assert!(!e.to_string().contains("gone"), "{entry}: {e}");
    };
    denied(
        core.execute_sql_in_session(&cx, &mut s, select).map(drop),
        "simple autocommit",
    );
    denied(
        core.execute_sql_in_session(&cx, &mut s, "SELECT 1")
            .map(drop),
        "constant select",
    );
    denied(
        core.parse_sql_prepared_with_declared_in_session(&s, select, &[])
            .map(drop),
        "parse",
    );
    // 解析の段で失敗する文も、表・列の有無を返さない（簡易・拡張クエリ）。
    for sql in ["SELECT nope FROM t", "SELECT a FROM nosuch"] {
        denied(core.execute_sql_in_session(&cx, &mut s, sql).map(drop), sql);
        denied(
            core.parse_sql_prepared_with_declared_in_session(&s, sql, &[])
                .map(drop),
            sql,
        );
        let mut t = core.new_session_transaction();
        step_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        denied(
            core.parse_sql_prepared_with_declared_in_txn(&s, &t, sql, &[])
                .map(drop),
            sql,
        );
        denied(
            core.execute_sql_in_txn(&cx, &mut s, &mut t, sql).map(drop),
            sql,
        );
        step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    }
    denied(
        core.describe_prepared_in_session(&s, &prepared).map(drop),
        "describe statement",
    );
    denied(
        core.describe_parsed_in_session(&s, &parsed).map(drop),
        "describe portal",
    );
    denied(
        core.execute_parsed_in_session(&cx, &mut s, &parsed)
            .map(drop),
        "execute parsed",
    );
    denied(
        core.begin_copy(&cx, &s, "COPY t TO STDOUT").map(drop),
        "copy autocommit",
    );
    denied(
        core.commit_copy_in_txn_in_session(&cx, &mut s, &mut copying, batch)
            .map(drop),
        "copy commit",
    );
    assert_eq!(copying.status(), TransactionStatus::Failed);
    step_ok(&core, "alice", &mut s, &mut copying, "ROLLBACK");
    denied(
        core.execute_sql_in_txn(&cx, &mut s, &mut held, "FETCH ALL FROM h")
            .map(drop),
        "fetch held cursor",
    );

    denied(
        core.bind_prepared_in_session(&s, &prepared, &[]).map(drop),
        "bind",
    );

    let mut t = core.new_session_transaction();
    step_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    denied(
        core.bind_prepared_in_txn(&s, &t, &prepared, &[]).map(drop),
        "bind in txn",
    );
    denied(
        core.parse_sql_prepared_with_declared_in_txn(&s, &t, select, &[])
            .map(drop),
        "parse in txn",
    );
    denied(
        core.describe_prepared_in_txn(&s, &t, &prepared).map(drop),
        "describe statement in txn",
    );
    denied(
        core.describe_parsed_in_txn(&s, &t, &parsed).map(drop),
        "describe portal in txn",
    );
    denied(
        core.execute_prepared_in_txn(&cx, &mut s, &mut t, &prepared, &parsed)
            .map(drop),
        "execute prepared in txn",
    );
    assert_eq!(t.status(), TransactionStatus::Failed);
    step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    step_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    denied(
        core.begin_copy_in_txn(&cx, &s, &mut t, "COPY t TO STDOUT")
            .map(drop),
        "copy in txn",
    );
    step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");

    // `DISCARD ALL` は通り、現在ロールはセッションのロールへ戻る。Tx の中では従来どおり `25001`。
    let mut pooled = session();
    run(&core, "alice", &mut admin, "CREATE ROLE gone2");
    run(&core, "alice", &mut admin, "GRANT gone2 TO ra");
    run(&core, "alice", &mut pooled, "SET ROLE gone2");
    run(&core, "alice", &mut admin, "DROP ROLE gone2");
    let mut t = core.new_session_transaction();
    step_ok(&core, "alice", &mut pooled, &mut t, "BEGIN");
    expect(&core, &mut pooled, &mut t, "DISCARD ALL", "25001|");
    step_ok(&core, "alice", &mut pooled, &mut t, "ROLLBACK");
    assert_ne!(pooled.current_role_id(), Some(ra_id(0)));
    step_ok(&core, "alice", &mut pooled, &mut t, "DISCARD ALL");
    assert_eq!(pooled.current_role_id(), Some(ra_id(0)));
    expect(&core, &mut pooled, &mut t, select, "rows");

    // 切り替えていないセッションと、切り替え直し。
    let got = verdict(&core.execute_sql_in_session(&cx, &mut admin, select));
    assert!(got.starts_with("rows"), "{got}");
    run(&core, "alice", &mut s, "SET ROLE grp");
    run(&core, "alice", &mut s, select);
    run(&core, "alice", &mut s, "RESET ROLE");
    run(&core, "alice", &mut s, select);
}

/// 同じ Tx で作ったロールへ切り替えた直後の文は通る（実在は write txn で確かめる）。同じ Tx へ別のセッションが
/// 削除を積むと拒否し、`ROLLBACK TO` で削除が戻れば通る。
#[test]
fn existence_is_checked_against_the_transaction_view() {
    let (core, _g) = world("sql4354-txn-view", false);
    let mut admin = session();
    run(&core, "alice", &mut admin, "GRANT SELECT ON t TO PUBLIC");
    let mut s = session();
    let mut t = core.new_session_transaction();
    for sql in ["BEGIN", "CREATE ROLE n", "GRANT n TO ra", "SET ROLE n"] {
        step_ok(&core, "alice", &mut s, &mut t, sql);
    }
    expect(&core, &mut s, &mut t, "SELECT a FROM t", "rows");
    step_ok(&core, "alice", &mut admin, &mut t, "SAVEPOINT before_drop");
    step_ok(&core, "alice", &mut admin, &mut t, "DROP ROLE n");
    expect(&core, &mut s, &mut t, "SELECT a FROM t", DENIED);
    step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO before_drop");
    expect(&core, &mut s, &mut t, "SELECT a FROM t", "rows");
    step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(s.current_role_id(), Some(ra_id(0)));
}

/// ビュー・SEQUENCE・関数の権限。「同じ Tx の剥奪」と「同じ Tx の付与」で同じ集合を使う。
const OBJECT_GRANTS: &[&str] = &[
    "GRANT SELECT, INSERT, UPDATE, DELETE ON t TO rb",
    "GRANT SELECT, INSERT, UPDATE, DELETE ON v TO rb",
    "GRANT SELECT, INSERT, UPDATE, DELETE ON vv TO rb",
    "GRANT SELECT, INSERT ON d TO rb",
    "GRANT SELECT ON files TO rb",
    "GRANT USAGE ON SCHEMA tg TO rb",
    "GRANT INSERT ON tg.w TO rb",
    "GRANT SELECT, INSERT ON log TO rb",
    "GRANT USAGE ON SEQUENCE q TO rb",
    "GRANT UPDATE ON SEQUENCE q TO rb",
    "GRANT EXECUTE ON FUNCTION g TO rb",
    "GRANT EXECUTE ON FUNCTION h TO rb",
    "GRANT EXECUTE ON FUNCTION iv TO rb",
];

const OBJECT_REVOKES: &[&str] = &[
    "REVOKE SELECT, INSERT, UPDATE, DELETE ON t FROM rb",
    "REVOKE SELECT, INSERT, UPDATE, DELETE ON v FROM rb",
    "REVOKE SELECT, INSERT, UPDATE, DELETE ON vv FROM rb",
    "REVOKE SELECT, INSERT ON d FROM rb",
    "REVOKE SELECT ON files FROM rb",
    "REVOKE INSERT ON tg.w FROM rb",
    "REVOKE SELECT, INSERT ON log FROM rb",
    "REVOKE USAGE ON SEQUENCE q FROM rb",
    "REVOKE UPDATE ON SEQUENCE q FROM rb",
    "REVOKE EXECUTE ON FUNCTION g FROM rb",
    "REVOKE EXECUTE ON FUNCTION h FROM rb",
    "REVOKE EXECUTE ON FUNCTION iv FROM rb",
];

/// `object_followers_after_the_switch_match_the_committed_oracle` で固定文言の `0A000` になる形か。ここに無い形は
/// 受理して一致する。理由はどれも切り替えの有無に依らない従来の後続文ゲート。
/// - 本体を持つ SQL 関数の最上位の呼び出し: DDL の後は閉じる（意図的な拒否）
/// - ビュー経由の書き込み: 権限の DDL の後は閉じる（意図的な拒否）
/// - `DECLARE`: 権限の DDL の後は閉じる
///
/// 権限の判定が先に `42501` を返す形（剥奪の世界のビューなど）は閉鎖ではなく一致になる。
fn closed_object_form(world: &str, sql: &str) -> bool {
    match sql {
        "SELECT h()" | "SELECT iv(1)" => true,
        "INSERT INTO v (a) VALUES ('i')"
        | "UPDATE v SET a = 'u'"
        | "DELETE FROM v"
        | "INSERT INTO vv (a) VALUES ('i')"
        | "DECLARE c CURSOR FOR SELECT a FROM v" => world == "granted",
        "DECLARE c CURSOR FOR SELECT a FROM t" => world != "unchanged",
        _ => false,
    }
}

/// ビュー・入れ子のビュー・SEQUENCE（列の既定値を含む）・宣言的 UDF と SQL 関数（`SECURITY DEFINER` は受理しないため
/// 呼び出し元の権限の形だけ）・`USING PLAN`・カーソルの `FETCH` も、切り替えた後は先に確定させた世界と同じ結果。
/// 閉じる形は [`closed_object_form`] で固定する。同じ Tx の剥奪・付与が効くことを含む（確定済みの権限で通る形が
/// あれば一致しない）。
// tracked: #3533
// intentional: docs/design/explicit-transaction.md
#[test]
fn object_followers_after_the_switch_match_the_committed_oracle() {
    const SCENARIOS: &[&[&str]] = &[
        &["SELECT a FROM t"],
        &["SELECT a FROM v"],
        &["SELECT a FROM vv"],
        &["INSERT INTO v (a) VALUES ('i')"],
        &["UPDATE v SET a = 'u'"],
        &["DELETE FROM v"],
        &["INSERT INTO vv (a) VALUES ('i')"],
        &["SELECT nextval('q')", "SELECT currval('q')"],
        &["SELECT setval('q', 10)", "SELECT nextval('q')"],
        &["INSERT INTO d (a) VALUES ('i')", "SELECT a FROM d"],
        &["SELECT g(1)"],
        &["SELECT g(1) FROM t"],
        // 本体が別の表へ書くトリガ。
        &["INSERT INTO tg.w (a) VALUES ('i')", "SELECT a FROM log"],
        &["SELECT h()"],
        &["SELECT iv(1)"],
        &["SELECT path FROM files USING PLAN('find alpha') LIMIT 5"],
        &["EXPLAIN SELECT path FROM files USING PLAN('find alpha') LIMIT 5"],
        &["DECLARE c CURSOR FOR SELECT a FROM v", "FETCH ALL FROM c"],
        // 切り替える前に宣言したカーソルの `FETCH`。
        &[
            "RESET ROLE",
            "DECLARE c CURSOR FOR SELECT a FROM t",
            "SET ROLE rb",
            "FETCH ALL FROM c",
        ],
    ];
    let with_late = |acl: &[&'static str]| -> Vec<&'static str> {
        let mut ddls = vec!["CREATE TABLE late (a TEXT)"];
        ddls.extend_from_slice(acl);
        ddls
    };
    // `(名前, 両世界で先に確定させる権限, Tx に積む DDL)`。
    let cases: [(&str, &[&str], Vec<&str>); 3] = [
        ("unchanged", OBJECT_GRANTS, with_late(&[])),
        ("revoked", OBJECT_GRANTS, with_late(OBJECT_REVOKES)),
        ("granted", OBJECT_REVOKES, with_late(OBJECT_GRANTS)),
    ];
    for (name, pre, ddls) in &cases {
        for (i, (scenario, extended)) in SCENARIOS
            .iter()
            .flat_map(|s| [(s, false), (s, true)])
            .enumerate()
        {
            let observe = |target: bool| -> Vec<String> {
                let w = crate::sql3743_common::world_without_roles(&format!(
                    "sql4354-obj-{name}-{i}-{target}"
                ));
                let core = &w.core;
                let mut op = crate::sql3743_common::operator("alice");
                for role in ["ra", "rb"] {
                    run(core, "alice", &mut op, &format!("CREATE ROLE {role}"));
                }
                let mut a = crate::sql3743_common::owner("alice");
                for sql in [
                    "GRANT rb TO ra",
                    "CREATE TABLE t (a TEXT)",
                    "INSERT INTO t (a) VALUES ('p1')",
                    crate::sql3743_common::CREATE,
                    "INSERT INTO files (path, body) VALUES ('a.md', 'alpha') USING OPERATION_ID 'a1'",
                    "CREATE VIEW v AS SELECT a FROM t",
                    "CREATE VIEW vv AS SELECT a FROM v",
                    "CREATE SEQUENCE q",
                    "CREATE TABLE d (a TEXT, n BIGINT DEFAULT nextval('q'))",
                    "CREATE SCHEMA tg",
                    "CREATE TABLE tg.w (a TEXT)",
                    "CREATE TABLE log (a TEXT)",
                    "CREATE FUNCTION rec() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log (a) VALUES (NEW.a); RETURN NEW; END $$",
                    "CREATE TRIGGER trg AFTER INSERT ON tg.w FOR EACH ROW EXECUTE FUNCTION rec()",
                    "CREATE FUNCTION g(x int) AS x + 1",
                    "CREATE FUNCTION h() RETURNS bigint LANGUAGE sql AS $$ SELECT count(*) FROM t $$",
                    "REVOKE EXECUTE ON FUNCTION g FROM PUBLIC",
                    "REVOKE EXECUTE ON FUNCTION h FROM PUBLIC",
                    "CREATE FUNCTION iv(x int) RETURNS int LANGUAGE sql SECURITY INVOKER AS $$ SELECT x $$",
                    "REVOKE EXECUTE ON FUNCTION iv FROM PUBLIC",
                ]
                .iter()
                .chain(pre.iter())
                {
                    run(core, "alice", &mut a, sql);
                }
                if !target {
                    for sql in ddls {
                        run(core, "alice", &mut a, sql);
                    }
                }
                let mut t = core.new_session_transaction();
                step_ok(core, "alice", &mut a, &mut t, "BEGIN");
                if target {
                    for sql in ddls {
                        step_ok(core, "alice", &mut a, &mut t, sql);
                    }
                }
                expect(core, &mut a, &mut t, "SET ROLE rb", SWITCHED);
                let out = scenario
                    .iter()
                    .map(|sql| {
                        // 失敗した Tx の Parse・Describe は wire が engine の手前で `25P02` にするため流さない。
                        if t.status() == TransactionStatus::Failed {
                            return "skipped".to_string();
                        }
                        // 拡張クエリの段で流すのは読み書きの文だけ（残りは準備の文）。
                        let staged = ["SELECT", "INSERT", "UPDATE", "DELETE", "EXPLAIN"]
                            .iter()
                            .any(|head| sql.starts_with(head));
                        if !(extended && staged) {
                            return step(core, "alice", &mut a, &mut t, sql);
                        }
                        let prepared = core
                            .parse_sql_prepared_with_declared_in_txn(&a, &t, sql, &[])
                            .map(std::sync::Arc::new);
                        let (cols, v) = crate::sql4040_common::ext_stages(
                            core, "alice", &mut a, &mut t, prepared, sql,
                        );
                        format!("{cols} => {v}")
                    })
                    .collect();
                step_ok(core, "alice", &mut a, &mut t, "ROLLBACK");
                out
            };
            let oracle = observe(false);
            let stacked = observe(true);
            for ((sql, want), got) in scenario.iter().zip(&oracle).zip(&stacked) {
                if closed_object_form(name, sql) {
                    // 閉じた後は Tx が失敗状態になるため、以降は比べない。
                    assert!(
                        got.contains("0A000|"),
                        "{name}: {sql} (extended={extended}): {got}"
                    );
                    break;
                }
                assert_eq!(got, want, "{name}: {sql} (extended={extended})");
            }
            // 剥奪していない世界の読み取りは、実際に行を返す。
            let reads = [
                "SELECT a FROM",
                "SELECT g(1)",
                "SELECT nextval",
                "SELECT path",
                "INSERT INTO d",
                "INSERT INTO tg.w",
            ];
            if *name != "revoked" && reads.iter().any(|head| scenario[0].starts_with(head)) {
                let last = stacked.last().map_or("", String::as_str);
                assert!(last.contains("rows [["), "{name} {scenario:?}: {last}");
            }
            // 剥奪の世界の基準の読み取りは拒否される（剥奪が効かない世界では検査にならない）。
            if *name == "revoked" && i == 0 {
                assert!(oracle[0].starts_with(DENIED), "{oracle:?}");
                assert_eq!(oracle, stacked);
            }
        }
    }
}

/// DDL を積んだ Tx の拡張クエリの Parse は、SCHEMA の USAGE を同じ Tx の内容で確かめる。剥奪を積んだ Tx は `42501`、
/// 積まない対照は成功する。`DROP` との混在（読み取り元が揃わない形）も拒否する。
#[test]
fn parse_after_ddl_checks_the_usage_of_the_same_transaction() {
    let (core, _g) = world("sql4354-parse-usage", false);
    let mut s = session();
    for sql in [
        "GRANT rb TO ra",
        "GRANT USAGE ON SCHEMA s TO rb",
        "CREATE TABLE extra (a TEXT)",
    ] {
        run(&core, "alice", &mut s, sql);
    }
    const REVOKE: &str = "REVOKE USAGE ON SCHEMA s FROM rb";
    let cases: [(&[&str], Result<(), &str>); 3] = [
        (&["CREATE TABLE late (a TEXT)"], Ok(())),
        (&[REVOKE], Err("42501")),
        (&["DROP TABLE extra", REVOKE], Err("42501")),
    ];
    for (ddls, want) in cases {
        let mut t = core.new_session_transaction();
        step_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        for sql in ddls {
            step_ok(&core, "alice", &mut s, &mut t, sql);
        }
        step_ok(&core, "alice", &mut s, &mut t, "SET ROLE rb");
        let got = core
            .parse_sql_prepared_with_declared_in_txn(&s, &t, "SELECT a FROM s.t", &[])
            .map(drop)
            .map_err(|e| e.wire_code().to_string());
        assert_eq!(
            got.as_ref().map(|_| ()).map_err(String::as_str),
            want,
            "{ddls:?}"
        );
        step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    }
}

/// 現在ロールの実在は ID で判定する。改名は通し、同名で作り直したロール・他テナントの同名は通さない。
#[test]
fn a_renamed_role_stays_and_a_recreated_name_is_refused() {
    let (core, _g) = world("sql4354-rename", true);
    let mut admin = session();
    for sql in [
        "GRANT SELECT ON t TO PUBLIC",
        "CREATE ROLE app",
        "GRANT app TO ra",
    ] {
        run(&core, "alice", &mut admin, sql);
    }
    for (i, tenant) in [(1usize, "bob"), (2, "carol")] {
        run(&core, tenant, &mut owner(i), "CREATE ROLE app");
    }
    let cx = ctx("alice");
    let mut s = session();
    run(&core, "alice", &mut s, "SET ROLE app");
    let select = "SELECT a FROM t";
    let observe = |s: &mut SessionState| verdict(&core.execute_sql_in_session(&cx, s, select));

    run(&core, "alice", &mut admin, "ALTER ROLE app RENAME TO app2");
    assert!(observe(&mut s).starts_with("rows"));
    // 空いた名前を別のロールが使っても、本人のまま通る。
    run(&core, "alice", &mut admin, "CREATE ROLE app");
    assert!(observe(&mut s).starts_with("rows"));

    // 本人を削除すると、同じ名前（切り替えたときの `app`）が在っても通らない。
    run(&core, "alice", &mut admin, "DROP ROLE app2");
    assert!(observe(&mut s).starts_with(DENIED));
    run(&core, "alice", &mut admin, "DROP ROLE app");
    assert!(observe(&mut s).starts_with(DENIED));
    run(&core, "alice", &mut admin, "CREATE ROLE app");
    run(&core, "alice", &mut admin, "GRANT app TO ra");
    assert!(observe(&mut s).starts_with(DENIED));

    // 明示 Tx の中の作り直しも同じ。`ROLLBACK` で戻る。
    let mut fresh = session();
    run(&core, "alice", &mut fresh, "SET ROLE app");
    let mut t = core.new_session_transaction();
    for sql in ["BEGIN", "DROP ROLE app", "CREATE ROLE app"] {
        step_ok(&core, "alice", &mut admin, &mut t, sql);
    }
    expect(&core, &mut fresh, &mut t, select, DENIED);
    step_ok(&core, "alice", &mut fresh, &mut t, "ROLLBACK");
    assert!(observe(&mut fresh).starts_with("rows"));
}

/// 削除された現在ロールには、列数や表の有無が分かる誤りを返さない。
#[test]
fn a_dropped_role_learns_nothing_about_the_columns() {
    let (core, _g) = world("sql4354-arity", false);
    let mut admin = session();
    for sql in [
        "GRANT INSERT, SELECT ON t TO PUBLIC",
        "CREATE ROLE app",
        "GRANT app TO ra",
    ] {
        run(&core, "alice", &mut admin, sql);
    }
    let cx = ctx("alice");
    let mut s = session();
    run(&core, "alice", &mut s, "SET ROLE app");
    run(&core, "alice", &mut admin, "DROP ROLE app");
    let code = |e: engine::sql::allowlist::SqlSurfaceError| format!("{}|{e}", e.wire_code());
    let mut answers = Vec::new();
    for sql in [
        "INSERT INTO t VALUES ('a', 'b', 'c', 'd')",
        "INSERT INTO t (a) VALUES ('a', 'b')",
        "INSERT INTO t VALUES ('a')",
        "INSERT INTO nosuch VALUES ('a')",
        "INSERT INTO t SELECT a, a, a, a FROM t",
    ] {
        let simple = verdict(&core.execute_sql_in_session(&cx, &mut s, sql));
        answers.push((sql, "simple", simple));
        let parsed = core.parse_sql_prepared_with_declared_in_session(&s, sql, &[]);
        answers.push((sql, "parse", parsed.map_or_else(code, |_| "ok".to_string())));
        let mut t = core.new_session_transaction();
        step_ok(&core, "alice", &mut admin, &mut t, "BEGIN");
        let in_txn = core.parse_sql_prepared_with_declared_in_txn(&s, &t, sql, &[]);
        answers.push((
            sql,
            "parse in txn",
            in_txn.map_or_else(code, |_| "ok".to_string()),
        ));
        step_ok(&core, "alice", &mut admin, &mut t, "ROLLBACK");
    }
    // 構文だけで決まる `42601`（列名の並びと値の個数の不一致）は、表の内容を見ないので変えない。
    let syntax_only = "INSERT INTO t (a) VALUES ('a', 'b')";
    for (sql, stage, got) in &answers {
        let syntax = *sql == syntax_only && got.starts_with("42601|");
        assert!(got.starts_with(DENIED) || syntax, "{sql} {stage}: {got}");
    }
}

/// 未確定の DDL は他のセッション・他テナントから見えず、他テナントに同名の表・SCHEMA・関数があってもなくても、
/// 切り替えとその後続文の応答は同じ。
#[test]
fn same_named_objects_and_uncommitted_ddl_of_others_do_not_change_the_answers() {
    const FOLLOWERS: &[&str] = &[
        "SELECT a FROM t",
        "SELECT a FROM s.t",
        "SELECT a FROM s.late",
        "SELECT g(1) FROM t",
        "SELECT current_user",
        "SET ROLE rc",
        "SET ROLE nosuch",
        "RESET ROLE",
    ];
    let observe = |others: bool| -> Vec<String> {
        let (core, _g) = world(&format!("sql4354-same-names-{others}"), others);
        let tenants: &[(usize, &str)] = if others {
            &[(0, "alice"), (1, "bob"), (2, "carol")]
        } else {
            &[(0, "alice")]
        };
        for (i, tenant) in tenants {
            let mut o = owner(*i);
            run(&core, tenant, &mut o, "CREATE FUNCTION g(x int) AS x + 1");
            if *i > 0 {
                run(&core, tenant, &mut o, "CREATE TABLE s.late (a TEXT)");
                run(&core, tenant, &mut o, "CREATE ROLE n");
            }
        }
        let mut a = session();
        run(&core, "alice", &mut a, "GRANT rb TO ra");
        let mut out = Vec::new();
        // 種別を混ぜると後続文が閉じる形があるため 3 組に分ける。
        const DDLS: [&[&str]; 3] = [
            &["CREATE TABLE s.late (a TEXT)"],
            &[
                "CREATE TABLE late_new (a TEXT)",
                "GRANT USAGE ON SCHEMA s TO rb",
            ],
            &["CREATE ROLE n", "GRANT n TO ra"],
        ];
        for (ddls, follower) in DDLS
            .iter()
            .flat_map(|d| FOLLOWERS.iter().map(move |f| (d, f)))
        {
            let mut s = session();
            // 関数を呼ぶ後続文のために、確定済みの利用者関数を読み込む。
            core.load_session_udfs(&ctx("alice"), &mut s).expect("udfs");
            let mut t = core.new_session_transaction();
            step_ok(&core, "alice", &mut s, &mut t, "BEGIN");
            for sql in ddls.iter().chain(["SET ROLE rb"].iter()) {
                step_ok(&core, "alice", &mut s, &mut t, sql);
            }
            // 別の接続（自動コミット）は、未確定のロールと付与を見ない。
            let mut outside = session();
            let cx = ctx("alice");
            let unknown =
                verdict(&core.execute_sql_in_session(&cx, &mut outside, "SET ROLE nosuch"));
            let uncommitted =
                verdict(&core.execute_sql_in_session(&cx, &mut outside, "SET ROLE n"));
            assert_eq!(uncommitted.replace("\"n\"", "\"nosuch\""), unknown);
            run(&core, "alice", &mut outside, "SET ROLE rb");
            let schema =
                verdict(&core.execute_sql_in_session(&cx, &mut outside, "SELECT a FROM s.t"));
            assert!(schema.starts_with(DENIED), "{schema}");
            let late =
                verdict(&core.execute_sql_in_session(&cx, &mut outside, "SELECT a FROM s.late"));
            if others {
                let bob = verdict(&core.execute_sql_in_session(
                    &ctx("bob"),
                    &mut owner(1),
                    "SELECT a FROM s.late",
                ));
                assert_eq!(bob, "rows []");
            }
            // 未確定の表そのものも、切り替えていない別の接続からは存在しない（確定済みの表は読める）。
            let mut plain = session();
            let committed =
                verdict(&core.execute_sql_in_session(&cx, &mut plain, "SELECT a FROM s.t"));
            assert!(committed.starts_with("rows [["), "{committed}");
            if let Some(table) = ddls[0]
                .strip_prefix("CREATE TABLE ")
                .and_then(|rest| rest.split(' ').next())
            {
                let sql = format!("SELECT a FROM {table}");
                let unseen = verdict(&core.execute_sql_in_session(&cx, &mut plain, &sql));
                assert!(unseen.starts_with("42P01|"), "{sql}: {unseen}");
            }
            out.push(late);
            let got = step(&core, "alice", &mut s, &mut t, follower);
            // 両方の世界が同じ拒否で一致しても通らないよう、表・関数を読む文は 1 つずつ行を返すことを確かめる。
            let reads: &[&str] = if ddls.len() == 2 && ddls[0].starts_with("CREATE TABLE") {
                &["SELECT a FROM t", "SELECT a FROM s.t", "SELECT g(1) FROM t"]
            } else {
                &["SELECT a FROM t", "SELECT g(1) FROM t"]
            };
            if reads.contains(follower) {
                assert!(got.starts_with("rows [["), "{ddls:?} {follower}: {got}");
            }
            out.push(got);
            step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
        }
        out
    };
    assert_eq!(observe(false), observe(true));
}

/// 解析が失敗する文の権限の判定（`failed_parse_gate`）と実在確認の順番。削除された現在ロールには、表が `PUBLIC` で読めて
/// も、構文の誤り以外はどの入口でも固定の `42501` を返し、列・表・関数の有無を返さない。
#[test]
fn a_dropped_role_gets_no_parse_errors_from_any_entry() {
    let (core, _g) = world("sql4354-failed-parse", false);
    let mut admin = session();
    for sql in [
        "GRANT INSERT, SELECT, UPDATE ON t TO PUBLIC",
        "CREATE ROLE app",
        "GRANT app TO ra",
    ] {
        run(&core, "alice", &mut admin, sql);
    }
    let cx = ctx("alice");
    let mut s = session();
    run(&core, "alice", &mut s, "SET ROLE app");
    // 対照: ロールがある間は、同じ文がそれぞれの解析の誤りを返す（下準備が全部を拒否していないこと）。
    for (sql, want) in [
        ("SELECT nosuch FROM t", "42703|"),
        ("SELECT a FROM nosuch", "42P01|"),
        ("SELECT nosuch(a) FROM t", "42883|"),
        ("SELECT a FROM t WHERE a = 1 + 'x'", "42883|"),
        ("UPDATE t SET nosuch = 'x' WHERE a = 'y'", "42703|"),
        ("EXPLAIN SELECT nosuch FROM t", "42703|"),
    ] {
        let got = verdict(&core.execute_sql_in_session(&cx, &mut s, sql));
        assert!(got.starts_with(want), "{sql}: {got}");
    }
    for sql in [
        "COPY t (nosuch) TO STDOUT",
        "COPY (SELECT nosuch FROM t) TO STDOUT",
    ] {
        let got = core.begin_copy(&cx, &s, sql).map(drop);
        assert_eq!(got.map_err(|e| e.wire_code()), Err("42703"), "{sql}");
    }
    run(&core, "alice", &mut admin, "DROP ROLE app");
    let code = |e: engine::sql::allowlist::SqlSurfaceError| format!("{}|{e}", e.wire_code());
    let ok = |_| "ok".to_string();
    let mut answers = Vec::new();
    for sql in [
        "SELECT nosuch FROM t",
        "SELECT a FROM nosuch",
        "SELECT nosuch(a) FROM t",
        "SELECT a FROM t WHERE a = 1 + 'x'",
        "SELECT a FROM s.nosuch",
        "UPDATE t SET nosuch = 'x' WHERE a = 'y'",
        "EXPLAIN SELECT nosuch FROM t",
        "COPY t (nosuch) TO STDOUT",
        "COPY (SELECT nosuch FROM t) TO STDOUT",
    ] {
        let copy = sql.starts_with("COPY");
        if copy {
            let got = core.begin_copy(&cx, &s, sql);
            answers.push((sql, "copy", got.map(drop).map_or_else(code, ok)));
        } else {
            let got = verdict(&core.execute_sql_in_session(&cx, &mut s, sql));
            answers.push((sql, "simple", got));
            let parsed = core.parse_sql(sql);
            if let Ok(parsed) = parsed {
                let got = core.execute_parsed_in_session(&cx, &mut s, &parsed);
                answers.push((sql, "parsed", verdict(&got)));
            }
            let got = core.parse_sql_prepared_with_declared_in_session(&s, sql, &[]);
            answers.push((sql, "parse", got.map(drop).map_or_else(code, ok)));
        }
        for ddl in [false, true] {
            let mut t = core.new_session_transaction();
            step_ok(&core, "alice", &mut admin, &mut t, "BEGIN");
            if ddl {
                step_ok(
                    &core,
                    "alice",
                    &mut admin,
                    &mut t,
                    "CREATE TABLE late (a TEXT)",
                );
            }
            if copy {
                let got = core.begin_copy_in_txn(&cx, &s, &mut t, sql);
                answers.push((sql, "copy in txn", got.map(drop).map_or_else(code, ok)));
            } else {
                let got = core.parse_sql_prepared_with_declared_in_txn(&s, &t, sql, &[]);
                answers.push((sql, "parse in txn", got.map(drop).map_or_else(code, ok)));
                let got = core.execute_sql_in_txn(&cx, &mut s, &mut t, sql);
                answers.push((sql, "simple in txn", verdict(&got)));
            }
            // `ROLLBACK` は開始した `admin` で行う（`s` で行うとセッションの状態が開始時点の `admin` の値に戻る）。
            step_ok(&core, "alice", &mut admin, &mut t, "ROLLBACK");
        }
    }
    let leaked: Vec<_> = answers
        .iter()
        .filter(|(_, _, got)| !got.starts_with(DENIED) && !got.starts_with("42601|"))
        .collect();
    assert!(leaked.is_empty(), "{leaked:#?}");
}

/// Tx の中の `SET ROLE` の後に解析が失敗する文は、切り替えた後のロールと同じ Tx の付与・剥奪で判定する。
#[test]
fn a_failed_parse_after_a_switch_in_a_transaction_is_judged_for_the_new_role() {
    let (core, _g) = world("sql4354-failed-parse-switch", false);
    let mut admin = session();
    run(&core, "alice", &mut admin, "GRANT rb TO ra");
    run(&core, "alice", &mut admin, "GRANT SELECT ON t TO ra");
    // 下準備は `rb` に `t` の権限を与えるので、持たない状態から始める。
    run(
        &core,
        "alice",
        &mut admin,
        "REVOKE SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON t FROM rb",
    );
    // `(Tx に積む DDL, 切り替えた後のロールが t を読めるか)`。
    let cases: [(&[&str], bool); 4] = [
        (&["CREATE TABLE late (a TEXT)"], false),
        (&["GRANT SELECT ON t TO rb"], true),
        (
            &["CREATE TABLE late (a TEXT)", "GRANT SELECT ON t TO rb"],
            true,
        ),
        (
            &["GRANT SELECT ON t TO rb", "REVOKE SELECT ON t FROM rb"],
            false,
        ),
    ];
    let sql = "SELECT nosuch FROM t";
    let cx = ctx("alice");
    let mut failures = Vec::new();
    for (ddls, readable) in cases {
        for stage in ["simple", "parse"] {
            let mut s = session();
            let mut t = core.new_session_transaction();
            step_ok(&core, "alice", &mut s, &mut t, "BEGIN");
            for ddl in ddls {
                step_ok(&core, "alice", &mut s, &mut t, ddl);
            }
            expect(&core, &mut s, &mut t, "SET ROLE rb", SWITCHED);
            let got = if stage == "simple" {
                verdict(&core.execute_sql_in_txn(&cx, &mut s, &mut t, sql))
            } else {
                // Parse が通る形は、Describe・Bind・Execute まで流した応答を見る。
                let prepared = core
                    .parse_sql_prepared_with_declared_in_txn(&s, &t, sql, &[])
                    .map(std::sync::Arc::new);
                crate::sql4040_common::ext_stages(&core, "alice", &mut s, &mut t, prepared, sql).1
            };
            let want = if readable { "42703|" } else { DENIED };
            if !got.starts_with(want) {
                failures.push(format!("{ddls:?} {stage}: want {want} got {got}"));
            }
            step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
        }
        // 拡張クエリの Parse そのものが失敗する形（無い表との結合）。段は `PARSE_FAILED` で固定する。
        let join = "SELECT t.a FROM t JOIN nosuch ON t.a = nosuch.a";
        let mut s = session();
        let mut t = core.new_session_transaction();
        step_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        for ddl in ddls {
            step_ok(&core, "alice", &mut s, &mut t, ddl);
        }
        expect(&core, &mut s, &mut t, "SET ROLE rb", SWITCHED);
        let prepared = core
            .parse_sql_prepared_with_declared_in_txn(&s, &t, join, &[])
            .map(std::sync::Arc::new);
        let (stage, got) =
            crate::sql4040_common::ext_stages(&core, "alice", &mut s, &mut t, prepared, join);
        let want = if readable { "42P01|" } else { DENIED };
        if stage != crate::sql4040_common::PARSE_FAILED || !got.starts_with(want) {
            failures.push(format!("{ddls:?} join: want {want} got {stage} {got}"));
        }
        step_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
