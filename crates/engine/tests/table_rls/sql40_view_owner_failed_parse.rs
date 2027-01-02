//! ビューを読む・ビューへ書く文の解析が失敗したときの、ビューの所有者の権限（SQL-40・RLS-12 のポインタ。Issue #4693・#4532。
//! 設計は `docs/design/privilege-check-paths.md` の「ビューの本文の権限」節）。
//!
//! - 失敗する文の応答は、所有者が本文の表に権限を 1 つも持たなければ、成功する文と同じ固定の `42501` になる
//! - 判定する時点は、成功する文と同じ
//! - 解析・束縛の失敗は、そこで展開した本文の全部で判定する
//! - `SET ROLE` の後は切り替え先のロールと同じ Tx の所有者・権限で判定し、切り替え先が削除された後は常に拒否する
//! - 本文の表の SCHEMA への `USAGE` は、ビューを使う人に求めない
//!
//! ロールは [`World`] のもので、`cols` がビュー `v_plain` の所有者になる。

use std::sync::Arc;

use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;

use crate::sql40_read_target_collection::{ctx, prepared, World, COLS, OWNER, READER};
use crate::sql40_view_owner_privileges::world;

const DENIED: &str = "42501|permission denied for relation";

/// 成否か、SQLSTATE と文言。
fn outcome<T>(r: Result<T, SqlSurfaceError>) -> String {
    r.map_or_else(|e| format!("{}|{e}", e.wire_code()), |_| "ok".to_string())
}

/// 明示 Tx の簡易クエリ・明示 Tx の拡張クエリ・自動コミットの簡易クエリの応答。Tx は取り消す。自動コミットは、解析が失敗する
/// 文（`commit`）だけに使う。
fn respond(w: &World, role: u64, sql: &str, commit: bool) -> Vec<String> {
    let literal = sql.replace("$1", "'x'");
    // `DO` の本体は、実行するまで解析しない。
    let parse_only = sql.contains("$1") && !sql.starts_with("DO");
    let mut out = Vec::new();
    for extended in [false, true] {
        let mut s = w.session(role);
        let mut t = w.core.new_session_transaction();
        let begin = w.core.execute_sql_in_txn(&ctx(), &mut s, &mut t, "BEGIN");
        assert_eq!(outcome(begin), "ok");
        out.push(if extended && parse_only {
            outcome(
                w.core
                    .parse_sql_prepared_with_declared_in_txn(&s, &t, sql, &[]),
            )
        } else if literal.starts_with("COPY") {
            outcome(w.core.begin_copy_in_txn(&ctx(), &s, &mut t, &literal))
        } else if extended {
            outcome(prepared(&w.core, &mut s, &mut t, &literal))
        } else {
            outcome(w.core.execute_sql_in_txn(&ctx(), &mut s, &mut t, &literal))
        });
        let _ = w
            .core
            .execute_sql_in_txn(&ctx(), &mut s, &mut t, "ROLLBACK");
    }
    if commit {
        let mut s = w.session(role);
        out.push(if literal.starts_with("COPY") {
            outcome(w.core.begin_copy(&ctx(), &s, &literal))
        } else {
            outcome(w.core.execute_sql_in_session(&ctx(), &mut s, &literal))
        });
    }
    out
}

