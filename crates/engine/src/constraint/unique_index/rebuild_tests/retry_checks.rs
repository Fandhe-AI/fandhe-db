//! 作り直しの後にやり直す準備済み文が、portal の初回の Execute と同じ判定を受けることの試験（TABLE-16、
//! Issue #4661。設計記録: `docs/design/unique-index-split-rebuild.md`）。
//!
//! 同じ変更を「Bind と初回の Execute の間」と「作り直しの途中」に入れ、答えが一致することを固定する。もう 1 つは、
//! 権限とポリシーの判定より先に作り直しを始めないこと。

use super::rename::*;
use super::resume::*;
use super::*;
use crate::core::AutocommitReadPoint;
use crate::sql::transaction::SessionTransaction;
use std::path::PathBuf;
use std::sync::Arc;

const INSERT_FROM_VIEW: &str = "INSERT INTO s.tx (id, a) SELECT id, a FROM s.vw";

/// SCHEMA の中の表 `s.tx`（索引なし・大きい）と、1 行を返すビュー `s.vw`、書ける `ALICE` を持つ DB。
fn schema_fixture(label: &str, build_index: bool) -> (CleanupGuard, PathBuf) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let rows: Vec<String> = (1..=ROWS).map(|i| format!("({i}, {i}, 1)")).collect();
    run(
        &path,
        &[
            "CREATE SCHEMA s",
            "CREATE TABLE s.tx (id INT PRIMARY KEY, a INT UNIQUE, c INT)",
            &format!("INSERT INTO s.tx (id, a, c) VALUES {}", rows.join(", ")),
            "CREATE TABLE s.src (id INT PRIMARY KEY, a INT)",
            "INSERT INTO s.src (id, a) VALUES (900, 900)",
            "CREATE VIEW s.vw AS SELECT id, a FROM s.src",
            "CREATE TABLE ux (id INT PRIMARY KEY)",
        ],
    );
    if !build_index {
        delete_every_index_table(&path);
    }
    with_roles(&EngineCore::open(&path).expect("open"));
    let core = EngineCore::open(&path).expect("open");
    for sql in GRANTS {
        as_role(&core, ADMIN, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    (guard, path)
}

const GRANTS: [&str; 3] = [
    "GRANT USAGE ON SCHEMA s TO alice",
    "GRANT INSERT, SELECT ON s.tx TO alice",
    "GRANT SELECT ON s.vw TO alice",
];

fn apply(core: &EngineCore, change: &[&str]) {
    for sql in change {
        as_role(core, ADMIN, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

/// wire の portal と同じ手順（Bind で同一性を記録 → `before_execute` → 実行の直前の検査 → Execute）。
/// `section` なら Sync 区間の最初の文として実行し、確定する。
fn portal(
    core: &EngineCore,
    role: Option<u64>,
    section: bool,
    before_execute: impl FnOnce(),
) -> Result<(), String> {
    let (ctx, mut session) = match role {
        Some(role) => role_session(role),
        None => {
            let (ctx, _) = role_session(ADMIN);
            let mut session = SessionState::default();
            assert!(session.bind_resolution_tenant("t1"));
            (ctx, session)
        }
    };
    let code = |e: crate::sql::allowlist::SqlSurfaceError| e.wire_code().to_string();
    let mut txn: SessionTransaction<'_> = core.new_session_transaction();
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(&session, INSERT_FROM_VIEW, &[])
        .expect("parse");
    let identity = core
        .prepared_relation_identity_in_txn(&session, &txn, &prepared)
        .expect("identity");
    let parsed = core
        .bind_prepared_in_txn(&session, &txn, &prepared, &[])
        .expect("bind");
    before_execute();
    if section {
        assert!(core
            .begin_sync_section_transaction(&mut txn, &session, &parsed)
            .expect("begin"));
    }
    if role.is_some() {
        let point = core
            .open_autocommit_read_point(&session, &txn)
            .expect("point");
        core.check_prepared_before_execute_at(
            &session, &txn, &prepared, &parsed, &identity, &point,
        )
        .map_err(code)?;
    }
    core.execute_prepared_in_txn_with_identity_at(
        &ctx,
        &mut session,
        &mut txn,
        &prepared,
        &parsed,
        None,
        Some(&identity),
        AutocommitReadPoint::empty(),
    )
    .map_err(code)?;
    if section {
        txn.commit_implicit(&mut session).map_err(code)?;
    }
    Ok(())
}

fn rows_of(core: &EngineCore, sql: &str) -> usize {
    let (ctx, mut admin) = role_session(ADMIN);
    match core.execute_sql_in_session(&ctx, &mut admin, sql) {
        Ok(crate::sql::SqlOutcome::Query(found)) => found.rows.len(),
        other => panic!("{other:?}"),
    }
}

// intentional: docs/design/unique-index-split-rebuild.md
/// 作り直しの途中の変更に対するやり直しの答えは、同じ変更の後の初回の Execute と同じ。
#[test]
fn a_retry_gives_the_same_answer_as_a_first_execute_after_the_same_change() {
    const RECREATE_TABLE: [&str; 3] = [
        "DROP TABLE s.tx",
        "CREATE TABLE s.tx (id INT PRIMARY KEY, a INT UNIQUE, c INT)",
        "GRANT INSERT, SELECT ON s.tx TO alice",
    ];
    const RETYPE_TABLE: [&str; 3] = [
        "DROP TABLE s.tx",
        "CREATE TABLE s.tx (id INT PRIMARY KEY, a DATE UNIQUE)",
        "GRANT INSERT, SELECT ON s.tx TO alice",
    ];
    const RECREATE_VIEW: [&str; 3] = [
        "DROP VIEW s.vw",
        "CREATE VIEW s.vw AS SELECT id, a FROM s.src",
        "GRANT SELECT ON s.vw TO alice",
    ];
    const REPLACE_VIEW: [&str; 3] = [
        "DROP VIEW s.vw",
        "CREATE VIEW s.vw AS SELECT id, a FROM s.src WHERE id < 0",
        "GRANT SELECT ON s.vw TO alice",
    ];
    // 上の 2 つに、作り直したビューの所有者（`admin_r`）が本文の表を読める権限を足した形。
    const OWNED_RECREATE_VIEW: [&str; 4] = [
        RECREATE_VIEW[0],
        RECREATE_VIEW[1],
        RECREATE_VIEW[2],
        "GRANT SELECT ON s.src TO admin_r",
    ];
    const OWNED_REPLACE_VIEW: [&str; 4] = [
        REPLACE_VIEW[0],
        REPLACE_VIEW[1],
        REPLACE_VIEW[2],
        "GRANT SELECT ON s.src TO admin_r",
    ];
    // 権限を同一性（`0A000`）より先に判定する。
    let changes: [(&[&str], Result<(), &str>); 16] = [
        (&[], Ok(())),
        (&["REVOKE USAGE ON SCHEMA s FROM alice"], Err("42501")),
        (&["REVOKE INSERT ON s.tx FROM alice"], Err("42501")),
        (&["REVOKE SELECT ON s.vw FROM alice"], Err("42501")),
        (&REPLACE_VIEW, Err("42501")),
        (&RECREATE_VIEW, Err("42501")),
        (&OWNED_REPLACE_VIEW, Err("0A000")),
        (&OWNED_RECREATE_VIEW, Err("0A000")),
        // 表は名前で引くので、作り直しても定義が合えば書ける（初回の Execute も同じ）。
        (&RECREATE_TABLE, Ok(())),
        (&RETYPE_TABLE, Err("42804")),
        (&["DROP TABLE s.tx"], Err("42P01")),
        (
            &[
                "CREATE POLICY p ON s.tx USING (true) WITH CHECK (a < 900)",
                "ALTER TABLE s.tx ENABLE ROW LEVEL SECURITY",
            ],
            Err("42501"),
        ),
        (&["ALTER TABLE s.tx ADD COLUMN d INT DEFAULT 5"], Ok(())),
        (&["ALTER TABLE s.tx DROP COLUMN c"], Ok(())),
        (
            &["ALTER TABLE s.tx ALTER COLUMN c SET NOT NULL"],
            Err("23502"),
        ),
        (&["ALTER TABLE s.tx ALTER COLUMN a TYPE BIGINT"], Ok(())),
    ];
    let mut wrong = Vec::new();
    for section in [false, true] {
        for (change, expected) in &changes {
            let expected = expected.map_err(str::to_string);
            let (_g, path) = schema_fixture("uniq-retry-first", true);
            let core = EngineCore::open(&path).expect("open");
            let first = portal(&core, Some(ALICE), section, || apply(&core, change));

            let (_g, path) = schema_fixture("uniq-retry-again", false);
            let core = Arc::new(open_limited(&path));
            let owned: Vec<String> = change.iter().map(|s| s.to_string()).collect();
            on_step(&core, move |core, step| {
                if step == 3 {
                    let change: Vec<&str> = owned.iter().map(String::as_str).collect();
                    apply(core, &change);
                }
            });
            let retried = portal(&core, Some(ALICE), section, || ());
            core.storage_handle().set_sync_hook(None);
            if (&first, &retried) != (&expected, &expected) {
                wrong.push(format!(
                    "section: {section}, {change:?}: {first:?}, {retried:?}"
                ));
                continue;
            }
            if !change.contains(&"DROP TABLE s.tx") {
                let written = rows_of(&core, "SELECT id FROM s.tx WHERE id = 900 LIMIT 5");
                assert_eq!(written, usize::from(expected.is_ok()), "{change:?}");
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// intentional: docs/design/unique-index-split-rebuild.md
/// 権限を強制しないセッションでも、作り直しの間に置き換わったビュー・表に対して、古い解析結果で書かない。
#[test]
fn a_session_without_privileges_does_not_retry_a_stale_statement() {
    for change in [
        vec![
            "DROP VIEW s.vw",
            "CREATE VIEW s.vw AS SELECT id, a FROM s.src WHERE id < 0",
        ],
        vec!["DROP TABLE s.tx"],
    ] {
        let label = format!("{change:?}");
        let (_g, path) = schema_fixture("uniq-retry-unbound", false);
        let core = Arc::new(open_limited(&path));
        on_step(&core, move |core, step| {
            if step == 3 {
                apply(core, &change);
            }
        });
        let result = portal(&core, None, false, || ());
        core.storage_handle().set_sync_hook(None);
        assert_eq!(result, Err("0A000".to_string()), "{label}");
    }
}

/// ポリシーに反する行を含む文は、どの形でも `42501` で、作り直しも commit も起こさない。
#[test]
fn a_policy_violation_is_reported_before_a_rebuild_starts() {
    let (_g, path) = stuck("uniq-retry-policy");
    run(
        &path,
        &[
            "CREATE TABLE src (id INT PRIMARY KEY, n INT)",
            "INSERT INTO src (id, n) VALUES (8, 950), (950, 950)",
            "CREATE TABLE rows4 (id INT PRIMARY KEY, a2 INT, k INT, v TEXT)",
            "INSERT INTO rows4 (id, a2, k, v) VALUES (901, 800, 901, 'm'), (902, 950, 902, 'n')",
        ],
    );
    let core = limited(&path);
    with_roles(&core);
    for sql in [
        "GRANT UPDATE ON ux TO alice",
        "GRANT SELECT ON src TO alice",
        "GRANT SELECT ON rows4 TO alice",
        "CREATE POLICY p ON ux USING (true) WITH CHECK (a2 < 900)",
        "ALTER TABLE ux ENABLE ROW LEVEL SECURITY",
    ] {
        as_role(&core, ADMIN, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let head = "INSERT INTO ux (id, a2, k, v) VALUES";
    for sql in [
        format!("{head} (900, 900, 900, 'n') ON CONFLICT DO NOTHING"),
        format!("{head} (901, 800, 901, 'm'), (900, 900, 900, 'n') ON CONFLICT DO NOTHING"),
        format!("{head} (901, 800, 901, 'm'), (900, 900, 900, 'n')"),
        "INSERT INTO ux (id, a2, k, v) SELECT id, a2, k, v FROM rows4 ON CONFLICT DO NOTHING"
            .to_string(),
        format!("{head} (8, 800, 901, 'm') ON CONFLICT (id) DO UPDATE SET a2 = 950"),
        "UPDATE ux SET a2 = 950 WHERE id = 8".to_string(),
        "MERGE INTO ux USING src AS s ON ux.id = s.id WHEN MATCHED THEN UPDATE SET a2 = s.n"
            .to_string(),
        "MERGE INTO ux USING src AS s ON ux.id = s.id WHEN NOT MATCHED THEN \
         INSERT (id, a2, k, v) VALUES (s.id, s.n, s.n, 'q')"
            .to_string(),
    ] {
        let (result, steps) = count_steps(&core, || as_role(&core, ALICE, &sql));
        assert_eq!((result, steps), (Err("42501".to_string()), 0), "{sql}");
    }
    let (ctx, session) = role_session(ALICE);
    let copy = || {
        let crate::core::CopyPlan::From(mut state) = core
            .begin_copy(&ctx, &session, "COPY ux (id, a2, k, v) FROM STDIN")
            .expect("begin copy")
        else {
            panic!("copy in expected");
        };
        state.feed(b"900\t900\t900\tn\n").expect("feed");
        core.commit_copy_in(&ctx, state.finish().expect("finish"))
            .map(|_| ())
            .map_err(|e| e.wire_code().to_string())
    };
    let (result, steps) = count_steps(&core, copy);
    assert_eq!((result, steps), (Err("42501".to_string()), 0), "copy");
}

/// トリガを持つ表の対象省略の `ON CONFLICT` も、その行の `WITH CHECK` と `CHECK` を作り直しより先に判定する。
#[test]
fn a_violation_on_a_table_with_triggers_does_not_start_a_rebuild() {
    let (_g, path) = schema_fixture("uniq-retry-trigger", true);
    run(
        &path,
        &[
            "CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
            "CREATE TRIGGER tr BEFORE INSERT ON s.tx FOR EACH ROW EXECUTE FUNCTION tf()",
            "ALTER TABLE s.tx ADD CONSTRAINT positive CHECK (a > 0)",
            "CREATE POLICY p ON s.tx USING (true) WITH CHECK (a < 900)",
            "ALTER TABLE s.tx ENABLE ROW LEVEL SECURITY",
        ],
    );
    delete_every_index_table(&path);
    let core = limited(&path);
    let (ctx, mut session) = role_session(ALICE);
    core.load_session_udfs(&ctx, &mut session).expect("load");
    for (row, code) in [("(900, 900)", "42501"), ("(901, -5)", "23514")] {
        let sql = format!("INSERT INTO s.tx (id, a) VALUES {row} ON CONFLICT DO NOTHING");
        let (result, steps) = count_steps(&core, || {
            core.execute_sql_in_session(&ctx, &mut session, &sql)
                .map(|_| ())
                .map_err(|e| e.wire_code().to_string())
        });
        assert_eq!((result, steps), (Err(code.to_string()), 0), "{row}");
    }
}

/// 対象省略の `ON CONFLICT` は、提案行の `CHECK` も作り直しより先に判定する。答えは索引の状態によらず同じ。
#[test]
fn a_check_violation_is_reported_before_a_rebuild_starts() {
    let (_g, path) = stuck("uniq-retry-check");
    run(
        &path,
        &[
            "ALTER TABLE ux ADD CONSTRAINT small CHECK (a2 < 900)",
            "CREATE TABLE rows4 (id INT PRIMARY KEY, a2 INT, k INT, v TEXT)",
            "INSERT INTO rows4 (id, a2, k, v) VALUES (901, 800, 901, 'm'), (8, 950, 902, 'n')",
        ],
    );
    delete_every_index_table(&path);
    let core = limited(&path);
    let head = "INSERT INTO ux (id, a2, k, v)";
    // 主キーが重なるので飛ばされる行。
    let skipped = format!("{head} VALUES (8, 950, 900, 'n') ON CONFLICT DO NOTHING");
    for sql in [
        &format!("{head} VALUES (900, 950, 900, 'n') ON CONFLICT DO NOTHING"),
        &format!("{head} VALUES (901, 800, 901, 'm'), (900, 950, 900, 'n') ON CONFLICT DO NOTHING"),
        &format!("{head} SELECT id, a2, k, v FROM rows4 ON CONFLICT DO NOTHING"),
        &skipped,
    ] {
        let result = count_steps(&core, || exec(&core, "t1", sql));
        assert_eq!(result, (Err("23514".to_string()), 0), "{sql}");
    }
    let valid = format!("{head} VALUES (902, 700, 903, 'z')");
    assert_eq!(exec(&core, "t1", &valid), Ok(()));
    let result = count_steps(&core, || exec(&core, "t1", &skipped));
    assert_eq!(result, (Err("23514".to_string()), 0), "complete index");
}

/// Sync 区間の Tx を開き直す前に、本体の中でしか決まらない拒否（`DEFAULT` が使う SEQUENCE の権限）も判定する。別の接続が
/// 占有を持っていても、待たずに `42501` を返す。
#[test]
fn a_reopened_section_is_authorized_before_it_waits_for_the_writer() {
    const INSERT: &str = "INSERT INTO sq_t (id) VALUES (900)";
    let fixture = || {
        let path = unique_db_path("uniq-retry-writer");
        let guard = CleanupGuard(path.clone());
        let rows: Vec<String> = (1..=ROWS).map(|i| format!("({i}, {i})")).collect();
        run(
            &path,
            &[
                "CREATE TABLE ux (id INT PRIMARY KEY)",
                "CREATE TABLE other (id INT PRIMARY KEY)",
                "CREATE SEQUENCE sq",
                "CREATE TABLE sq_t (id INT PRIMARY KEY, n BIGINT DEFAULT nextval('sq'))",
                &format!("INSERT INTO sq_t (id, n) VALUES {}", rows.join(", ")),
            ],
        );
        with_roles(&EngineCore::open(&path).expect("open"));
        delete_every_index_table(&path);
        let core = open_limited(&path).with_write_lock_wait(std::time::Duration::from_millis(300));
        for sql in [
            "GRANT INSERT ON sq_t TO alice",
            "GRANT USAGE ON SEQUENCE sq TO alice",
        ] {
            as_role(&core, ADMIN, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        (guard, Arc::new(core))
    };
    let insert = |core: &EngineCore| {
        let (ctx, mut session) = role_session(ALICE);
        let mut txn = core.new_session_transaction();
        in_section(core, &ctx, &mut session, &mut txn, INSERT)
    };
    let (_g, core) = fixture();
    let (result, last) = count_steps(&core, || insert(&core));
    assert_eq!(result, Ok(()));
    assert!(last > 0, "the rebuild was not needed");

    // 作り直しの最後の commit の後に、権限を外してから、別のテナントが占有を持ち続ける。
    let (_g, core) = fixture();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = std::sync::Mutex::new(Some(released));
    let weak = Arc::downgrade(&core);
    on_step(&core, move |_, step| {
        if step != last {
            return;
        }
        let core = weak.upgrade().expect("core");
        let released = released.lock().expect("lock").take().expect("once");
        let (ready, is_ready) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            as_role(&core, ADMIN, "REVOKE USAGE ON SEQUENCE sq FROM alice").expect("revoke");
            let ctx =
                PolicyContext::with_visibilities("t2", [Visibility::Public]).expect("valid tenant");
            let mut session = SessionState::default();
            let mut txn = core.new_session_transaction();
            for sql in ["BEGIN", "INSERT INTO other (id) VALUES (1)"] {
                core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
                    .expect("hold the writer");
            }
            ready.send(()).expect("ready");
            // 送り手が落ちても終わる。
            let _ = released.recv();
        });
        is_ready.recv().expect("the writer is held");
    });
    assert_eq!(insert(&core), Err("42501".to_string()));
    core.storage_handle().set_sync_hook(None);
    drop(release);
}
