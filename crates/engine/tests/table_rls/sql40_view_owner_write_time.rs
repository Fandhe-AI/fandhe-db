//! ビューの所有者の権限を、実際に書く・読む時点の状態と、実行する本文で判定する（SQL-40・RLS-12 のポインタ。Issue #4693。
//! 設計は `docs/design/privilege-check-paths.md` の「ビューの本文の権限」節）。
//!
//! ロールは [`World`] のもの。`reader` が利用者、`own` が表の所有者（運用者）、`cols` がビューの所有者になる。

use std::sync::Arc;

use engine::sql::mode::SessionState;

use crate::sql40_read_target_collection::{
    code, ctx, prepared, show, Route, World, BOOT, OWNER, READER,
};
use crate::sql40_view_owner_privileges::{answer, world, MID};

/// 文を実行する主体。利用者・表の所有者（運用者）・初期ロール。自分の権限の判定を省く主体でも、本文の表は判定する。
const EXECUTORS: [u64; 3] = [READER, OWNER, BOOT];

/// SCHEMA `s` に、表 `s.base` を読むビュー `s.w` と、`INSTEAD OF` のトリガーの関数を作る。
fn schema(w: &World) {
    for sql in [
        "CREATE SCHEMA s",
        "GRANT USAGE ON SCHEMA s TO reader",
        "CREATE TABLE s.base (id BIGINT PRIMARY KEY, n BIGINT)",
        "INSERT INTO s.base (id, n) VALUES (1, 5)",
        "CREATE TABLE s.src (id BIGINT PRIMARY KEY, n BIGINT)",
        "INSERT INTO s.src (id, n) VALUES (1, 6), (2, 7)",
        "GRANT SELECT ON s.src TO reader",
        "CREATE VIEW s.w AS SELECT id, n FROM s.base",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON s.w TO reader",
        "CREATE FUNCTION s.tg() RETURNS trigger LANGUAGE plpgsql AS $q$ BEGIN RETURN NEW; END $q$",
        "CREATE FUNCTION s.tgd() RETURNS trigger LANGUAGE plpgsql AS $q$ BEGIN RETURN OLD; END $q$",
    ] {
        w.owner(sql);
    }
}

/// 置き換えのトリガーを付ける・外す文（操作ごと）。
const TRIGGERS: [&str; 3] = [
    "TRIGGER gi INSTEAD OF INSERT ON s.w FOR EACH ROW EXECUTE FUNCTION s.tg()",
    "TRIGGER gu INSTEAD OF UPDATE ON s.w FOR EACH ROW EXECUTE FUNCTION s.tg()",
    "TRIGGER gd INSTEAD OF DELETE ON s.w FOR EACH ROW EXECUTE FUNCTION s.tgd()",
];

fn attach(w: &World) {
    for t in TRIGGERS {
        w.owner(&format!("CREATE {t}"));
    }
}

/// `sql` のコマンドのトリガーを外す（`own` が偽なら、残りを外す）。`MERGE` は全部を自分のものとして扱う。
/// ほかのコマンドのトリガーは、文が書く時点にも付いたままにする。
fn detach(w: &World, sql: &str, own: bool) {
    for (name, command) in [("gi", "INSERT"), ("gu", "UPDATE"), ("gd", "DELETE")] {
        if (sql.starts_with(command) || sql.starts_with("MERGE")) == own {
            w.owner(&format!("DROP TRIGGER {name} ON s.w"));
        }
    }
}

/// ビューを通して表へ書く文と、表に要る権限（`SELECT` のほか）。
const WRITES: [(&str, &str); 16] = [
    ("INSERT INTO s.w (id, n) VALUES (9, 1)", "INSERT"),
    ("INSERT INTO s.w (id, n) VALUES (9, 1), (10, 2)", "INSERT"),
    ("INSERT INTO s.w (id, n) VALUES (9, 1) RETURNING id", "INSERT"),
    (
        "INSERT INTO s.w (id, n) VALUES (1, 1) ON CONFLICT DO NOTHING",
        "INSERT",
    ),
    (
        "INSERT INTO s.w (id, n) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = 2",
        "INSERT, UPDATE",
    ),
    ("UPDATE s.w SET n = 7", "UPDATE"),
    ("UPDATE s.w SET n = 7 WHERE id = 1", "UPDATE"),
    ("UPDATE s.w SET n = n + 1 WHERE n > 0", "UPDATE"),
    ("UPDATE s.w SET n = 7 WHERE id = 1 RETURNING n", "UPDATE"),
    ("DELETE FROM s.w", "DELETE"),
    ("DELETE FROM s.w WHERE id = 1", "DELETE"),
    ("DELETE FROM s.w WHERE id = 1 RETURNING id", "DELETE"),
    (
        "MERGE INTO s.w USING s.src AS x ON w.id = x.id WHEN MATCHED THEN UPDATE SET n = x.n",
        "UPDATE",
    ),
    (
        "MERGE INTO s.w USING s.src AS x ON w.id = x.id WHEN MATCHED THEN DELETE",
        "DELETE",
    ),
    (
        "MERGE INTO s.w USING s.src AS x ON w.id = x.id WHEN NOT MATCHED THEN INSERT (id, n) VALUES (x.id, x.n)",
        "INSERT",
    ),
    (
        "MERGE INTO s.w USING s.src AS x ON w.id = x.id WHEN MATCHED THEN UPDATE SET n = x.n RETURNING w.n",
        "UPDATE",
    ),
];