/// ビュー `{v}` を使う文。`{c}` は列、`{o}` は比較。
const FORMS: [&str; 18] = [
    "SELECT id FROM {v} WHERE {c} {o}",
    "SELECT count(*) FROM {v} WHERE {c} {o}",
    "SELECT id FROM {v} WHERE {c} {o} FOR UPDATE",
    "SELECT v FROM mine WHERE v IN (SELECT id FROM {v} WHERE {c} {o})",
    "SELECT v FROM mine WHERE EXISTS (SELECT 1 FROM {v} AS x WHERE x.{c} {o})",
    "SELECT a.id FROM {v} AS a JOIN mine AS b ON a.id = b.v WHERE a.{c} {o}",
    "SELECT d.id FROM (SELECT id FROM {v} WHERE {c} {o}) AS d",
    "WITH c AS (SELECT id FROM {v} WHERE {c} {o}) SELECT id FROM c",
    "SELECT v FROM mine UNION SELECT id FROM {v} WHERE {c} {o}",
    "EXPLAIN SELECT id FROM {v} WHERE {c} {o}",
    "DECLARE k CURSOR FOR SELECT id FROM {v} WHERE {c} {o}",
    "COPY (SELECT id FROM {v} WHERE {c} {o}) TO STDOUT",
    "INSERT INTO sink (v) SELECT id FROM {v} WHERE {c} {o}",
    "DELETE FROM mine WHERE v IN (SELECT id FROM {v} WHERE {c} {o})",
    "MERGE INTO mine USING (SELECT id FROM {v} WHERE {c} {o}) AS q ON mine.v = q.id WHEN MATCHED THEN DELETE",
    "UPDATE {v} SET n = 1 WHERE {c} {o}",
    "DELETE FROM {v} WHERE {c} {o}",
    "DO $q$ BEGIN PERFORM id FROM {v} WHERE {c} {o}; END $q$",
];

/// 受理される比較と、列・型のために失敗する比較。
const GOOD: (&str, &str) = ("n", "= 5");
const BAD: [(&str, &str); 5] = [
    ("nosuch", "= 1"),
    ("nosuch", "LIKE 'x'"),
    ("n", "LIKE 'x'"),
    ("n", "LIKE $1"),
    ("nosuch", "= $1"),
];

fn fill(form: &str, view: &str, (column, op): (&str, &str)) -> String {
    form.replace("{v}", view)
        .replace("{c}", column)
        .replace("{o}", op)
}

/// `v_plain`（本文は `closed`）と、それを読む `v_deep`、単純でない `v_top`。利用者はビューの権限だけを持つ。
fn views(label: &str) -> World {
    let w = world(label);
    for sql in [
        "CREATE VIEW v_deep AS SELECT id, s, n FROM v_plain",
        "CREATE VIEW v_top AS SELECT id, s, n FROM v_plain LIMIT 5",
    ] {
        w.owner(sql);
    }
    for view in ["v_plain", "v_deep", "v_top"] {
        for role in ["reader", "cols"] {
            w.owner(&format!(
                "GRANT SELECT, INSERT, UPDATE, DELETE ON {view} TO {role}"
            ));
        }
    }
    w
}

