//! DDL 済みの Tx の `EXPLAIN [ANALYZE]` の残形（結合形 DML・`MERGE`・CTE 経路・VERBOSE）の束縛ロールの結果表（SQL-80・SQL-76 の
//! ポインタ、Issue #4049。設計記録: `docs/design/explicit-transaction.md` の「#4049 の実装記録」。手本は `sql4047_roles.rs`・
//! `sql3743_roles.rs`）。
//!
//! DDL は常に所有者（運用者権限つきの束縛ロール）のセッションで同じ `SessionTransaction` に積み、後続の `EXPLAIN` だけを
//! 各主体のセッションで流す。DDL 段の成功を assert してから主体の文を流す。比べる世界は 3 つ。
//! (a) DDL を積んだ Tx、(b) DDL を確定させた世界の DDL を積まない Tx、(c) 同じ世界の autocommit。入口は簡易クエリと拡張クエリ
//! （段ごと）。ANALYZE は書き込むので、セルごとに世界を作り直す。

use engine::sql::mode::SessionState;

use crate::sql4049_common::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Who {
    /// 運用者権限つきの未束縛セッション（基準）。
    Operator,
    /// 運用者権限つきの束縛ロール（所有者。DDL を積む主体）。
    RoleDdl,
    /// 初期ロールの全権限（DDL 権限なし）。
    Bootstrap,
    /// 初期ロールの全権限＋運用者権限。
    BootstrapDdl,
    /// ACL の対象 `rb`。
    Acl(Grant),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Grant {
    /// `t`・`u` に SELECT のみ。
    Read,
    /// `t` に SELECT・UPDATE・DELETE・INSERT、`u` に SELECT。
    Write,
    /// 何も付与しない。
    Nothing,
    /// 付与して確定済みの `REVOKE` で取り消した後。
    Revoked,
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
        Who::BootstrapDdl => {
            s.bind_role_ids(1, 1);
            s.grant_bootstrap_all_privileges();
            s.allow_ddl();
        }
        Who::Acl(_) => s.bind_role_ids(2, 2),
    }
    s
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// DDL を積んだ Tx。
    DdlTx,
    /// DDL を確定させた世界の DDL を積まない Tx。
    CommittedTx,
    /// 同じ世界の autocommit。
    Autocommit,
}

fn world_for(label: &str, who: Who, mode: Mode, others: bool, extra: Option<&str>) -> World {
    let w = world(label);
    seed(&w, mode != Mode::DdlTx, others);
    let mut op = operator("alice");
    if let Some(q) = extra.filter(|_| mode != Mode::DdlTx) {
        auto(&w, "alice", &mut op, q);
    }
    if others {
        // bob だけが SCHEMA `s` とその表 `s.t` を持つ（alice からは存在しないものに見えなければならない）。
        let mut b = operator("bob");
        auto(&w, "bob", &mut b, "CREATE SCHEMA s");
        auto(
            &w,
            "bob",
            &mut b,
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY)",
        );
    }
    auto(&w, "alice", &mut op, "CREATE ROLE ra");
    auto(&w, "alice", &mut op, "CREATE ROLE rb");
    let mut own = principal(Who::RoleDdl);
    let grants: &[&str] = match who {
        Who::Acl(Grant::Read) => &["GRANT SELECT ON t TO rb", "GRANT SELECT ON u TO rb"],
        Who::Acl(Grant::Write) => &[
            "GRANT SELECT, UPDATE, DELETE, INSERT ON t TO rb",
            "GRANT SELECT ON u TO rb",
        ],
        Who::Acl(Grant::Revoked) => &[
            "GRANT SELECT ON t TO rb",
            "GRANT SELECT ON u TO rb",
            "REVOKE SELECT ON t FROM rb",
            "REVOKE SELECT ON u FROM rb",
        ],
        _ => &[],
    };
    for q in grants {
        auto(&w, "alice", &mut own, q);
    }
    w
}