/// 表へは書けるのに、ビューを対象にすると受理しない文。受理するようにするときは、[`WRITES`] へ移す。所有者が表に権限を 1 つも
/// 持たなければ、利用者には先に `42501` を返す。
const REJECTED: [(&str, &str); 16] = [
    ("INSERT INTO s.w (id, n) SELECT id, n FROM s.src", "0A000"),
    (
        "INSERT INTO s.w (id, n) SELECT id, n FROM s.src RETURNING id",
        "0A000",
    ),
    (
        "UPDATE s.w SET n = x.n FROM s.src x WHERE w.id = x.id",
        "0A000",
    ),
    ("DELETE FROM s.w USING s.src x WHERE w.id = x.id", "0A000"),
    (
        "WITH d AS (INSERT INTO s.w (id, n) VALUES (9, 1) RETURNING id) SELECT id FROM d",
        "0A000",
    ),
    (
        "WITH d AS (UPDATE s.w SET n = 7 WHERE id = 1 RETURNING id) SELECT id FROM d",
        "0A000",
    ),
    (
        "WITH d AS (DELETE FROM s.w WHERE id = 1 RETURNING id) SELECT id FROM d",
        "0A000",
    ),
    ("EXPLAIN INSERT INTO s.w (id, n) VALUES (9, 1)", "0A000"),
    (
        "EXPLAIN ANALYZE INSERT INTO s.w (id, n) VALUES (9, 1)",
        "0A000",
    ),
    ("EXPLAIN ANALYZE UPDATE s.w SET n = 7 WHERE id = 1", "42601"),
    ("EXPLAIN ANALYZE DELETE FROM s.w WHERE id = 1", "42601"),
    (
        "EXPLAIN ANALYZE MERGE INTO s.w USING s.src AS x ON w.id = x.id WHEN MATCHED THEN DELETE",
        "42601",
    ),
    (
        "UPDATE s.w SET n = 7 WHERE n > 0 USING OPERATION_ID 'a' PARTITIONED",
        "0A000",
    ),
    (
        "DELETE FROM s.w WHERE n > 0 USING OPERATION_ID 'b' PARTITIONED",
        "0A000",
    ),
    ("TRUNCATE TABLE s.w", "42809"),
    ("TRUNCATE TABLE s.base, s.w", "42809"),
];

/// ビューを対象にできる書き込みの形を網羅し、対象にできない形は受理しないことを固定する。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn every_form_that_writes_through_a_view_is_judged() {
    let w = world("sql40-vown-write-forms");
    schema(&w);
    w.owner("ALTER VIEW s.w OWNER TO cols");
    let mut bad = Vec::new();
    for role in EXECUTORS {
        for route in [Route::Simple, Route::Extended] {
            let mut expect = |sql: &str, want: &str, when: &str| {
                let got = w.run_tx(role, route, &[sql.to_string()]);
                if !got.starts_with(want) {
                    bad.push(format!(
                        "{when}: {role} {route:?} {sql}: {got}, want {want}"
                    ));
                }
            };
            for (sql, needs) in WRITES {
                w.owner("GRANT SELECT ON s.base TO cols");
                expect(sql, "42501", "SELECT only");
                w.owner(&format!("GRANT {needs} ON s.base TO cols"));
                expect(sql, "ok", needs);
                w.owner("REVOKE ALL ON s.base FROM cols");
                expect(sql, "42501", "nothing");
            }
            for (sql, want) in REJECTED {
                let want = if role == READER { "42501" } else { want };
                expect(sql, want, "rejected, nothing");
            }
            // 表も名指しする文があるので、利用者自身にも表の権限を与える。
            w.owner("GRANT SELECT ON s.base TO cols, reader");
            for (sql, want) in REJECTED {
                expect(sql, want, "rejected, SELECT only");
            }
            w.owner("REVOKE ALL ON s.base FROM cols, reader");
        }
    }
    assert!(bad.is_empty(), "{} {bad:#?}", bad.len());
    // 所有者が `s.base` に権限を 1 つも持たない間は、利用者には先に `42501` を返す。
    let copy_in = "COPY s.w (id, n) FROM STDIN";
    let denied = w.core.begin_copy(&ctx(), &w.session(READER), copy_in);
    assert_eq!(
        denied.map(|_| ()).map_err(|e| code(&e)),
        Err("42501".to_string())
    );
    w.owner("GRANT SELECT ON s.base TO cols");
    for view in ["v_plain", "s.w"] {
        for role in EXECUTORS {
            let sql = format!("COPY {view} (id, n) FROM STDIN");
            let got = w
                .core
                .begin_copy(&ctx(), &w.session(role), &sql)
                .map(|_| "ok".to_string())
                .unwrap_or_else(|e| code(&e));
            assert_eq!(got, "42P01", "{sql}");
        }
    }
}