/// 解析が失敗する文も、所有者が本文の表に権限を 1 つも持たなければ、成功する文と同じ応答になる。1 つでも持てば、元の誤りのまま。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn failed_statements_are_denied_like_successful_ones() {
    let w = views("sql40-vown-failed-parse");
    let rows = || w.run(OWNER, "SELECT id, n FROM closed ORDER BY id");
    let was = rows();
    // (文, 実行者, 失敗する形か) ごとの応答。
    let all = |role: u64| {
        let mut out = Vec::new();
        for form in FORMS {
            for view in ["v_plain", "v_deep", "v_top"] {
                out.push((fill(form, view, GOOD), false));
                out.extend(BAD.map(|b| (fill(form, view, b), true)));
            }
        }
        out.into_iter()
            .map(|(sql, bad)| {
                let got = respond(&w, role, &sql, bad);
                (sql, bad, got)
            })
            .collect::<Vec<_>>()
    };
    let roles = [READER, COLS, OWNER];
    let free = roles.map(all);
    let owners = free[2].clone();
    w.owner("ALTER VIEW v_plain OWNER TO cols");
    // `v_deep`・`v_top` の所有者は、`v_plain` への権限を持つ（所有者を変えると、前の所有者の分は移るので、後で与える）。
    w.owner("GRANT SELECT, INSERT, UPDATE, DELETE ON v_plain TO own");
    let mut wrong = Vec::new();
    let (mut denied, mut kept) = (0, 0);
    let mut compare = |when: &str, holds: bool, reads: bool| {
        for (role, free) in roles.into_iter().zip(&free) {
            for (((sql, bad, was), (_, _, now)), (_, _, own)) in
                free.iter().zip(all(role)).zip(&owners)
            {
                // `COPY` は、単純なビューでは利用者にも表の `SELECT` を求める。`cols` は「全部」のときだけ表を読める。
                let was = if role == COLS && sql.starts_with("COPY") && reads {
                    own
                } else {
                    was
                };
                for (route, (was, now)) in was.iter().zip(&now).enumerate() {
                    // 利用者は、所有者が権限を 1 つも持たなければ、元の誤りによらず拒否される。元の誤りのままでよいのは、
                    // 所有者が何か 1 つを持つときと、本文の表を自分で読める表の所有者だけで、そのときも、解析の後に
                    // 失敗する文は、成功する文と同じ判定で先に拒否される。
                    let keeps = was != "ok" && (holds || role == OWNER);
                    let right = if reads {
                        now == was
                    } else {
                        now == DENIED || keeps && now == was
                    };
                    denied += usize::from(*bad && now == DENIED);
                    kept += usize::from(*bad && !reads && now != DENIED);
                    if !right {
                        wrong.push(format!("{when}: {role} {route} {sql}: {now}, was {was}"));
                    }
                }
            }
        }
    };
    compare("nothing", false, false);
    w.owner("GRANT INSERT ON closed TO cols");
    compare("INSERT only", true, false);
    w.owner("REVOKE ALL ON closed FROM cols");
    w.owner("GRANT SELECT, INSERT, UPDATE, DELETE ON closed TO cols");
    compare("all", true, true);
    assert!(
        wrong.is_empty(),
        "{} {:#?}",
        wrong.len(),
        &wrong[..wrong.len().min(40)]
    );
    assert!(denied > 1000 && kept > 1000, "{denied} {kept}");
    assert_eq!(rows(), was);
}

/// 所有者が列単位の付与だけを持つときも、失敗する文は元の誤りのまま。その列だけを読む文は成功する。
#[test]
fn a_column_grant_of_the_owner_keeps_the_original_errors() {
    let w = views("sql40-vown-failed-parse-column");
    w.owner("CREATE VIEW v_id AS SELECT id FROM closed");
    w.owner("GRANT SELECT ON v_id TO reader");
    let bad = "SELECT id FROM v_id WHERE nosuch = 1";
    let before = respond(&w, READER, bad, true);
    w.owner("ALTER VIEW v_id OWNER TO cols");
    assert!(respond(&w, READER, bad, true).iter().all(|r| r == DENIED));
    w.owner("GRANT SELECT (id) ON closed TO cols");
    assert_eq!(respond(&w, READER, bad, true), before);
    assert!(
        before.iter().all(|r| r != DENIED && r != "ok"),
        "{before:?}"
    );
    let good = respond(&w, READER, "SELECT id FROM v_id", false);
    assert!(good.iter().all(|r| r == "ok"), "{good:?}");
}

/// 所有者の権限を変える文と、所有者を変える文の（満たす側, 満たさない側）。
const TOGGLES: [[&str; 2]; 2] = [
    [
        "GRANT SELECT, UPDATE ON closed TO cols",
        "REVOKE ALL ON closed FROM cols",
    ],
    [
        "ALTER VIEW v_plain OWNER TO own",
        "ALTER VIEW v_plain OWNER TO cols",
    ],
];