/// 簡易クエリ（`ext` が偽）または拡張クエリ（段ごと）の 1 セル。Tx の状態を含む。
fn cell(who: Who, mode: Mode, ext: bool, sql: &str, tag: &str) -> String {
    cell_with(who, mode, ext, sql, tag, false, None)
}

/// `others` が真なら bob の SCHEMA・表を足す。`extra` は所有者が足す DDL（DDL を積む世界では同じ Tx、他は確定済み）。
fn cell_with(
    who: Who,
    mode: Mode,
    ext: bool,
    sql: &str,
    tag: &str,
    others: bool,
    extra: Option<&str>,
) -> String {
    let w = world_for(
        &format!("s4049ro-{tag}-{who:?}-{mode:?}-{ext}"),
        who,
        mode,
        others,
        extra,
    );
    let mut own = principal(Who::RoleDdl);
    let mut subject = principal(who);
    if mode == Mode::Autocommit {
        assert!(!ext, "extended query is always in a Tx here");
        let r = w
            .core
            .execute_sql_in_session(&ctx("alice"), &mut subject, sql);
        return crate::sql4048_common::norm(shown(&r));
    }
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut own, &mut t, "BEGIN");
    if mode == Mode::DdlTx {
        let r = run(&w.core, "alice", &mut own, &mut t, DDL);
        assert!(r.is_ok(), "DDL stage: {}", shown(&r));
        if let Some(q) = extra {
            let r = run(&w.core, "alice", &mut own, &mut t, q);
            assert!(r.is_ok(), "extra DDL stage: {}", shown(&r));
        }
    }
    let out = if ext {
        let p = parse(&w, &subject, &t, sql);
        format!("{:?}", stages(&w, "alice", &mut subject, &mut t, &p, &[]))
    } else {
        let r = run(&w.core, "alice", &mut subject, &mut t, sql);
        format!(
            "{} [{:?}]",
            crate::sql4048_common::norm(shown(&r)),
            t.status()
        )
    };
    let _ = run(&w.core, "alice", &mut own, &mut t, "ROLLBACK");
    out
}

const SQLS: [(&str, &str); 6] = [
    (
        "update-from",
        "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) UPDATE t SET extra = u.body FROM u WHERE t.id = u.id RETURNING t.id",
    ),
    ("delete-using", "EXPLAIN DELETE FROM t USING u WHERE t.id = u.id"),
    (
        "merge",
        "EXPLAIN MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body",
    ),
    (
        "cte-join",
        "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) WITH c AS (SELECT id, extra FROM t) SELECT c.id, u.body FROM c JOIN u ON c.id = u.id",
    ),
    ("verbose", "EXPLAIN (VERBOSE) SELECT * FROM t"),
    ("missing-col", "EXPLAIN SELECT nosuch FROM t"),
];

const A_DDL: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";
const DENIED: &str = "42501: permission denied for relation";

/// 末尾の ` [<Tx の状態>]` を除く。
fn strip(s: &str) -> String {
    match s.rsplit_once(" [") {
        Some((a, b)) if b.ends_with(']') => a.to_string(),
        _ => s.to_string(),
    }
}

/// 3 世界の簡易クエリを返す: `(DDL を積んだ Tx, DDL を確定させた世界の Tx, autocommit)`。
fn simple3(who: Who, n: &str, sql: &str) -> (String, String, String) {
    (
        cell(who, Mode::DdlTx, false, sql, n),
        cell(who, Mode::CommittedTx, false, sql, n),
        cell(who, Mode::Autocommit, false, sql, n),
    )
}