/// 明示トランザクションの書き込みは、書く時点の状態で判定する。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn writes_in_a_transaction_are_judged_when_they_write() {
    let w = world("sql40-vown-write-time");
    schema(&w);
    w.owner("ALTER VIEW s.w OWNER TO cols");
    w.owner("GRANT SELECT ON s.base TO cols");
    let run = |role: u64, route: Route, sql: &str| {
        attach(&w);
        let mut s = w.session(role);
        let mut t = w.core.new_session_transaction();
        w.core
            .execute_sql_in_txn(&ctx(), &mut s, &mut t, "BEGIN")
            .expect("BEGIN");
        detach(&w, sql, true);
        let got = show(match route {
            Route::Simple => w.core.execute_sql_in_txn(&ctx(), &mut s, &mut t, sql),
            Route::Extended => prepared(&w.core, &mut s, &mut t, sql),
        });
        let _ = w
            .core
            .execute_sql_in_txn(&ctx(), &mut s, &mut t, "ROLLBACK");
        detach(&w, sql, false);
        got
    };
    let mut bad = Vec::new();
    for want in ["42501", "ok"] {
        for (sql, _) in WRITES {
            for role in EXECUTORS {
                for route in [Route::Simple, Route::Extended] {
                    let got = run(role, route, sql);
                    // `MERGE` は `BEGIN` の時点のカタログで束縛し、`INSTEAD OF` のトリガーを持つビューを受理しない。権限の判定は、
                    // それより先に、トリガーによらず表への書き込みの権限を求める。
                    let merge = sql.starts_with("MERGE") && want == "ok";
                    let want = if merge { "0A000" } else { want };
                    if !got.starts_with(want) {
                        bad.push(format!("{role} {route:?} {sql}: {got}, want {want}"));
                    }
                }
            }
        }
        w.owner("GRANT INSERT, UPDATE, DELETE ON s.base TO cols");
    }
    assert!(bad.is_empty(), "{} {bad:#?}", bad.len());
}

/// 自動コミットの書き込みは、書き込みのトランザクションの中で判定する。
#[test]
fn autocommit_writes_are_judged_in_the_write_transaction() {
    let w = world("sql40-vown-write-auto");
    schema(&w);
    w.owner("ALTER VIEW s.w OWNER TO cols");
    w.owner("GRANT SELECT ON s.base TO cols");
    let rows = || w.run(OWNER, "SELECT id, n FROM s.base ORDER BY id");
    let was = rows();
    // 準備の時点だけ、表への書き込みの権限が足りるようにする。`MERGE` はトリガーでは動かないので、所有者に権限を付けておく。
    let writes = "INSERT, UPDATE, DELETE ON s.base";
    let run = |role: u64, sql: &str, granted: bool| {
        let merge = sql.starts_with("MERGE");
        if !merge {
            attach(&w);
        } else if !granted {
            w.owner(&format!("GRANT {writes} TO cols"));
        }
        let mut s = w.session(role);
        let mut t = w.core.new_session_transaction();
        let p = Arc::new(
            w.core
                .parse_sql_prepared_with_declared_in_txn(&s, &t, sql, &[])
                .expect(sql),
        );
        let r = w.core.refresh_prepared_in_txn(&s, &t, &p).expect(sql);
        let b = w.core.bind_refreshed_in_txn(&s, &t, &r, &[]).expect(sql);
        if !merge {
            detach(&w, sql, true);
        } else if !granted {
            w.owner(&format!("REVOKE {writes} FROM cols"));
        }
        let got = show(w.core.execute_parsed_in_txn(&ctx(), &mut s, &mut t, &b));
        if !merge {
            detach(&w, sql, false);
        }
        got
    };
    let mut bad = Vec::new();
    for (sql, _) in WRITES {
        for role in EXECUTORS {
            let got = run(role, sql, false);
            if got != "42501" {
                bad.push(format!("{role} {sql}: {got}"));
            }
        }
    }
    assert!(bad.is_empty(), "{} {bad:#?}", bad.len());
    assert_eq!(rows(), was);
    w.owner("GRANT INSERT, UPDATE, DELETE ON s.base TO cols");
    for (sql, _) in WRITES {
        let got = run(READER, sql, true);
        assert!(got.starts_with("ok"), "{sql}: {got}");
        w.owner("DELETE FROM s.base");
        w.owner("INSERT INTO s.base (id, n) VALUES (1, 5)");
    }
}

/// ロールに束縛しない運用者のセッション。作った物に所有者の記録が残らない。
fn unbound() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant("tenant-a"));
    s
}