/// 明示 Tx の失敗する文は、所有者の権限を、成功する文と同じ時点で判定する（`BEGIN` の時点と最新の組み合わせの全部）。
#[test]
fn failed_statements_use_the_same_points_as_successful_ones() {
    let simple = [
        (
            "SELECT id FROM v_plain WHERE n = 5",
            "SELECT id FROM v_plain WHERE n LIKE 'x'",
            [true, false],
        ),
        (
            "EXPLAIN SELECT id FROM v_plain WHERE n = 5",
            "EXPLAIN SELECT id FROM v_plain WHERE nosuch LIKE 'x'",
            [false, true],
        ),
        (
            "UPDATE v_plain SET n = 7 WHERE id = 1",
            "UPDATE v_plain SET nosuch = 7 WHERE id = 1",
            [true, true],
        ),
        (
            "INSERT INTO sink (v) SELECT id FROM v_plain WHERE n = 5",
            "INSERT INTO sink (v) SELECT id FROM v_plain WHERE n LIKE 'x'",
            [true, true],
        ),
    ];
    let extended = [
        "SELECT id FROM v_plain WHERE n = $1",
        "UPDATE v_plain SET n = $1 WHERE id = 1",
    ];
    let mut wrong = Vec::new();
    let mut reported = 0;
    for (i, [allow, deny]) in TOGGLES.into_iter().enumerate() {
        let w = views(&format!("sql40-vown-failed-points-{i}"));
        w.owner("ALTER VIEW v_plain OWNER TO cols");
        for (at_begin, latest) in [(true, true), (true, false), (false, true), (false, false)] {
            let set = |on: bool| w.owner(if on { allow } else { deny });
            let begin = |s: &mut SessionState| {
                let mut t = w.core.new_session_transaction();
                let r = w.core.execute_sql_in_txn(&ctx(), s, &mut t, "BEGIN");
                assert_eq!(outcome(r), "ok");
                if at_begin != latest {
                    set(latest);
                }
                t
            };
            let at = format!("{allow} begin={at_begin} latest={latest}");
            for (good, bad, [sees_begin, sees_latest]) in simple {
                let run = |sql: &str| {
                    set(at_begin);
                    let mut s = w.session(READER);
                    let mut t = begin(&mut s);
                    let got = outcome(w.core.execute_sql_in_txn(&ctx(), &mut s, &mut t, sql));
                    let _ = w
                        .core
                        .execute_sql_in_txn(&ctx(), &mut s, &mut t, "ROLLBACK");
                    got
                };
                let allowed = (at_begin || !sees_begin) && (latest || !sees_latest);
                let (ok, failed) = (run(good), run(bad));
                if ok != if allowed { "ok" } else { DENIED } {
                    wrong.push(format!("{at} {good}: {ok}"));
                }
                if (failed == DENIED) == allowed || failed == "ok" {
                    wrong.push(format!("{at} {bad}: {failed}"));
                }
                reported += usize::from(allowed);
            }
            for sql in extended {
                let run = |value: &str| {
                    set(true);
                    let mut s = w.session(READER);
                    let p = w
                        .core
                        .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
                        .expect("parse");
                    let p = Arc::new(p);
                    set(at_begin);
                    let t = begin(&mut s);
                    let values = [Some(value.as_bytes().to_vec())];
                    [
                        outcome(w.core.refresh_prepared_in_txn(&s, &t, &p)),
                        outcome(w.core.describe_prepared_in_txn(&s, &t, &p)),
                        outcome(w.core.bind_prepared_in_txn(&s, &t, &p, &values)),
                    ]
                };
                let allowed = at_begin && latest;
                let (ok, failed) = (run("5"), run("x"));
                if ok[2] != if allowed { "ok" } else { DENIED } {
                    wrong.push(format!("{at} {sql}: {ok:?}"));
                }
                if (failed[2] == DENIED) == allowed || failed[2] == "ok" || ok[..2] != failed[..2] {
                    wrong.push(format!("{at} {sql}: {failed:?}, {ok:?}"));
                }
                reported += usize::from(allowed);
            }
        }
    }
    assert!(wrong.is_empty(), "{} {wrong:#?}", wrong.len());
    assert!(reported >= 12, "{reported}");
}

