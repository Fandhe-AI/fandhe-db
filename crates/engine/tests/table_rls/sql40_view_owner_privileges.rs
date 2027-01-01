//! ビューの本文が読む表の権限を、参照の時点のビューの所有者で判定する（SQL-40・RLS-12 のポインタ。Issue #4693。設計は
//! `docs/design/privilege-check-paths.md` の「ビューの本文の権限」節）。
//!
//! 期待値は `postgres:17.11` の実測。エンジンと PG で違うものは各試験に書く。ロールは [`World`] のもので、`reader` が
//! ビューを読む利用者、`own` が表の所有者（初期ロール・運用者と同じ扱いの主体）、`cols` がビューの所有者になる。

use std::collections::BTreeMap;
use std::sync::Arc;

use engine::sql::mode::SessionState;

use crate::sql40_read_target_collection::{
    code, ctx, prepared, show, statements, Route, World, COLS, OWNER, READER,
};

/// `World` に足すロール `mid`（所有者のロールの間に挟む）の ID。
pub(super) const MID: u64 = 4;

/// 本文が `closed` だけを読む、形の違うビュー（名前, 本文, 所有者を変えるビュー）。
const VIEWS: [(&str, &str, &str); 8] = [
    ("v_plain", "SELECT id, s, n FROM closed", "v_plain"),
    (
        "v_where",
        "SELECT id, s, n FROM closed WHERE n > 0",
        "v_where",
    ),
    ("v_limit", "SELECT id FROM closed LIMIT 5", "v_limit"),
    ("v_agg", "SELECT max(id) AS id FROM closed", "v_agg"),
    (
        "v_sub",
        "SELECT v AS id FROM mine WHERE v IN (SELECT id FROM closed LIMIT 5) LIMIT 5",
        "v_sub",
    ),
    (
        "v_join",
        "SELECT closed.id FROM closed JOIN mine ON closed.id = mine.v LIMIT 5",
        "v_join",
    ),
    (
        "v_union",
        "(SELECT id FROM closed) UNION (SELECT v FROM mine)",
        "v_union",
    ),
    // 入れ子は、内側のビューの所有者だけを変える。
    ("v_outer", "SELECT id FROM v_inner", "v_inner"),
];

pub(super) fn world(label: &str) -> World {
    let w = World::new(label);
    let mut op = SessionState::default();
    op.allow_ddl();
    assert!(op.bind_resolution_tenant("tenant-a"));
    for sql in ["CREATE ROLE mid", "CREATE ROLE boot"] {
        let made = show(w.core.execute_sql_in_session(&ctx(), &mut op, sql));
        assert!(made.starts_with("ok"), "{made}");
    }
    w.owner("CREATE VIEW v_inner AS SELECT id FROM closed");
    for (name, body, _) in VIEWS {
        w.owner(&format!("CREATE VIEW {name} AS {body}"));
        for role in ["reader", "cols"] {
            w.owner(&format!("GRANT SELECT, UPDATE ON {name} TO {role}"));
        }
    }
    w
}

/// `sql` の応答（`role` の自動コミットの 1 文）の、成否か SQLSTATE。
pub(super) fn answer(w: &World, role: u64, sql: &str) -> String {
    let got = w.run(role, sql);
    if got.starts_with("ok") {
        "ok".to_string()
    } else {
        got
    }
}