/// 所有者の記録が無いビューの内側にある、所有者のあるビューも判定する。
#[test]
fn a_view_below_one_without_an_owner_is_judged() {
    let w = world("sql40-vown-below-ownerless");
    let go = |sql: &str| {
        let got = show(w.core.execute_sql_in_session(&ctx(), &mut unbound(), sql));
        assert!(got.starts_with("ok"), "{sql}: {got}");
    };
    go("CREATE VIEW free_1 AS SELECT id, s, n FROM v_plain");
    go("CREATE VIEW free_2 AS SELECT id, s, n FROM free_1");
    go("CREATE VIEW free_3 AS (SELECT id FROM free_2) UNION (SELECT v FROM mine)");
    go("CREATE VIEW free_4 AS SELECT id FROM free_2");
    w.owner("GRANT SELECT ON free_4 TO reader");
    // 入れ子の深さの上限は、所有者の記録の有無によらない。
    let deeper = "CREATE VIEW free_5 AS SELECT id FROM free_4";
    assert_eq!(
        show(
            w.core
                .execute_sql_in_session(&ctx(), &mut unbound(), deeper)
        ),
        "54000"
    );
    for v in ["free_1", "free_2", "free_3"] {
        w.owner(&format!("GRANT SELECT, UPDATE ON {v} TO reader"));
    }
    w.owner("GRANT INSERT, DELETE ON free_1 TO reader");
    w.owner("GRANT INSERT, DELETE ON free_2 TO reader");
    let forms = [
        "SELECT id FROM free_1",
        "SELECT id FROM free_2",
        "SELECT id FROM free_3",
        "SELECT id FROM free_4",
        "SELECT v FROM mine WHERE v IN (SELECT id FROM free_1)",
        "INSERT INTO free_1 (id, s, n) VALUES (9, 'a', 1)",
        "UPDATE free_2 SET n = 7 WHERE id = 1",
        "DELETE FROM free_2 WHERE id = 1",
        "LOCK TABLE free_1 IN ACCESS SHARE MODE",
        "LOCK TABLE free_2 IN ACCESS SHARE MODE",
        "LOCK TABLE free_3 IN ACCESS SHARE MODE",
    ];
    let round = |want: &str, when: &str| {
        let mut bad = Vec::new();
        for role in EXECUTORS {
            for sql in forms {
                for route in [Route::Simple, Route::Extended] {
                    // 拡張クエリの Describe は、この形の部分クエリを受理しない。
                    if route == Route::Extended && sql.contains("IN (SELECT") {
                        continue;
                    }
                    let got = w.run_tx(role, route, &[sql.to_string()]);
                    if !got.starts_with(want) {
                        bad.push(format!("{role} {route:?} {sql}: {got}, want {want}"));
                    }
                }
            }
        }
        assert!(bad.is_empty(), "{when}: {bad:#?}");
    };
    round("ok", "the table owner owns the inner view");
    w.owner("ALTER VIEW v_plain OWNER TO cols");
    round("42501", "the owner of the inner view has nothing");
    w.owner("GRANT SELECT, INSERT, UPDATE, DELETE ON closed TO cols");
    round("ok", "granted");
}

/// 束縛で解析し直した文は、準備の後に何度作り直されていても、実行する本文を判定する。
#[test]
fn the_body_expanded_at_bind_is_judged_at_execute() {
    let w = world("sql40-vown-bind-body");
    w.owner("CREATE VIEW v_moving AS SELECT id FROM open");
    w.owner("GRANT SELECT ON v_moving TO reader");
    let replace = |table: &str| {
        w.owner(&format!(
            "CREATE OR REPLACE VIEW v_moving AS SELECT id FROM {table}"
        ));
        w.owner("ALTER VIEW v_moving OWNER TO cols");
    };
    for sql in [
        "SELECT id FROM v_moving WHERE id > $1",
        "SELECT count(*) FROM v_moving WHERE id > $1",
    ] {
        for role in EXECUTORS {
            replace("open");
            w.owner("GRANT SELECT ON open TO cols");
            w.owner("GRANT SELECT ON closed TO cols");
            let s = w.session(role);
            let t = w.core.new_session_transaction();
            let p = Arc::new(
                w.core
                    .parse_sql_prepared_with_declared_in_txn(&s, &t, sql, &[])
                    .expect(sql),
            );
            replace("closed");
            let r = w.core.refresh_prepared_in_txn(&s, &t, &p).expect(sql);
            let b = w
                .core
                .bind_refreshed_in_txn(&s, &t, &r, &[Some(b"0".to_vec())])
                .expect(sql);
            let check = || {
                w.core
                    .recheck_prepared_read_privileges_in_txn(&s, &t, &r, &b)
                    .map(|()| "ok".to_string())
                    .unwrap_or_else(|e| code(&e))
            };
            assert_eq!(check(), "ok", "{role} {sql}");
            replace("open");
            assert_eq!(check(), "ok", "{role} {sql}");
            w.owner("REVOKE SELECT ON closed FROM cols");
            assert_eq!(check(), "42501", "{role} {sql}");
            // wire の Execute は、この判定を通った文だけを実行する。
            let identity = w
                .core
                .prepared_relation_identity_in_txn(&s, &t, &r)
                .expect(sql);
            let point = w.core.open_autocommit_read_point(&s, &t).expect(sql);
            let gate = w
                .core
                .check_prepared_before_execute_at(&s, &t, &r, &b, &identity, &point);
            assert_eq!(
                gate.map_err(|e| code(&e)),
                Err("42501".to_string()),
                "{role} {sql}"
            );
        }
    }
}