/// 権限を変えた明示 Tx の中の失敗する Parse は、その Tx の状態で所有者を判定する。ほかのセッションは確定済みの状態で判定する。
#[test]
fn a_transaction_that_changes_the_owner_privileges_judges_its_own_state() {
    let w = views("sql40-vown-failed-own-txn");
    w.owner("ALTER VIEW v_plain OWNER TO cols");
    w.owner("GRANT SELECT ON closed TO cols");
    let (good, bad) = (
        "SELECT id FROM v_plain WHERE n = 5",
        "SELECT id FROM v_plain WHERE n LIKE $1",
    );
    let outside = |sql: &str| {
        let s = w.session(READER);
        outcome(
            w.core
                .parse_sql_prepared_with_declared_in_session(&s, sql, &[]),
        )
    };
    let original = outside(bad);
    assert!(original != "ok" && original != DENIED, "{original}");
    let mut s = w.session(OWNER);
    let mut t = w.core.new_session_transaction();
    for (sql, allowed) in [
        ("BEGIN", true),
        ("REVOKE SELECT ON closed FROM cols", false),
        ("GRANT SELECT ON closed TO cols", true),
    ] {
        let r = w.core.execute_sql_in_txn(&ctx(), &mut s, &mut t, sql);
        assert_eq!(outcome(r), "ok", "{sql}");
        let inside = |sql: &str| {
            let reader = w.session(READER);
            outcome(
                w.core
                    .parse_sql_prepared_with_declared_in_txn(&reader, &t, sql, &[]),
            )
        };
        assert_eq!(inside(good), if allowed { "ok" } else { DENIED }, "{sql}");
        let want = if allowed { original.as_str() } else { DENIED };
        assert_eq!(inside(bad), want, "{sql}");
        assert_eq!(
            (outside(good).as_str(), outside(bad)),
            ("ok", original.clone())
        );
    }
    let r = w
        .core
        .execute_sql_in_txn(&ctx(), &mut s, &mut t, "ROLLBACK");
    assert_eq!(outcome(r), "ok");
}

/// 本文が読む表の SCHEMA への `USAGE` は、ビューを使う人にも所有者にも求めない。成功する文も失敗する文も、どの段でも同じ。
#[test]
fn usage_on_the_schema_of_the_body_is_not_required() {
    let w = world("sql40-vown-body-usage");
    for sql in [
        "CREATE SCHEMA far",
        "CREATE TABLE far.t (id BIGINT PRIMARY KEY, s TEXT, n BIGINT)",
        "INSERT INTO far.t (id, s, n) VALUES (1, 'k', 5)",
        "CREATE SCHEMA near",
        "CREATE VIEW near.v AS SELECT id, s, n FROM far.t",
        "CREATE VIEW near.top AS SELECT id, s, n FROM far.t LIMIT 5",
        "CREATE VIEW near.deep AS SELECT id, s, n FROM near.v",
        "GRANT USAGE ON SCHEMA near TO reader",
        "GRANT SELECT ON far.t TO cols",
        "GRANT SELECT ON far.t TO reader",
    ] {
        w.owner(sql);
    }
    let names = ["near.v", "near.deep"];
    for view in ["near.v", "near.top", "near.deep"] {
        w.owner(&format!("GRANT SELECT, UPDATE ON {view} TO reader"));
    }
    // 直接読むには `USAGE` が要る。
    let direct = respond(&w, READER, "SELECT id FROM far.t", false);
    assert!(direct.iter().all(|r| r.starts_with("42501|")), "{direct:?}");
    let forms = [
        "SELECT id FROM {v} WHERE {c} {o}",
        "SELECT v FROM mine WHERE v IN (SELECT id FROM {v} WHERE {c} {o})",
        "WITH c AS (SELECT id FROM {v} WHERE {c} {o}) SELECT id FROM c",
        "EXPLAIN SELECT id FROM {v} WHERE {c} {o}",
        "INSERT INTO sink (v) SELECT id FROM {v} WHERE {c} {o}",
    ];
    let mut accepted = 0;
    for owner in ["own", "cols"] {
        for view in ["near.v", "near.top"] {
            w.owner(&format!("ALTER VIEW {view} OWNER TO {owner}"));
        }
        // `near.deep` の所有者の分。
        w.owner("GRANT SELECT, UPDATE ON near.v TO own");
        let top = respond(&w, READER, "SELECT id FROM near.top", false);
        assert!(top.iter().all(|r| r == "ok"), "{owner} {top:?}");
        for view in names {
            for form in forms {
                // 受理しない形もあるので、本文の表を自分で読める表の所有者の応答と比べる。
                let sql = fill(form, view, GOOD);
                let good = respond(&w, READER, &sql, false);
                accepted += good.iter().filter(|r| *r == "ok").count();
                assert_eq!(good, respond(&w, OWNER, &sql, false), "{owner} {sql}");
                assert!(
                    good.iter().all(|r| !r.starts_with("42501|")),
                    "{owner} {sql}: {good:?}"
                );
                for bad in BAD {
                    let sql = fill(form, view, bad);
                    let got = respond(&w, READER, &sql, true);
                    assert_eq!(got, respond(&w, OWNER, &sql, true), "{owner} {sql}");
                    assert!(
                        got.iter().all(|r| !r.starts_with("42501|")),
                        "{sql}: {got:?}"
                    );
                }
            }
            // Parse・Describe・Bind・Execute を別々のセッションの入口で確かめる。
            let mut s = w.session(READER);
            let sql = format!("SELECT id FROM {view} WHERE n = $1");
            let p = w
                .core
                .parse_sql_prepared_with_declared_in_session(&s, &sql, &[])
                .expect(&sql);
            assert_eq!(outcome(w.core.describe_prepared_in_session(&s, &p)), "ok");
            let b = w
                .core
                .bind_prepared_in_session(&s, &p, &[Some(b"5".to_vec())])
                .expect(&sql);
            let r = w.core.execute_parsed_in_session(&ctx(), &mut s, &b);
            assert_eq!(outcome(r), "ok", "{owner} {sql}");
            let failed = w
                .core
                .bind_prepared_in_session(&s, &p, &[Some(b"x".to_vec())]);
            assert!(outcome(failed).starts_with("22P02|"), "{owner} {sql}");
        }
    }
    assert!(accepted >= 20, "{accepted}");
}