/// 所有者が本文の表を読めなくなったビューは、どの文・どの経路・誰の実行でも読めない。読めるように戻せば元の応答になる。
#[test]
fn every_statement_that_reads_a_view_checks_the_view_owner() {
    let w = world("sql40-vown-matrix");
    let executors = [READER, OWNER, COLS];
    let run = |view: &str| {
        let mut out = BTreeMap::new();
        for (name, sqls) in statements(&format!("SELECT id FROM {view}")) {
            for route in [Route::Simple, Route::Extended] {
                for role in executors {
                    out.insert((name, route, role), w.run_tx(role, route, &sqls));
                }
            }
        }
        out
    };
    let mut bad = Vec::new();
    let mut ran = 0;
    for (view, _, moved) in VIEWS {
        let before = run(view);
        w.owner(&format!("ALTER VIEW {moved} OWNER TO cols"));
        // 入れ子の外側のビューの所有者が、内側のビューを読めるようにしておく。
        w.owner(&format!("GRANT SELECT, UPDATE ON {moved} TO own"));
        let denied = run(view);
        w.owner("GRANT SELECT, UPDATE ON closed TO cols");
        let granted = run(view);
        w.owner("REVOKE ALL ON closed FROM cols");
        for (at, was) in &before {
            if !was.starts_with("ok") {
                continue;
            }
            ran += 1;
            let now = denied.get(at).map(String::as_str);
            if now != Some("42501") {
                bad.push(format!("{view} {at:?}: {now:?} without the privilege"));
            }
            if granted.get(at) != Some(was) {
                bad.push(format!("{view} {at:?}: {:?}, was {was}", granted.get(at)));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{} cells: {:#?}",
        bad.len(),
        bad.iter().take(40).collect::<Vec<_>>()
    );
    assert!(ran >= 450, "only {ran} cells ran");
}

/// `EXPLAIN`・行ロック・`COPY`・表の作成・マテリアライズドビューの作成と再計算も同じ判定を通る。
#[test]
fn statements_outside_the_matrix_check_the_view_owner_too() {
    let w = world("sql40-vown-more");
    w.owner("CREATE MATERIALIZED VIEW mv_own AS SELECT id FROM v_plain");
    w.owner("GRANT SELECT ON mv_own TO reader");
    // `COPY` を流す利用者は、表の権限も持つ。持っていても、ビューの所有者の不足は埋まらない。
    w.owner("GRANT SELECT ON closed TO mid");
    w.owner("GRANT SELECT ON v_plain TO mid");
    let forms = [
        (READER, "SELECT count(*) FROM v_plain"),
        (READER, "SELECT id FROM v_plain FOR UPDATE"),
        (READER, "SELECT id FROM v_plain FOR SHARE"),
        (READER, "EXPLAIN SELECT id FROM v_plain"),
        (READER, "EXPLAIN ANALYZE SELECT id FROM v_plain"),
        (OWNER, "SELECT id FROM v_plain"),
        (OWNER, "EXPLAIN SELECT id FROM v_plain"),
        (OWNER, "CREATE TABLE made AS SELECT id FROM v_plain"),
        (
            OWNER,
            "CREATE MATERIALIZED VIEW made_mv AS SELECT id FROM v_plain",
        ),
        (OWNER, "REFRESH MATERIALIZED VIEW mv_own"),
    ];
    let undo = |sql: &str| {
        if sql.starts_with("CREATE TABLE") {
            w.owner("DROP TABLE made");
        } else if sql.starts_with("CREATE MATERIALIZED") {
            w.owner("DROP MATERIALIZED VIEW made_mv");
        }
    };
    let round = |want: &str| {
        let mut bad = Vec::new();
        for (role, sql) in forms {
            let got = answer(&w, role, sql);
            if got != want {
                bad.push(format!("{role} {sql}: {got}, want {want}"));
            }
            if got == "ok" {
                undo(sql);
            }
        }
        for role in [MID, OWNER] {
            for q in ["SELECT id FROM v_plain", "SELECT max(id) FROM v_plain"] {
                let got = w.copy(role, q);
                if got != want {
                    bad.push(format!("{role} COPY ({q}): {got}, want {want}"));
                }
            }
        }
        // PostgreSQL 17 は、所有者が読めるなら受理する。`COPY` は、ビューの展開先の表の権限を利用者にも求める。
        if w.copy(READER, "SELECT id FROM v_plain") != "42501" {
            bad.push("COPY by a role without the table privilege".to_string());
        }
        assert!(bad.is_empty(), "{bad:#?}");
    };
    round("ok");
    w.owner("ALTER VIEW v_plain OWNER TO cols");
    round("42501");
    // 計算済みの中身を読むだけなら、本文の表の権限は要らない。
    assert_eq!(answer(&w, READER, "SELECT id FROM mv_own"), "ok");
    // 本文を読まない文。
    for sql in [
        "CREATE VIEW over_it AS SELECT id FROM v_plain",
        "ALTER VIEW v_plain OWNER TO cols",
        "DROP VIEW over_it",
    ] {
        assert_eq!(answer(&w, OWNER, sql), "ok", "{sql}");
    }
    w.owner("GRANT SELECT, UPDATE ON closed TO cols");
    round("ok");
    // `COPY <ビュー> TO` は、権限に関係なく受理しない（PostgreSQL 17 と同じ）。
    for role in [READER, OWNER] {
        let got = w
            .core
            .begin_copy(&ctx(), &w.session(role), "COPY v_plain (id) TO STDOUT")
            .map(|_| "ok".to_string())
            .unwrap_or_else(|e| code(&e));
        assert_eq!(got, "42809");
    }
}

/// 所有者が権限を失う・得る経路。どれも、次の自動コミットの文から効く。
#[test]
fn each_way_the_owner_loses_the_privilege_takes_effect() {
    let w = world("sql40-vown-causes");
    let read = |want: &str, when: &str| {
        for role in [READER, OWNER, COLS] {
            for sql in ["SELECT id FROM v_plain", "SELECT id FROM v_agg"] {
                assert_eq!(answer(&w, role, sql), want, "{when}: {role} {sql}");
            }
        }
    };
    read("ok", "the table owner owns the view");
    for v in ["v_plain", "v_agg"] {
        w.owner(&format!("ALTER VIEW {v} OWNER TO cols"));
    }
    for (sql, want) in [
        ("SELECT 1", "42501"),
        ("GRANT SELECT ON closed TO cols", "ok"),
        ("REVOKE SELECT ON closed FROM cols", "42501"),
        ("GRANT SELECT ON closed TO PUBLIC", "ok"),
        ("REVOKE SELECT ON closed FROM PUBLIC", "42501"),
        // ロールの継承で持つ権限。
        ("GRANT SELECT ON closed TO mid", "42501"),
        ("GRANT mid TO cols", "ok"),
        ("REVOKE mid FROM cols", "42501"),
        ("GRANT mid TO cols WITH INHERIT FALSE", "42501"),
        ("GRANT mid TO cols WITH INHERIT TRUE", "ok"),
        ("REVOKE SELECT ON closed FROM mid", "42501"),
        // 表の所有者になれば読める。渡せば読めない。
        ("ALTER TABLE closed OWNER TO cols", "ok"),
        ("ALTER TABLE closed OWNER TO own", "42501"),
        // 書き込みの権限だけでは読めない。
        ("GRANT INSERT, UPDATE, DELETE ON closed TO cols", "42501"),
    ] {
        w.owner(sql);
        read(want, sql);
    }
}

/// 入れ子のビューは段ごとに、それを直接読むビューの所有者で判定する。
#[test]
fn nested_views_are_checked_one_level_at_a_time() {
    let w = world("sql40-vown-nested");
    let sql = "SELECT id FROM v_outer";
    w.owner("ALTER VIEW v_outer OWNER TO mid");
    // 外側の所有者は、内側のビューの `SELECT` が要る（内側の表の権限ではない）。
    w.owner("GRANT SELECT ON closed TO mid");
    assert_eq!(answer(&w, READER, sql), "42501");
    w.owner("REVOKE SELECT ON closed FROM mid");
    w.owner("GRANT SELECT ON v_inner TO mid");
    assert_eq!(answer(&w, READER, sql), "ok");
    w.owner("ALTER VIEW v_inner OWNER TO cols");
    assert_eq!(answer(&w, READER, sql), "42501");
    w.owner("GRANT SELECT ON closed TO cols");
    assert_eq!(answer(&w, READER, sql), "ok");
    // 利用者には、内側のビューの権限も表の権限も要らない。
    assert_eq!(answer(&w, READER, "SELECT id FROM v_inner"), "42501");
    assert_eq!(answer(&w, READER, "SELECT id FROM closed"), "42501");
}

/// 列だけの付与は、本文が読む表が 1 つなら本文に書かれた列で足りる。
#[test]
fn column_grants_of_the_owner_cover_the_columns_in_the_body() {
    let w = world("sql40-vown-columns");
    for sql in [
        "CREATE VIEW c_one AS SELECT id FROM closed",
        "CREATE VIEW c_where AS SELECT id FROM closed WHERE n > 0",
        "CREATE VIEW c_join AS SELECT closed.id FROM closed JOIN mine ON closed.id = mine.v LIMIT 5",
    ] {
        w.owner(sql);
    }
    for v in ["c_one", "c_where", "c_join"] {
        w.owner(&format!("GRANT SELECT ON {v} TO reader"));
        w.owner(&format!("ALTER VIEW {v} OWNER TO cols"));
    }
    w.owner("GRANT SELECT (id) ON closed TO cols");
    let read = |v: &str| answer(&w, READER, &format!("SELECT id FROM {v}"));
    assert_eq!(read("c_one"), "ok");
    assert_eq!(read("c_where"), "42501");
    // PostgreSQL 17 は受理する。表が 2 つ以上なら全列を求める（利用者の文と同じ規則）。
    assert_eq!(read("c_join"), "42501");
    w.owner("GRANT SELECT (n) ON closed TO cols");
    assert_eq!(read("c_where"), "ok");
}

/// 準備した文は、実行の時点の所有者で判定する。開いてあるカーソルはそのまま読める。
#[test]
fn a_change_between_parse_and_execute_is_seen() {
    let w = world("sql40-vown-prepared");
    w.owner("INSERT INTO open (id, s, n) VALUES (2, 'y', 7)");
    for role in [READER, OWNER] {
        for sql in [
            "SELECT id FROM v_plain",
            "SELECT id FROM v_agg",
            "SELECT v FROM mine WHERE v IN (SELECT id FROM v_plain)",
        ] {
            let mut s = w.session(role);
            let mut t = w.core.new_session_transaction();
            let p = Arc::new(
                w.core
                    .parse_sql_prepared_with_declared_in_txn(&s, &t, sql, &[])
                    .expect(sql),
            );
            let mut go = || {
                let r = w.core.refresh_prepared_in_txn(&s, &t, &p)?;
                let b = w.core.bind_refreshed_in_txn(&s, &t, &r, &[])?;
                w.core
                    .recheck_prepared_read_privileges_in_txn(&s, &t, &r, &b)?;
                w.core
                    .execute_prepared_in_txn(&ctx(), &mut s, &mut t, &r, &b)
            };
            assert!(show(go()).starts_with("ok"), "{role} {sql}");
            for v in ["v_plain", "v_agg"] {
                w.owner(&format!("ALTER VIEW {v} OWNER TO cols"));
            }
            assert_eq!(show(go()), "42501", "{role} {sql}");
            for v in ["v_plain", "v_agg"] {
                w.owner(&format!("ALTER VIEW {v} OWNER TO own"));
            }
            assert!(show(go()).starts_with("ok"), "{role} {sql}");
            // 準備の後に本文を作り直しても、実行する本文の表の権限で判定する。
            let was = show(go());
            w.owner("CREATE OR REPLACE VIEW v_plain AS SELECT id, s, n FROM open");
            w.owner("ALTER VIEW v_plain OWNER TO cols");
            w.owner("GRANT SELECT ON open TO cols");
            assert!(sql.contains("v_agg") || show(go()) != was, "{role} {sql}");
            w.owner("GRANT SELECT ON closed TO cols");
            assert!(
                show(go()).starts_with("ok"),
                "{role} {sql} after the view changed"
            );
            w.owner("REVOKE SELECT ON closed FROM cols");
            w.owner("ALTER VIEW v_plain OWNER TO own");
            w.owner("CREATE OR REPLACE VIEW v_plain AS SELECT id, s, n FROM closed");
        }
    }
    let mut s = w.session(READER);
    let mut t = w.core.new_session_transaction();
    let mut go = |sql: &str| show(w.core.execute_sql_in_txn(&ctx(), &mut s, &mut t, sql));
    assert!(go("BEGIN").starts_with("ok"));
    assert!(go("DECLARE k CURSOR FOR SELECT id FROM v_plain").starts_with("ok"));
    assert!(go("FETCH 1 FROM k").starts_with("ok"));
    w.owner("ALTER VIEW v_plain OWNER TO cols");
    assert!(go("FETCH 1 FROM k").starts_with("ok"));
}

/// 同じトランザクションの中で変えた所有者・付与は、その後の文から効く。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn changes_in_the_same_transaction_are_seen() {
    let w = world("sql40-vown-same-tx");
    let read = "SELECT id FROM v_plain".to_string();
    let go = |sqls: &[&str]| {
        let mut all: Vec<String> = sqls.iter().map(|s| s.to_string()).collect();
        all.push(read.clone());
        w.run_tx(OWNER, Route::Simple, &all)
    };
    let was = go(&[]);
    assert!(was.starts_with("ok"), "{was}");
    assert_eq!(go(&["ALTER VIEW v_plain OWNER TO cols"]), "42501");
    // `DO` は、定義や権限を変えたトランザクションでは受理しない。受理するようにするときは、本体の文の権限も、その
    // トランザクションの中の所有者・付与で判定する。
    let change = "ALTER VIEW v_plain OWNER TO cols".to_string();
    let block = "DO $q$ BEGIN PERFORM id FROM v_plain; END $q$".to_string();
    let got = w.run_tx(OWNER, Route::Simple, std::slice::from_ref(&block));
    assert!(got.starts_with("ok"), "{got}");
    let to_cols = "ALTER VIEW v_plain OWNER TO cols";
    let changes: [&[&str]; 4] = [
        &[to_cols],
        &["CREATE TABLE made (id BIGINT PRIMARY KEY)", to_cols],
        &["ALTER TABLE open RENAME TO open_too", to_cols],
        &["GRANT SELECT ON closed TO mid", to_cols],
    ];
    for before in changes {
        let mut all: Vec<String> = before.iter().map(|s| s.to_string()).collect();
        all.push(block.clone());
        let got = w.run_tx(OWNER, Route::Simple, &all);
        assert_eq!(got, "0A000", "{before:?}");
    }
    w.owner("CREATE SCHEMA s");
    // トリガーは自テナントの SCHEMA の中の表だけに付けられる。
    w.owner("CREATE FUNCTION s.peek() RETURNS trigger LANGUAGE plpgsql AS $q$ BEGIN PERFORM id FROM v_plain; RETURN NEW; END $q$");
    w.owner("CREATE TABLE s.fired (id BIGINT PRIMARY KEY)");
    w.owner("CREATE TRIGGER g BEFORE INSERT ON s.fired FOR EACH ROW EXECUTE FUNCTION s.peek()");
    let fire = "INSERT INTO s.fired (id) VALUES (1)".to_string();
    let got = w.run_tx(OWNER, Route::Simple, std::slice::from_ref(&fire));
    assert!(got.starts_with("ok"), "{got}");
    assert_eq!(w.run_tx(OWNER, Route::Simple, &[change, fire]), "42501");
    let back = [
        "ALTER VIEW v_plain OWNER TO cols",
        "GRANT SELECT ON closed TO cols",
    ];
    assert_eq!(go(&back), was);
    // 同じトランザクションで作った表を読むビュー。
    let made = [
        "CREATE TABLE fresh (id BIGINT PRIMARY KEY)",
        "CREATE VIEW v_fresh AS SELECT id FROM fresh",
        "SELECT id FROM v_fresh",
    ]
    .map(String::from);
    assert_eq!(w.run_tx(OWNER, Route::Simple, &made), "ok []");
}

/// 所有者の権限が運用者の指定だけに由来するときは本人だけが読める。初期ロールの権限はカタログにあるので、誰でも読める。
#[test]
fn an_operator_only_owner_reads_alone_until_granted() {
    let w = world("sql40-vown-operator");
    let as_operator = |sql: &str| {
        let mut s = w.session(COLS);
        s.allow_ddl();
        show(w.core.execute_sql_in_session(&ctx(), &mut s, sql))
    };
    assert!(as_operator("CREATE VIEW by_op AS SELECT id FROM closed").starts_with("ok"));
    assert!(as_operator("GRANT SELECT ON by_op TO reader, own").starts_with("ok"));
    let sql = "SELECT id FROM by_op";
    assert!(as_operator(sql).starts_with("ok"));
    for role in [READER, OWNER, COLS] {
        assert_eq!(answer(&w, role, sql), "42501", "{role}");
    }
    w.owner("GRANT SELECT ON closed TO cols");
    for role in [READER, OWNER, COLS] {
        assert_eq!(answer(&w, role, sql), "ok", "{role}");
    }
}

/// 所有者の記録が無いビュー（ロールに束縛しない主体が作ったもの）は、ビュー自身だけを判定する。所有者を設定すると、
/// 本文の判定が始まる。PostgreSQL には無い状態。
#[test]
fn a_view_without_a_recorded_owner_is_judged_by_itself() {
    let w = world("sql40-vown-ownerless");
    let mut op = SessionState::default();
    op.allow_ddl();
    assert!(op.bind_resolution_tenant("tenant-a"));
    let mut go = |sql: &str| show(w.core.execute_sql_in_session(&ctx(), &mut op, sql));
    assert!(go("CREATE VIEW no_owner AS SELECT id FROM closed").starts_with("ok"));
    let sql = "SELECT id FROM no_owner";
    assert_eq!(answer(&w, READER, sql), "42501");
    w.owner("GRANT SELECT ON no_owner TO reader");
    for role in [READER, OWNER] {
        assert_eq!(answer(&w, role, sql), "ok", "{role}");
    }
    w.owner("ALTER VIEW no_owner OWNER TO cols");
    for role in [READER, OWNER] {
        assert_eq!(answer(&w, role, sql), "42501", "{role}");
    }
    // ロールに束縛しない主体は、これまでどおりオブジェクト権限を判定しない。
    assert!(go(sql).starts_with("ok"));
}

/// 単純なビューへの書き込みは、文が求めるのと同じ権限を、ビューの所有者にも本文の表で求める。
#[test]
fn writes_through_a_view_check_the_view_owner() {
    let w = world("sql40-vown-writes");
    w.owner("GRANT SELECT, INSERT, UPDATE, DELETE ON v_plain TO reader");
    w.owner("GRANT SELECT, INSERT, UPDATE, DELETE ON v_where TO reader");
    w.owner("ALTER VIEW v_plain OWNER TO cols");
    w.owner("ALTER VIEW v_where OWNER TO cols");
    // (文, 本文の表に要る権限)
    let forms = [
        (
            "INSERT INTO v_plain (id, s, n) VALUES (9, 'a', 1)",
            "INSERT",
        ),
        ("UPDATE v_plain SET n = 7", "UPDATE"),
        ("UPDATE v_plain SET n = 7 WHERE id = 1", "SELECT, UPDATE"),
        ("DELETE FROM v_plain WHERE id = 1", "SELECT, DELETE"),
        (
            "DELETE FROM v_plain WHERE id = 1 RETURNING id",
            "SELECT, DELETE",
        ),
        (
            "INSERT INTO v_where (id, s, n) VALUES (9, 'a', 1)",
            "INSERT",
        ),
        ("UPDATE v_where SET n = 7 WHERE id = 1", "SELECT, UPDATE"),
    ];
    let mut bad = Vec::new();
    for (sql, needs) in forms {
        for role in [READER, OWNER] {
            for route in [Route::Simple, Route::Extended] {
                let mut expect = |want: &str, when: &str| {
                    let got = w.run_tx(role, route, &[sql.to_string()]);
                    if !got.starts_with(want) {
                        bad.push(format!(
                            "{when}: {role} {route:?} {sql}: {got}, want {want}"
                        ));
                    }
                };
                expect("42501", "nothing");
                w.owner(&format!("GRANT {needs} ON closed TO cols"));
                expect("ok", needs);
                for one in needs.split(", ") {
                    w.owner(&format!("REVOKE {one} ON closed FROM cols"));
                    expect("42501", &format!("without {one}"));
                    w.owner(&format!("GRANT {one} ON closed TO cols"));
                }
                w.owner("REVOKE ALL ON closed FROM cols");
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// `INSTEAD OF` のトリガーを持つビューへの `INSERT` は本文を読まないので判定しない。`UPDATE`・`DELETE` は `SELECT` だけを求める。
#[test]
fn instead_of_triggers_replace_the_write_on_the_table() {
    let w = world("sql40-vown-instead-of");
    // トリガーは自テナントの SCHEMA の中のビューだけに付けられる。
    for sql in [
        "CREATE SCHEMA s",
        "GRANT USAGE ON SCHEMA s TO reader",
        "CREATE TABLE s.base (id BIGINT PRIMARY KEY, n BIGINT)",
        "INSERT INTO s.base (id, n) VALUES (1, 5)",
        "CREATE VIEW s.w AS SELECT id, n FROM s.base",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON s.w TO reader",
        "CREATE FUNCTION s.tg() RETURNS trigger LANGUAGE plpgsql AS $q$ BEGIN RETURN NEW; END $q$",
        "CREATE FUNCTION s.tgd() RETURNS trigger LANGUAGE plpgsql AS $q$ BEGIN RETURN OLD; END $q$",
        "GRANT EXECUTE ON FUNCTION s.tg() TO reader",
        "GRANT EXECUTE ON FUNCTION s.tgd() TO reader",
        "CREATE TRIGGER gi INSTEAD OF INSERT ON s.w FOR EACH ROW EXECUTE FUNCTION s.tg()",
        "CREATE TRIGGER gu INSTEAD OF UPDATE ON s.w FOR EACH ROW EXECUTE FUNCTION s.tg()",
        "CREATE TRIGGER gd INSTEAD OF DELETE ON s.w FOR EACH ROW EXECUTE FUNCTION s.tgd()",
    ] {
        w.owner(sql);
    }
    let forms = [
        "INSERT INTO s.w (id, n) VALUES (9, 1)",
        "UPDATE s.w SET n = 7 WHERE id = 1",
        // 文が `SELECT` を求めなくても、対象の行を本文から読む。
        "UPDATE s.w SET n = 7",
        "DELETE FROM s.w WHERE id = 1",
    ];
    let round = |want: [&str; 4], when: &str| {
        for role in [READER, OWNER] {
            for (sql, want) in forms.iter().zip(want) {
                for route in [Route::Simple, Route::Extended] {
                    let got = w.run_tx(role, route, &[sql.to_string()]);
                    assert!(
                        got.starts_with(want),
                        "{when}: {role} {route:?} {sql}: {got}"
                    );
                }
            }
        }
    };
    round(["ok"; 4], "the table owner owns the view");
    w.owner("ALTER VIEW s.w OWNER TO cols");
    round(["ok", "42501", "42501", "42501"], "no privilege");
    w.owner("GRANT SELECT ON s.base TO cols");
    round(["ok"; 4], "SELECT");
}

/// 拒否の応答は固定文言で、本文の表・所有者の名前を出さない。`LOCK TABLE` と同じ条件で決まる。
#[test]
fn the_refusal_names_nothing_and_matches_lock_table() {
    let w = world("sql40-vown-message");
    let lock = |view: &str| {
        let sql = format!("LOCK TABLE {view} IN ACCESS SHARE MODE");
        w.run_tx(READER, Route::Simple, &[sql])
    };
    for (view, _, moved) in VIEWS {
        w.owner(&format!("ALTER VIEW {moved} OWNER TO cols"));
        w.owner(&format!("GRANT SELECT ON {moved} TO own"));
        for sql in [
            format!("SELECT id FROM {view}"),
            format!("SELECT v FROM mine WHERE v IN (SELECT id FROM {view})"),
        ] {
            let e = w
                .core
                .execute_sql_in_session(&ctx(), &mut w.session(READER), &sql)
                .expect_err(&sql);
            assert_eq!(code(&e), "42501", "{sql}");
            assert_eq!(e.to_string(), "permission denied for relation", "{sql}");
        }
        assert_eq!(lock(view), "42501", "{view}");
        w.owner("GRANT SELECT ON closed TO cols");
        assert!(lock(view).starts_with("ok"), "{view}");
        assert_eq!(answer(&w, READER, &format!("SELECT id FROM {view}")), "ok");
        w.owner("REVOKE SELECT ON closed FROM cols");
    }
    let mut s = w.session(MID);
    let mut t = w.core.new_session_transaction();
    // ビュー自身の権限が無い利用者は、所有者の状態によらず同じ応答になる。
    let e = prepared(&w.core, &mut s, &mut t, "SELECT id FROM v_plain").expect_err("no grant");
    assert_eq!(e.to_string(), "permission denied for relation");
}

/// `$n` を持つ文は束縛のときに解析し直すので、準備の後に作り直した本文を実行する。その本文の表も判定する。
#[test]
fn a_body_replaced_before_bind_is_checked() {
    let w = world("sql40-vown-replaced");
    w.owner("CREATE VIEW v_moving AS SELECT id FROM open");
    w.owner("GRANT SELECT ON v_moving TO reader");
    w.owner("GRANT SELECT ON open TO cols");
    w.owner("ALTER VIEW v_moving OWNER TO cols");
    for role in [READER, OWNER] {
        let mut s = w.session(role);
        let mut t = w.core.new_session_transaction();
        let sql = "SELECT id FROM v_moving WHERE id > $1";
        let p = Arc::new(
            w.core
                .parse_sql_prepared_with_declared_in_txn(&s, &t, sql, &[])
                .expect(sql),
        );
        let mut go = || {
            let values = [Some(b"0".to_vec())];
            let r = w.core.refresh_prepared_in_txn(&s, &t, &p)?;
            let b = w.core.bind_refreshed_in_txn(&s, &t, &r, &values)?;
            w.core
                .recheck_prepared_read_privileges_in_txn(&s, &t, &r, &b)?;
            w.core
                .execute_prepared_in_txn(&ctx(), &mut s, &mut t, &r, &b)
        };
        assert!(show(go()).starts_with("ok"), "{role}");
        w.owner("CREATE OR REPLACE VIEW v_moving AS SELECT id FROM closed");
        w.owner("ALTER VIEW v_moving OWNER TO cols");
        assert_eq!(show(go()), "42501", "{role}");
        w.owner("CREATE OR REPLACE VIEW v_moving AS SELECT id FROM open");
        w.owner("ALTER VIEW v_moving OWNER TO cols");
        assert!(show(go()).starts_with("ok"), "{role}");
    }
}

/// 持ち越したカーソルは、操作ごとの再検査でビューの所有者の権限も見る。PostgreSQL 17 は `FETCH` を受理する。
#[test]
fn a_held_cursor_is_closed_when_the_view_owner_loses_the_privilege() {
    let w = world("sql40-vown-held");
    for role in [READER, OWNER] {
        let mut s = w.session(role);
        let mut t = w.core.new_session_transaction();
        let mut go = |sql: &str| show(w.core.execute_sql_in_txn(&ctx(), &mut s, &mut t, sql));
        for sql in [
            "BEGIN",
            "DECLARE k CURSOR WITH HOLD FOR SELECT id FROM v_plain",
            "COMMIT",
            "FETCH 1 FROM k",
        ] {
            let got = go(sql);
            assert!(got.starts_with("ok"), "{role} {sql}: {got}");
        }
        w.owner("ALTER VIEW v_plain OWNER TO cols");
        assert_eq!(go("FETCH 1 FROM k"), "42501", "{role}");
        w.owner("ALTER VIEW v_plain OWNER TO own");
        assert_eq!(go("FETCH 1 FROM k"), "34000", "{role}");
    }
}

/// `$n` の無い文は準備のときに展開した本文を実行する。その後に作り直した本文だけを読める所有者では実行しない。
#[test]
fn the_body_expanded_before_a_replacement_is_checked() {
    let w = world("sql40-vown-stale-body");
    w.owner("CREATE VIEW v_moving AS SELECT id FROM closed");
    w.owner("GRANT SELECT ON v_moving TO reader");
    w.owner("GRANT SELECT ON open TO cols");
    for role in [READER, OWNER] {
        let mut s = w.session(role);
        let mut t = w.core.new_session_transaction();
        let sql = "SELECT id FROM v_moving";
        let p = Arc::new(
            w.core
                .parse_sql_prepared_with_declared_in_txn(&s, &t, sql, &[])
                .expect(sql),
        );
        let mut go = || {
            let r = w.core.refresh_prepared_in_txn(&s, &t, &p)?;
            let b = w.core.bind_refreshed_in_txn(&s, &t, &r, &[])?;
            w.core
                .recheck_prepared_read_privileges_in_txn(&s, &t, &r, &b)?;
            w.core
                .execute_prepared_in_txn(&ctx(), &mut s, &mut t, &r, &b)
        };
        assert!(show(go()).starts_with("ok"), "{role}");
        w.owner("CREATE OR REPLACE VIEW v_moving AS SELECT id FROM open");
        w.owner("ALTER VIEW v_moving OWNER TO cols");
        // 新しく解析する文は、今の本文だけを読む。
        assert_eq!(answer(&w, role, sql), "ok", "{role}");
        assert_eq!(show(go()), "42501", "{role}");
        w.owner("GRANT SELECT ON closed TO cols");
        assert!(show(go()).starts_with("ok"), "{role}");
        w.owner("REVOKE SELECT ON closed FROM cols");
        w.owner("CREATE OR REPLACE VIEW v_moving AS SELECT id FROM closed");
        w.owner("ALTER VIEW v_moving OWNER TO own");
    }
}

/// 行ロック句は、`SELECT` に加えて本文の表の `UPDATE`（いずれかの列でよい）をビューの所有者に求める。
#[test]
fn row_locks_need_update_from_the_view_owner() {
    let w = world("sql40-vown-row-lock");
    w.owner("ALTER VIEW v_plain OWNER TO cols");
    let expect = |want: &str, when: &str| {
        for role in [READER, OWNER] {
            for lock in [
                "FOR UPDATE",
                "FOR NO KEY UPDATE",
                "FOR SHARE",
                "FOR KEY SHARE",
            ] {
                let got = answer(&w, role, &format!("SELECT id FROM v_plain {lock}"));
                assert_eq!(got, want, "{when}: {role} {lock}");
            }
        }
    };
    w.owner("GRANT SELECT ON closed TO cols");
    assert_eq!(answer(&w, READER, "SELECT id FROM v_plain"), "ok");
    expect("42501", "SELECT");
    w.owner("GRANT UPDATE (n) ON closed TO cols");
    expect("ok", "SELECT and UPDATE of a column");
    w.owner("REVOKE SELECT ON closed FROM cols");
    expect("42501", "UPDATE of a column");
}

/// 所有者の記録が無いマテリアライズドビューの再計算も、本文が読むビューの所有者で判定する。
#[test]
fn refreshing_an_ownerless_materialized_view_checks_the_view_owner() {
    let w = world("sql40-vown-ownerless-mv");
    let mut op = SessionState::default();
    op.allow_ddl();
    assert!(op.bind_resolution_tenant("tenant-a"));
    let sql = "CREATE MATERIALIZED VIEW mv_free AS SELECT id FROM v_plain";
    let made = show(w.core.execute_sql_in_session(&ctx(), &mut op, sql));
    assert!(made.starts_with("ok"), "{made}");
    let refresh = "REFRESH MATERIALIZED VIEW mv_free";
    assert_eq!(answer(&w, OWNER, refresh), "ok");
    w.owner("ALTER VIEW v_plain OWNER TO cols");
    assert_eq!(answer(&w, OWNER, refresh), "42501");
    let empty = "REFRESH MATERIALIZED VIEW mv_free WITH NO DATA";
    assert_eq!(answer(&w, OWNER, empty), "ok");
    w.owner("GRANT SELECT ON closed TO cols");
    assert_eq!(answer(&w, OWNER, refresh), "ok");
}