/// 明示トランザクションの読み取りは、簡易クエリでも拡張クエリでも、`BEGIN` の時点に加えて最新の状態でも判定する。
/// 書き込みは最新の状態で判定する。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn a_transaction_reads_at_begin_and_writes_at_the_latest_state() {
    let w = world("sql40-vown-tx-time");
    w.owner("GRANT INSERT, UPDATE, DELETE ON v_plain TO reader");
    for role in EXECUTORS {
        let mut s = w.session(role);
        let mut t = w.core.new_session_transaction();
        let read = "SELECT id FROM v_plain";
        let begin = "BEGIN";
        let simple = |s: &mut SessionState, t: &mut _, sql: &str| {
            show(w.core.execute_sql_in_txn(&ctx(), s, t, sql))
        };
        assert!(simple(&mut s, &mut t, begin).starts_with("ok"));
        w.owner("ALTER VIEW v_plain OWNER TO cols");
        assert_eq!(simple(&mut s, &mut t, read), "42501", "{role}");
        assert_eq!(answer(&w, role, read), "42501", "{role}");
        assert!(simple(&mut s, &mut t, "ROLLBACK").starts_with("ok"));
        w.owner("ALTER VIEW v_plain OWNER TO own");
        assert!(simple(&mut s, &mut t, begin).starts_with("ok"));
        w.owner("ALTER VIEW v_plain OWNER TO cols");
        assert_eq!(show(prepared(&w.core, &mut s, &mut t, read)), "42501");
        assert!(simple(&mut s, &mut t, "ROLLBACK").starts_with("ok"));
        // 最初の書き込みの後は、簡易クエリの読み取りも最新の状態で判定する。
        w.owner("ALTER VIEW v_plain OWNER TO own");
        assert!(simple(&mut s, &mut t, begin).starts_with("ok"));
        w.owner("ALTER VIEW v_plain OWNER TO cols");
        let first = "UPDATE mine SET v = 5 WHERE v = 1";
        assert!(simple(&mut s, &mut t, first).starts_with("ok"), "{role}");
        assert_eq!(simple(&mut s, &mut t, read), "42501", "{role}");
        assert!(simple(&mut s, &mut t, "ROLLBACK").starts_with("ok"));
        for sql in [
            "INSERT INTO v_plain (id, s, n) VALUES (9, 'a', 1)",
            "UPDATE v_plain SET n = 7 WHERE id = 1",
            "DELETE FROM v_plain WHERE id = 1",
        ] {
            w.owner("ALTER VIEW v_plain OWNER TO own");
            assert!(simple(&mut s, &mut t, begin).starts_with("ok"));
            w.owner("ALTER VIEW v_plain OWNER TO cols");
            assert_eq!(simple(&mut s, &mut t, sql), "42501", "{role} {sql}");
            assert!(simple(&mut s, &mut t, "ROLLBACK").starts_with("ok"));
        }
        w.owner("ALTER VIEW v_plain OWNER TO own");
    }
    // 自分のトランザクションの中で変えた所有者・付与は、書き込みの判定にも効く。
    let write = "UPDATE v_plain SET n = 7 WHERE id = 1";
    let to_cols = "ALTER VIEW v_plain OWNER TO cols";
    let grant = "GRANT SELECT, UPDATE ON closed TO cols";
    let go = |sqls: &[&str]| {
        let all: Vec<String> = sqls.iter().map(|s| s.to_string()).collect();
        w.run_tx(OWNER, Route::Simple, &all)
    };
    assert_eq!(go(&[to_cols, write]), "42501");
    // 占有を取った文の判定を、同じトランザクションの後の文には使わない。
    let merge =
        "MERGE INTO v_plain USING mine ON v_plain.id = mine.v WHEN MATCHED THEN UPDATE SET n = 7";
    for write in [write, "DELETE FROM v_plain WHERE id = 1", merge] {
        assert!(go(&[write, write]).starts_with("ok"), "{write}");
        assert_eq!(go(&[write, to_cols, write]), "42501", "{write}");
    }
    w.owner(to_cols);
    assert_eq!(go(&[write]), "42501");
    // 権限の判定を通った後、権限を変えた Tx の中のビューへの書き込みは未対応として拒否する（判定はその前）。
    assert_eq!(go(&[grant, write]), "0A000");
}