/// 明示 Tx の解析・束縛の失敗は、そこで展開した本文の全部で判定する。最新の本文の表を所有者が読めても、`BEGIN` の時点の
/// 本文の表を読めなければ `42501`。読めるとき、実行しない `EXPLAIN` の誤りは最新の本文で決まる。
// intentional: docs/design/create-view.md, docs/design/privilege-check-paths.md
#[test]
fn a_failure_is_judged_on_every_body_it_expanded() {
    let w = world("sql40-vown-failed-bind");
    w.owner("GRANT SELECT ON open TO cols");
    w.owner("CREATE VIEW v_bind AS SELECT id, s, n FROM open");
    let define = |body: &str| {
        for sql in [
            "DROP VIEW v_bind",
            &format!("CREATE VIEW v_bind {body}"),
            "ALTER VIEW v_bind OWNER TO cols",
            "GRANT SELECT ON v_bind TO reader",
        ] {
            w.owner(sql);
        }
    };
    let readable = "AS SELECT id, s, n FROM open";
    // `EXPLAIN` を受理しない本文。
    let unsupported = "AS SELECT id, s, n FROM open LIMIT 5";
    let bodies = [
        "AS SELECT id, s, n FROM closed",
        "AS SELECT id, s FROM closed",
        "AS SELECT id, s, n FROM closed LIMIT 5",
    ];
    let forms = [
        "EXPLAIN SELECT id FROM v_bind WHERE n = $1",
        "EXPLAIN SELECT id, n FROM v_bind WHERE n = $1 ORDER BY id LIMIT 3",
    ];
    // 同じく最新のカタログで判定する `USING PLAN` は、ビューには使えない（使えるようにするときは `forms` へ足す）。
    let plan = "SELECT id, n FROM v_bind USING PLAN($1) LIMIT 5";
    let plan = w
        .core
        .parse_sql_prepared_with_declared_in_session(&w.session(OWNER), plan, &[]);
    assert_eq!(plan.err().map(|e| e.wire_code()), Some("42P01"));
    let run = |sql: &str, body: &str, latest: &str| {
        define(readable);
        let mut s = w.session(READER);
        let p = w
            .core
            .parse_sql_prepared_with_declared_in_session(&s, sql, &[]);
        let p = Arc::new(p.expect(sql));
        define(body);
        let mut t = w.core.new_session_transaction();
        let begin = w.core.execute_sql_in_txn(&ctx(), &mut s, &mut t, "BEGIN");
        assert_eq!(outcome(begin), "ok");
        define(latest);
        let values = [Some(b"5".to_vec())];
        let r = w.core.refresh_prepared_in_txn(&s, &t, &p).expect("refresh");
        [
            outcome(w.core.bind_prepared_in_txn(&s, &t, &p, &values)),
            outcome(w.core.bind_refreshed_in_txn(&s, &t, &r, &values)),
            outcome(
                w.core
                    .execute_sql_in_txn(&ctx(), &mut s, &mut t, &sql.replace("$1", "5")),
            ),
        ]
    };
    let all = |latest: &str| {
        let mut out = Vec::new();
        for sql in forms {
            for body in bodies {
                for (i, got) in run(sql, body, latest).into_iter().enumerate() {
                    out.push((format!("{sql} / {body} / {i}"), got));
                }
            }
        }
        out
    };
    let denied = all(unsupported);
    assert!(denied.iter().all(|(_, got)| got == DENIED), "{denied:#?}");
    // 最新の本文で成功する文は、`BEGIN` の時点の本文を展開しない。
    let current = all(readable);
    assert!(current.iter().all(|(_, got)| got == "ok"), "{current:#?}");
    // 対照: 所有者が本文の表を読めれば、元の誤りがそのまま返る。誤りは最新の本文で変わり、`BEGIN` の時点の本文では
    // 変わらない。
    w.owner("GRANT SELECT ON closed TO cols");
    // 列 `n` の無い本文。
    let missing_column = "AS SELECT id, s FROM open";
    for (latest, expected) in [(unsupported, "42601|"), (missing_column, "42703|")] {
        let kept = all(latest);
        let matched = kept
            .iter()
            .filter(|(_, got)| got.starts_with(expected))
            .count();
        assert_eq!((matched, kept.len()), (18, 18), "{latest}: {kept:#?}");
    }
}