/// 運用者・束縛ロール（所有者）・初期ロールの全権限は、簡易・拡張とも 3 世界で判定順・SQLSTATE・結果まで一致する。
#[test]
fn owner_like_principals_match_committed_and_autocommit_worlds() {
    for who in [
        Who::Operator,
        Who::RoleDdl,
        Who::Bootstrap,
        Who::BootstrapDdl,
    ] {
        for (n, sql) in SQLS {
            let (a, b, c) = simple3(who, n, sql);
            assert_eq!(a, b, "{who:?} {n}: DDL Tx vs committed-DDL Tx");
            assert_eq!(strip(&a), c, "{who:?} {n}: DDL Tx vs autocommit");
            let ea = cell(who, Mode::DdlTx, true, sql, n);
            let eb = cell(who, Mode::CommittedTx, true, sql, n);
            assert_eq!(ea, eb, "{who:?} {n}: extended");
            if n == "missing-col" {
                // 存在しない列は、判定順で権限より後（所有者相当には権限の拒否が無い）の `42703`。
                assert_eq!(a, "42703: column does not exist: nosuch [Failed]");
                assert!(
                    ea.contains("execute: \"42703: column does not exist: nosuch [Failed]\""),
                    "{ea}"
                );
            } else {
                assert!(a.starts_with("EXPLAIN ["), "{who:?} {n}: {a}");
            }
        }
    }
}

/// ACL の主体の簡易クエリは 3 世界で一致し、拡張クエリは DDL 済みの Tx で Parse の段の固定文言 `0A000`（基準より広く通らない。
/// 権限の拒否になる形は基準と同じ `42501`）。存在しない列も、DDL 済みの Tx では権限の照会前に `0A000` で止まり列名を返さない。
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#3818 の実装記録」
#[test]
fn acl_principals_simple_matches_and_extended_stays_fail_closed() {
    for grant in [Grant::Read, Grant::Write] {
        let who = Who::Acl(grant);
        for (n, sql) in SQLS {
            let (a, b, c) = simple3(who, n, sql);
            assert_eq!(a, b, "{who:?} {n}");
            assert_eq!(strip(&a), c, "{who:?} {n}");
            let denied =
                grant == Grant::Read && ["update-from", "delete-using", "merge"].contains(&n);
            if denied {
                assert_eq!(strip(&a), DENIED, "{who:?} {n}");
            } else if n == "missing-col" {
                assert_eq!(
                    strip(&a),
                    "42703: column does not exist: nosuch",
                    "{who:?} {n}"
                );
            } else {
                assert!(a.starts_with("EXPLAIN ["), "{who:?} {n}: {a}");
            }
            let ea = cell(who, Mode::DdlTx, true, sql, n);
            let eb = cell(who, Mode::CommittedTx, true, sql, n);
            if denied {
                // 権限の拒否は DDL の有無によらず同じ段・同じ文言。
                assert_eq!(ea, eb, "{who:?} {n}: extended denial");
                assert!(ea.contains(DENIED), "{ea}");
            } else {
                assert_eq!(
                    ea,
                    format!(
                        "Stages {{ parse: \"{A_DDL}\", describe_s: \"-\", refresh: \"-\", bind: \"-\", describe_p: \"-\", execute: \"-\" }}"
                    ),
                    "{who:?} {n}"
                );
                // 基準（DDL を積まない Tx）は簡易クエリの結果に一致する（広く通らず、狭くもない）。
                assert!(
                    eb.contains(&format!("execute: \"{}", strip(&a)))
                        || eb.contains(&format!(
                            "execute: \"{}",
                            a.split(" [").next().unwrap_or("")
                        )),
                    "{who:?} {n}: {eb}"
                );
            }
        }
    }
}

/// 権限の無い主体（付与なし・REVOKE 済み）は、どの形・どの世界・どの入口でも同じ `42501`。表・列の有無で結果が変わらない
/// （存在しない列を含む文も権限の拒否が先）。
#[test]
fn unprivileged_principals_get_the_same_denial_in_every_world() {
    for grant in [Grant::Nothing, Grant::Revoked] {
        let who = Who::Acl(grant);
        for (n, sql) in SQLS {
            let (a, b, c) = simple3(who, n, sql);
            assert_eq!(a, format!("{DENIED} [Failed]"), "{who:?} {n}");
            assert_eq!(b, a, "{who:?} {n}");
            assert_eq!(c, strip(&a), "{who:?} {n}");
            let ea = cell(who, Mode::DdlTx, true, sql, n);
            let eb = cell(who, Mode::CommittedTx, true, sql, n);
            assert_eq!(ea, eb, "{who:?} {n}: extended");
            assert!(ea.contains(DENIED), "{who:?} {n}: {ea}");
        }
    }
}