/// `SET ROLE` で切り替えた主体も、ビューの権限は切り替えた先のロールで、本文の表の権限はビューの所有者で判定する。
#[test]
fn a_switched_role_does_not_change_whose_privileges_the_body_needs() {
    let w = world("sql40-vown-set-role");
    for sql in [
        "GRANT cols TO mid",
        "GRANT own TO mid",
        "GRANT mid TO own",
        "ALTER VIEW v_agg OWNER TO cols",
        "GRANT SELECT ON v_agg TO own",
        "GRANT SELECT ON closed TO mid",
    ] {
        // `own` と `mid` は互いのメンバーになれない。
        if sql == "GRANT mid TO own" {
            assert_eq!(answer(&w, OWNER, sql), "0LP01");
        } else {
            w.owner(sql);
        }
    }
    let go = |role: u64, sqls: &[&str]| {
        let all: Vec<String> = sqls.iter().map(|s| s.to_string()).collect();
        w.run_tx(role, Route::Simple, &all)
    };
    let (own_view, cols_view) = ("SELECT id FROM v_plain", "SELECT id FROM v_agg");
    for to in ["cols", "own"] {
        let set = format!("SET ROLE {to}");
        // 所有者が表を持つビューは読める。切り替え先が表を読めなくてもよい。
        let got = go(MID, &[&set, own_view]);
        assert!(got.starts_with("ok"), "{to}: {got}");
        // 切り替える前のロール（`mid`）と切り替え先が表を読めても、所有者の不足は埋まらない。
        assert_eq!(go(MID, &[&set, cols_view]), "42501", "{to}");
    }
    w.owner("GRANT SELECT ON closed TO cols");
    let got = go(MID, &["SET ROLE own", cols_view]);
    assert!(got.starts_with("ok"), "{got}");
}

/// ビューを所有するロールは削除できないので、所有者のいないビューは増えない。所有者を変えた後は、新しい所有者で判定する。
#[test]
fn a_role_that_owns_a_view_cannot_be_dropped() {
    let w = world("sql40-vown-drop-role");
    w.owner("GRANT SELECT ON closed TO mid");
    w.owner("ALTER VIEW v_plain OWNER TO mid");
    let read = "SELECT id FROM v_plain";
    assert_eq!(answer(&w, READER, read), "ok");
    assert_eq!(answer(&w, OWNER, "DROP ROLE mid"), "2BP01");
    w.owner("REVOKE SELECT ON closed FROM mid");
    assert_eq!(answer(&w, OWNER, "DROP ROLE mid"), "2BP01");
    assert_eq!(answer(&w, READER, read), "42501");
    w.owner("ALTER VIEW v_plain OWNER TO own");
    w.owner("DROP ROLE mid");
    assert_eq!(answer(&w, READER, read), "ok");
}

/// 問い合わせの `WITH`・`LATERAL`・派生表の中で読むビューも判定する。ビュー・マテリアライズドビュー・`CREATE TABLE AS` の本文の
/// うち作れない形は、作れないことを固定する。作れるようにするときは、本文の判定の試験に置き換える。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn views_read_inside_other_query_shapes_are_judged() {
    let w = world("sql40-vown-shapes");
    let reads = [
        "WITH c AS (SELECT id FROM v_plain) SELECT id FROM c",
        "WITH c AS (SELECT id FROM v_plain), d AS (SELECT id FROM c) SELECT count(*) FROM d",
        "SELECT count(*) FROM (SELECT id FROM v_plain) d",
    ];
    let creates = [
        (
            "TABLE",
            "WITH c AS (SELECT id FROM v_plain) SELECT id FROM c",
        ),
        (
            "TABLE",
            "(SELECT id FROM v_plain) UNION (SELECT v FROM mine)",
        ),
        (
            "TABLE",
            "WITH c AS (SELECT id FROM v_plain) SELECT id FROM c LIMIT 5",
        ),
        (
            "MATERIALIZED VIEW",
            "(SELECT id FROM v_plain) UNION (SELECT v FROM mine)",
        ),
        (
            "MATERIALIZED VIEW",
            "WITH c AS (SELECT id FROM v_plain) SELECT id FROM c LIMIT 5",
        ),
    ];
    let round = |want: &str| {
        let mut bad = Vec::new();
        for role in EXECUTORS {
            for sql in reads {
                let got = answer(&w, role, sql);
                if got != want {
                    bad.push(format!("{role} {sql}: {got}, want {want}"));
                }
            }
        }
        for (kind, body) in creates {
            let sql = format!("CREATE {kind} made AS {body}");
            let got = answer(&w, OWNER, &sql);
            if got == "ok" {
                w.owner(&format!("DROP {kind} made"));
            }
            if got != want {
                bad.push(format!("{sql}: {got}, want {want}"));
            }
        }
        assert!(bad.is_empty(), "{bad:#?}");
    };
    round("ok");
    // 作った後の `REFRESH` も、`WITH` の中で読むビューを判定する。
    w.owner("CREATE MATERIALIZED VIEW kept AS WITH c AS (SELECT id FROM v_plain) SELECT id FROM c LIMIT 5");
    let refresh = "REFRESH MATERIALIZED VIEW kept";
    assert_eq!(answer(&w, OWNER, refresh), "ok");
    w.owner("ALTER VIEW v_plain OWNER TO cols");
    round("42501");
    assert_eq!(answer(&w, OWNER, refresh), "42501");
    w.owner("GRANT SELECT ON closed TO cols");
    round("ok");
    for body in [
        "WITH c AS (SELECT id FROM closed) SELECT id FROM c",
        "SELECT m.v AS id FROM mine m JOIN LATERAL (SELECT id FROM closed WHERE closed.id = m.v) x ON true",
        "SELECT id FROM (SELECT id FROM closed) d",
    ] {
        for kind in ["VIEW", "MATERIALIZED VIEW"] {
            let sql = format!("CREATE {kind} made AS {body}");
            assert_eq!(answer(&w, OWNER, &sql), "42601", "{sql}");
        }
    }
    let lateral = "SELECT m.v FROM mine m JOIN LATERAL (SELECT id FROM v_plain WHERE v_plain.id = m.v) x ON true";
    assert_eq!(answer(&w, OWNER, lateral), "0A000");
    for sub in [
        "SELECT v FROM mine WHERE v IN (SELECT id FROM v_plain)",
        "SELECT v FROM mine WHERE v IN (SELECT id FROM v_plain LIMIT 5) LIMIT 5",
        "SELECT v FROM mine WHERE EXISTS (SELECT id FROM v_plain) LIMIT 5",
        "SELECT v FROM mine WHERE v = (SELECT max(id) FROM v_plain) LIMIT 5",
        "SELECT v, (SELECT max(id) FROM v_plain) AS m FROM mine LIMIT 5",
        "WITH c AS (SELECT v FROM mine WHERE v IN (SELECT id FROM v_plain LIMIT 5) LIMIT 5) SELECT v FROM c",
        "WITH c AS (SELECT id FROM v_plain) SELECT v FROM mine WHERE v IN (SELECT id FROM c) LIMIT 5",
        "SELECT id FROM v_sub",
    ] {
        for kind in ["TABLE", "MATERIALIZED VIEW"] {
            let sql = format!("CREATE {kind} made AS {sub}");
            assert_eq!(answer(&w, OWNER, &sql), "42601", "{sql}");
        }
    }
    // システムカタログとマテリアライズドビューを読むビューは作れないので、表でないことを理由に拒否する形は無い。
    w.owner("CREATE MATERIALIZED VIEW stored AS SELECT id FROM closed");
    for (body, want) in [
        ("SELECT table_name FROM information_schema.tables", "0A000"),
        ("SELECT relname FROM pg_catalog.pg_class", "0A000"),
        ("SELECT id FROM stored", "42P01"),
    ] {
        let sql = format!("CREATE VIEW made AS {body}");
        assert_eq!(answer(&w, OWNER, &sql), want, "{sql}");
    }
}