/// DDL を積んだ Tx で `SET ROLE` した後も、ビューの本文は、その Tx で変えた所有者・権限で判定する。ほかのセッションには
/// 確定するまで影響しない。
#[test]
fn a_switched_role_sees_the_owner_changes_of_its_transaction() {
    let w = views("sql40-vown-switch");
    w.owner("GRANT reader TO own");
    w.owner("ALTER VIEW v_plain OWNER TO cols");
    w.owner("GRANT SELECT ON closed TO cols");
    w.owner("GRANT SELECT ON v_plain TO own");
    // 積む文と、その後に所有者が本文の表を読めるか。
    let steps = [
        ("REVOKE SELECT ON closed FROM cols", false),
        ("GRANT SELECT ON closed TO cols", true),
        ("REVOKE ALL ON closed FROM cols", false),
        ("ALTER VIEW v_plain OWNER TO own", true),
        ("ALTER VIEW v_plain OWNER TO cols", false),
    ];
    let views = ["v_plain", "v_deep"];
    for extended in [false, true] {
        let mut s = w.session(OWNER);
        let mut t = w.core.new_session_transaction();
        let mut before = Vec::new();
        for (sql, readable) in [("BEGIN", true)].into_iter().chain(steps) {
            let r = w.core.execute_sql_in_txn(&ctx(), &mut s, &mut t, sql);
            assert_eq!(outcome(r), "ok", "{sql}");
            if sql == "BEGIN" {
                continue;
            }
            for view in views {
                for cond in ["n = 5", "nosuch = 1", "n LIKE 'x'"] {
                    let stmt = format!("SELECT id FROM {view} WHERE {cond}");
                    for control in ["SAVEPOINT a", "SET ROLE reader"] {
                        let r = w.core.execute_sql_in_txn(&ctx(), &mut s, &mut t, control);
                        assert_eq!(outcome(r), "ok", "{control}");
                    }
                    assert_eq!(s.current_role_id(), Some(READER));
                    let got = outcome(if extended {
                        prepared(&w.core, &mut s, &mut t, &stmt)
                    } else {
                        w.core.execute_sql_in_txn(&ctx(), &mut s, &mut t, &stmt)
                    });
                    let at = format!("{sql}; {stmt} extended={extended}");
                    if readable {
                        assert_eq!(got == "ok", cond == "n = 5", "{at}: {got}");
                        assert_ne!(got, DENIED, "{at}");
                    } else {
                        assert_eq!(got, DENIED, "{at}");
                    }
                    before.push(respond(&w, READER, &stmt, cond != "n = 5"));
                    let r = w.core.execute_sql_in_txn(
                        &ctx(),
                        &mut s,
                        &mut t,
                        "ROLLBACK TO SAVEPOINT a",
                    );
                    assert_eq!(outcome(r), "ok", "{at}");
                    assert_eq!(s.current_role_id(), Some(OWNER), "{at}");
                }
            }
        }
        assert!(before.iter().flatten().all(|r| r != DENIED), "{before:?}");
        let r = w
            .core
            .execute_sql_in_txn(&ctx(), &mut s, &mut t, "ROLLBACK");
        assert_eq!(outcome(r), "ok");
    }
}