/// 権限の無い主体への、表・SCHEMA の有無の見せ方。基準（autocommit・確定済みカタログの Tx）は、存在する表に `42501`、存在しない表に
/// `42P01` を返す（PG と同じ）。DDL 済みの Tx は、存在する表・存在しない表・他テナントだけが持つ SCHEMA 修飾の表で基準と同じ結果を
/// 返し、他テナントの名前・値が文言に入らない。同じ Tx で所有者が作った表だけは、基準（`42501`）と違い、存在しない表と同じ
/// `42P01`（存在を見せない安全側の差。ACL の照会が要る形の意図的な拒否）として固定する。
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#4155 の整理記録」
#[test]
fn existence_is_not_disclosed_beyond_the_committed_baseline() {
    let extra = "CREATE TABLE v (id BIGINT PRIMARY KEY, body TEXT)";
    let probes: [(&str, &str); 5] = [
        (
            "existing",
            "EXPLAIN DELETE FROM t USING u WHERE t.id = u.id",
        ),
        (
            "missing",
            "EXPLAIN DELETE FROM t USING nope WHERE t.id = nope.id",
        ),
        (
            "created-in-tx",
            "EXPLAIN DELETE FROM t USING v WHERE t.id = v.id",
        ),
        ("other-tenant-schema", "EXPLAIN SELECT id FROM s.t"),
        ("absent-schema", "EXPLAIN SELECT id FROM zz.t"),
    ];
    for who in [Who::Acl(Grant::Nothing), Who::Acl(Grant::Revoked)] {
        let mut out = Vec::new();
        for (n, sql) in probes {
            let cells = [Mode::DdlTx, Mode::CommittedTx, Mode::Autocommit]
                .map(|m| cell_with(who, m, false, sql, n, true, Some(extra)));
            assert_eq!(
                strip(&cells[1]),
                cells[2],
                "{who:?} {n}: baseline Tx vs autocommit"
            );
            if n == "created-in-tx" {
                assert_eq!(
                    cells[0], "42P01: undefined table: v [Failed]",
                    "{who:?} {n}"
                );
                assert_eq!(cells[1], format!("{DENIED} [Failed]"), "{who:?} {n}");
            } else {
                assert_eq!(
                    cells[0], cells[1],
                    "{who:?} {n}: DDL Tx vs committed-DDL Tx"
                );
            }
            for needle in ["bob", "carol"] {
                assert!(!cells[0].contains(needle), "{who:?} {n}: {}", cells[0]);
            }
            // 拡張クエリも、DDL を積んだ Tx と基準で同じ段・同じ文言（ACL の主体は権限の拒否が先）。
            let ext = [Mode::DdlTx, Mode::CommittedTx]
                .map(|m| cell_with(who, m, true, sql, n, true, Some(extra)));
            if n != "created-in-tx" {
                assert_eq!(ext[0], ext[1], "{who:?} {n}: extended");
            }
            out.push((n, cells[0].clone()));
        }
        // 他テナントだけが持つ SCHEMA 修飾の表は、誰も持たない表と同じ SQLSTATE（存在しないものに見える）。
        let code = |n: &str| out.iter().find(|x| x.0 == n).map(|x| x.1[..5].to_string());
        assert_eq!(
            out.iter()
                .find(|x| x.0 == "other-tenant-schema")
                .map(|x| x.1.replace(": s ", ": zz ")),
            out.iter()
                .find(|x| x.0 == "absent-schema")
                .map(|x| x.1.clone()),
            "{who:?}"
        );
        assert_eq!(code("existing"), Some("42501".to_string()), "{who:?}");
    }
}