/// 書き込みの途中のエラーより先に、権限の不足を返す。
#[test]
fn a_missing_privilege_is_reported_before_errors_of_the_write() {
    let w = world("sql40-vown-write-order");
    schema(&w);
    for sql in [
        "CREATE VIEW s.k AS SELECT max(n) AS n FROM s.base",
        "GRANT INSERT ON s.k TO reader",
        "ALTER VIEW s.k OWNER TO cols",
    ] {
        w.owner(sql);
    }
    // 集計のビューには、トリガーが無ければ書き込めない。
    let sql = "INSERT INTO s.k (n) VALUES (1)";
    let run = |role: u64| {
        w.owner("CREATE TRIGGER gk INSTEAD OF INSERT ON s.k FOR EACH ROW EXECUTE FUNCTION s.tg()");
        let mut s = w.session(role);
        let mut t = w.core.new_session_transaction();
        w.core
            .execute_sql_in_txn(&ctx(), &mut s, &mut t, "BEGIN")
            .expect("BEGIN");
        let mut auto = w.session(role);
        let mut none = w.core.new_session_transaction();
        let p = Arc::new(
            w.core
                .parse_sql_prepared_with_declared_in_txn(&auto, &none, sql, &[])
                .expect(sql),
        );
        let b = w
            .core
            .bind_refreshed_in_txn(&auto, &none, &p, &[])
            .expect(sql);
        w.owner("DROP TRIGGER gk ON s.k");
        let parsed = w
            .core
            .execute_parsed_in_txn(&ctx(), &mut auto, &mut none, &b);
        [
            show(parsed),
            show(w.core.execute_sql_in_txn(&ctx(), &mut s, &mut t, sql)),
        ]
    };
    for role in EXECUTORS {
        assert_eq!(run(role), ["42501", "42501"], "{role}");
    }
    w.owner("GRANT INSERT ON s.base TO cols");
    for role in EXECUTORS {
        assert_eq!(run(role), ["55000", "55000"], "{role}");
    }
}

