//! ルーチンの `EXCEPTION` 節が、作り直しのための中断を飲み込まないことの試験（TABLE-16、Issue #4661。設計記録:
//! `docs/design/unique-index-split-rebuild.md`）。
//!
//! 最も重い誤りは、文が成功と返るのに `EXCEPTION` で囲んだ `INSERT` の行だけが入らないこと。どの試験も「成功なら
//! 行がある」を条件にする。

use super::resume::*;
use super::*;
use std::path::PathBuf;

/// 索引の無い大きい表 `tx`（600 行）と、`tx` へ書く関数・トリガを `WHEN` の条件ごとに持つ DB。
fn fixture(label: &str, condition: &str) -> (CleanupGuard, PathBuf) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let rows: Vec<String> = (1..=600).map(|i| format!("({i}, {i})")).collect();
    let guarded = guarded(condition);
    run_all(
        &path,
        &[
            "CREATE SCHEMA s",
            "CREATE TABLE tx (id INT PRIMARY KEY, a INT UNIQUE)",
            &format!("INSERT INTO tx (id, a) VALUES {}", rows.join(", ")),
            "CREATE TABLE s.src (id INT PRIMARY KEY)",
            &format!(
                "CREATE FUNCTION f() RETURNS INT LANGUAGE plpgsql AS $$ BEGIN {guarded} RETURN 1; END $$"
            ),
            &format!(
                "CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN {guarded} RETURN NEW; END $$"
            ),
            "CREATE TRIGGER tr BEFORE INSERT ON s.src FOR EACH ROW EXECUTE FUNCTION tf()",
        ],
    );
    delete_every_index_table(&path);
    (guard, path)
}

/// `INSERT` を 2 重のブロックの `EXCEPTION` で囲む。
fn guarded(condition: &str) -> String {
    format!(
        "BEGIN BEGIN INSERT INTO tx (id, a) VALUES (900, 900); \
         EXCEPTION WHEN {condition} THEN NULL; END; \
         EXCEPTION WHEN {condition} THEN NULL; END;"
    )
}

fn run_all(path: &Path, statements: &[&str]) {
    super::rename::run(path, statements);
}

/// 自動コミット・明示 Tx・複数文のメッセージで `sql` を 1 回実行する。
fn attempt(core: &EngineCore, entry: &str, sql: &str) -> Result<(), String> {
    let code = |e: crate::sql::allowlist::SqlSurfaceError| e.wire_code().to_string();
    let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    core.load_session_udfs(&ctx, &mut session).expect("load");
    if entry == "autocommit" {
        let result = core.execute_sql_in_session(&ctx, &mut session, sql);
        return result.map(|_| ()).map_err(code);
    }
    let mut txn = core.new_session_transaction();
    if entry == "message" {
        core.begin_implicit_transaction(&mut txn, &session)
            .expect("begin");
        core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
            .map_err(code)?;
        return txn.commit_implicit(&mut session).map_err(code);
    }
    for sql in ["BEGIN", sql, "COMMIT"] {
        if let Err(e) = core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql) {
            core.execute_sql_in_txn(&ctx, &mut session, &mut txn, "ROLLBACK")
                .expect("rollback");
            return Err(code(e));
        }
    }
    Ok(())
}

/// 作り直しのための中断は、どの条件名でも捕まえられず `54000` で見える。成功と返れば、行は必ずある。
#[test]
fn an_exception_handler_never_hides_a_write_lost_to_the_rebuild() {
    for condition in ["OTHERS", "program_limit_exceeded", "SQLSTATE '54000'"] {
        let block = format!("DO $$ BEGIN {} END $$", guarded(condition));
        for (form, sql) in [
            ("block", block.as_str()),
            ("function", "SELECT f()"),
            ("trigger", "INSERT INTO s.src (id) VALUES (1)"),
        ] {
            for entry in ["autocommit", "explicit", "message"] {
                let case = format!("{condition}, {form}, {entry}");
                let (_g, path) = fixture("uniq-exceptions", condition);
                let core = super::rename::open_with_max_keys(&path, 400);
                let mut failures = 0;
                while let Err(code) = attempt(&core, entry, sql) {
                    assert_eq!(code, "54000", "{case}");
                    failures += 1;
                    assert!(failures < 60, "{case}: no progress");
                    // 試行の後の休みを待つ代わりに終わらせ、再試行のたびに進むことを数える。
                    core.storage_handle()
                        .pending_rebuilds()
                        .end_rests_for_test();
                }
                assert!(failures > 0, "{case}: the rebuild was not needed");
                assert!(entry == "explicit" || failures == 1, "{case}: {failures}");
                let duplicate = "INSERT INTO tx (id, a) VALUES (900, 901)";
                let result = exec(&core, "t1", duplicate);
                assert_eq!(result, Err("23505".to_string()), "{case}: the row is lost");
            }
        }
    }
}

/// ほかの `54000` は、同じブロックで索引の小さい作り直しが済んでいても、今までどおり捕まえられる。
#[test]
fn other_limit_errors_are_still_caught() {
    let (_g, path) = fixture("uniq-exceptions-other", "OTHERS");
    let core = EngineCore::open(&path).expect("open");
    let block = "DO $$ BEGIN BEGIN \
         INSERT INTO tx (id, a) VALUES (900, 900); \
         RAISE EXCEPTION 'limit' USING ERRCODE = '54000'; \
         EXCEPTION WHEN program_limit_exceeded THEN NULL; END; END $$";
    assert_eq!(attempt(&core, "autocommit", block), Ok(()));
    let undone = "INSERT INTO tx (id, a) VALUES (900, 900)";
    assert_eq!(exec(&core, "t1", undone), Ok(()));
}