/// 切り替え先のロールが削除された後は、ビューの所有者の権限によらず、成功する文にも解析・束縛が失敗する文にも同じ固定の
/// `42501` を返す。
#[test]
fn a_dropped_role_gets_one_answer_whatever_the_owner_holds() {
    let w = views("sql40-vown-dropped-role");
    for sql in [
        "CREATE ROLE gone",
        "GRANT gone TO own",
        "ALTER VIEW v_plain OWNER TO cols",
        "GRANT SELECT ON closed TO cols",
        "GRANT SELECT ON v_plain TO PUBLIC",
    ] {
        w.owner(sql);
    }
    let statements = [
        "SELECT id FROM v_plain WHERE n = 5",
        "SELECT id FROM v_plain WHERE nosuch = 1",
        "SELECT id FROM v_plain WHERE n LIKE 'x'",
        "EXPLAIN SELECT id FROM v_plain WHERE nosuch = 1",
        "UPDATE v_plain SET nosuch = 1 WHERE id = 1",
    ];
    let mut s = w.session(OWNER);
    let r = w
        .core
        .execute_sql_in_session(&ctx(), &mut s, "SET ROLE gone");
    assert_eq!(outcome(r), "ok");
    let p = w.core.parse_sql_prepared_with_declared_in_session(
        &s,
        "SELECT id FROM v_plain WHERE n = $1",
        &[],
    );
    let p = Arc::new(p.expect("parse"));
    let mut answers = |owner_reads: bool| {
        let change = if owner_reads { "GRANT" } else { "REVOKE" };
        let to = if owner_reads { "TO" } else { "FROM" };
        w.owner(&format!("{change} SELECT ON closed {to} cols"));
        let mut out = Vec::new();
        for sql in statements {
            let simple = w.core.execute_sql_in_session(&ctx(), &mut s, sql);
            out.push(outcome(simple));
            let parsed = w
                .core
                .parse_sql_prepared_with_declared_in_session(&s, sql, &[]);
            out.push(outcome(parsed));
        }
        out.push(outcome(w.core.describe_prepared_in_session(&s, &p)));
        for value in ["5", "x"] {
            let values = [Some(value.as_bytes().to_vec())];
            out.push(outcome(w.core.bind_prepared_in_session(&s, &p, &values)));
        }
        out
    };
    // 対照: ロールがある間は、所有者の権限で応答が分かれる。
    let (kept, denied) = (answers(true), answers(false));
    assert!(kept.iter().all(|r| !r.starts_with("42501|")), "{kept:?}");
    assert!(denied.iter().all(|r| r == DENIED), "{denied:?}");
    w.owner("DROP ROLE gone");
    let (held, lacked) = (answers(true), answers(false));
    assert_eq!(held, lacked);
    assert!(held.iter().all(|r| r.starts_with("42501|")), "{held:?}");
    assert!(held.iter().all(|r| Some(r) == held.first()), "{held:?}");
}