/// トリガーの本体と `DO` の中の、ビューへの書き込みも同じ判定を通る。
#[test]
fn writes_through_a_view_inside_bodies_are_judged() {
    let w = world("sql40-vown-write-bodies");
    schema(&w);
    w.owner("CREATE TABLE s.fired (id BIGINT PRIMARY KEY)");
    w.owner("GRANT INSERT ON s.fired TO reader");
    w.owner("GRANT INSERT, UPDATE, DELETE ON v_plain TO reader");
    w.owner("ALTER VIEW v_plain OWNER TO cols");
    for (body, needs) in [
        (
            "INSERT INTO v_plain (id, s, n) VALUES (9, 'a', 1);",
            "INSERT",
        ),
        ("UPDATE v_plain SET n = 7 WHERE id = 1;", "SELECT, UPDATE"),
        ("DELETE FROM v_plain WHERE id = 1;", "SELECT, DELETE"),
    ] {
        w.owner(&format!("CREATE OR REPLACE FUNCTION s.fb() RETURNS trigger LANGUAGE plpgsql AS $q$ BEGIN {body} RETURN NEW; END $q$"));
        w.owner("GRANT EXECUTE ON FUNCTION s.fb() TO reader");
        w.owner("CREATE TRIGGER g BEFORE INSERT ON s.fired FOR EACH ROW EXECUTE FUNCTION s.fb()");
        let forms = [
            "INSERT INTO s.fired (id) VALUES (1)".to_string(),
            format!("DO $q$ BEGIN {body} END $q$"),
        ];
        for role in EXECUTORS {
            for sql in &forms {
                let go = || w.run_tx(role, Route::Simple, std::slice::from_ref(sql));
                assert_eq!(go(), "42501", "{role} {sql}");
                w.owner(&format!("GRANT {needs} ON closed TO cols"));
                let got = go();
                assert!(got.starts_with("ok"), "{role} {sql}: {got}");
                w.owner("REVOKE ALL ON closed FROM cols");
            }
        }
        w.owner("DROP TRIGGER g ON s.fired");
    }
}

/// 本文が読む物を集め切れないビューは、所有者の記録が無くても拒否する（内側のビューを見落とさない）。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn a_view_whose_body_cannot_be_listed_is_refused() {
    let w = world("sql40-vown-unlisted");
    let made = "CREATE VIEW odd AS SELECT count(*) FILTER (WHERE id IN (SELECT d.v FROM (SELECT v FROM mine) d)) AS c FROM closed";
    let got = show(w.core.execute_sql_in_session(&ctx(), &mut unbound(), made));
    assert!(got.starts_with("ok"), "{got}");
    w.owner("GRANT SELECT ON odd TO reader");
    // 実行の段も、この形の本文は受理しない。
    let read = "SELECT c FROM odd";
    assert_eq!(
        show(w.core.execute_sql_in_session(&ctx(), &mut unbound(), read)),
        "42601"
    );
    let lock = "LOCK TABLE odd IN ACCESS SHARE MODE".to_string();
    for role in EXECUTORS {
        let got = w.run_tx(role, Route::Simple, std::slice::from_ref(&lock));
        assert_eq!(got, "42501", "{role}");
    }
}

/// 主体を取らない束縛（`bind_prepared`）が展開した本文も、占有を取る文の実行が判定する。束縛の後に定義が戻った文は、
/// 権限があれば定義の照合が `40001` にする。
#[test]
fn the_body_expanded_by_the_public_bind_is_judged_at_execute() {
    let w = world("sql40-vown-public-bind");
    w.owner("GRANT INSERT ON mine TO reader");
    let replace = |table: &str| {
        w.owner(&format!(
            "CREATE OR REPLACE VIEW v_moving AS SELECT id FROM {table}"
        ));
        w.owner("ALTER VIEW v_moving OWNER TO cols");
    };
    replace("open");
    w.owner("GRANT SELECT, UPDATE ON v_moving TO reader");
    w.owner("GRANT SELECT, UPDATE ON open TO cols");
    for role in EXECUTORS {
        for sql in [
            "INSERT INTO mine (v) SELECT id + 100 FROM v_moving",
            "SELECT id FROM v_moving FOR UPDATE",
        ] {
            for (granted, reverted, want) in [
                (false, true, "42501"),
                (false, false, "42501"),
                (true, true, "40001"),
                (true, false, "ok"),
            ] {
                w.owner("REVOKE ALL ON closed FROM cols");
                if granted {
                    w.owner("GRANT SELECT, UPDATE ON closed TO cols");
                }
                replace("open");
                let mut s = w.session(role);
                let p = w
                    .core
                    .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
                    .expect(sql);
                replace("closed");
                let b = w.core.bind_prepared(&p, &[]).expect(sql);
                if reverted {
                    replace("open");
                }
                let mut t = w.core.new_session_transaction();
                let run = |s: &mut SessionState, t: &mut _, sql: &str| {
                    show(w.core.execute_sql_in_txn(&ctx(), s, t, sql))
                };
                assert!(run(&mut s, &mut t, "BEGIN").starts_with("ok"));
                let got = show(
                    w.core
                        .execute_prepared_in_txn(&ctx(), &mut s, &mut t, &p, &b),
                );
                assert!(
                    got.starts_with(want),
                    "{role} {sql} {reverted}: {got}, want {want}"
                );
                assert!(run(&mut s, &mut t, "ROLLBACK").starts_with("ok"));
            }
        }
    }
}
