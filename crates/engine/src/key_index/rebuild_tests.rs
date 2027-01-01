//! 外部キー用の索引（`key_index`）と GIN 索引の作り直しが変更ログの 1 commit の上限に当たる経路の再現（Issue #4669）。
//!
//! 既定の上限で索引を作った DB を、小さい上限で開き直して 1 行ずつ書く。文は自動コミットで、失敗すると全部が
//! 取り消されるので、同じ文を続けて実行して毎回失敗するかを見る。改名前の同じ文が通ることを対照に置く。

use crate::core::EngineCore;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::change_log::CaptureLimits;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use std::path::Path;

const ROWS: i32 = 200;
/// 1 行の書き込みは収まり、[`ROWS`] 行分の索引の作り直しは収まらない上限。
const MAX_KEYS: usize = 100;
const ATTEMPTS: usize = 3;

fn exec(core: &EngineCore, sql: &str) -> Result<(), String> {
    let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx, &mut session, sql)
        .map(|_| ())
        .map_err(|e| e.wire_code().to_string())
}

fn open(path: &Path, max_keys: Option<usize>) -> EngineCore {
    let mut storage = Storage::open(path).expect("open");
    let limits = CaptureLimits {
        max_keys: max_keys.unwrap_or(CaptureLimits::default().max_keys),
        ..CaptureLimits::default()
    };
    storage.enable_change_log_with(limits).expect("enable");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
}

fn run(path: &Path, statements: &[impl AsRef<str>]) {
    let core = open(path, None);
    for sql in statements {
        let sql = sql.as_ref();
        exec(&core, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

fn values(row: impl Fn(i32) -> String) -> String {
    (1..=ROWS).map(row).collect::<Vec<_>>().join(", ")
}

/// 参照先 `p` と参照元 `c`。両側のキー索引を登録済みにする。`c` が参照するのは前半の行だけ。
fn seed_fk(path: &Path) {
    seed_fk_rows(path);
    // 参照されていない行を消すと、参照元の索引が登録される。
    run(path, &[format!("DELETE FROM p WHERE id = {ROWS}")]);
}

/// [`seed_fk`] の行だけ。参照先の索引は子の挿入で登録されるが、参照元の索引はまだ作られていない。
fn seed_fk_rows(path: &Path) {
    let half = ROWS / 2;
    run(
        path,
        &[
            "CREATE TABLE p (id INT PRIMARY KEY, code INT UNIQUE, note INT)".to_string(),
            "CREATE TABLE c (id INT PRIMARY KEY, pcode INT REFERENCES p (code), note INT)"
                .to_string(),
            format!(
                "INSERT INTO p (id, code, note) VALUES {}",
                values(|i| format!("({i}, {i}, 0)"))
            ),
            format!(
                "INSERT INTO c (id, pcode, note) VALUES {}",
                values(|i| format!("({i}, {}, 0)", (i - 1) % half + 1))
            ),
        ],
    );
}

/// 参照元・参照先の 1 行の書き込み。列・表の今の名前を受け取る。
fn fk_writes(p: &str, code: &str, c: &str, pcode: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "child INSERT",
            format!("INSERT INTO {c} (id, {pcode}, note) VALUES (900, 1, 0)"),
        ),
        (
            "child UPDATE key",
            format!("UPDATE {c} SET {pcode} = 2 WHERE id = 1"),
        ),
        (
            "child UPDATE other",
            format!("UPDATE {c} SET note = 1 WHERE id = 1"),
        ),
        ("child DELETE", format!("DELETE FROM {c} WHERE id = 1")),
        (
            "parent INSERT",
            format!("INSERT INTO {p} (id, {code}, note) VALUES (900, 900, 0)"),
        ),
        (
            "parent UPDATE key",
            format!("UPDATE {p} SET {code} = 901 WHERE id = 150"),
        ),
        (
            "parent UPDATE other",
            format!("UPDATE {p} SET note = 1 WHERE id = 150"),
        ),
        ("parent DELETE", format!("DELETE FROM {p} WHERE id = 150")),
    ]
}

/// `prepared` の写しに対して `writes` を 1 つずつ実行し、[`ATTEMPTS`] 回とも失敗した文を返す。
fn stuck_writes(prepared: &Path, writes: &[(&'static str, String)]) -> Vec<String> {
    let mut stuck = Vec::new();
    for (what, sql) in writes {
        let path = unique_db_path("key-rebuild-write");
        let _g = CleanupGuard(path.clone());
        std::fs::copy(prepared, &path).expect("copy");
        let core = open(&path, Some(MAX_KEYS));
        let results: Vec<_> = (0..ATTEMPTS).map(|_| exec(&core, sql)).collect();
        if results.iter().all(Result::is_err) {
            stuck.push(format!("{what}: {:?}", results[0].as_ref().err()));
        }
    }
    stuck
}

/// `ddl` の前は全部通ること（対照）を確かめ、`ddl` の後に失敗し続ける文が無いことを確かめる。
fn check_fk(ddl: &[&str], names: [&str; 4]) {
    let path = unique_db_path("key-rebuild");
    let _g = CleanupGuard(path.clone());
    seed_fk(&path);
    let before = stuck_writes(&path, &fk_writes("p", "code", "c", "pcode"));
    assert_eq!(before, Vec::<String>::new(), "control");
    run(&path, ddl);
    let [p, code, c, pcode] = names;
    let after = stuck_writes(&path, &fk_writes(p, code, c, pcode));
    assert_eq!(after, Vec::<String>::new(), "{ddl:?}");
}

#[test]
fn writes_continue_after_renaming_the_referenced_column() {
    check_fk(
        &["ALTER TABLE p RENAME COLUMN code TO code2"],
        ["p", "code2", "c", "pcode"],
    );
}

#[test]
fn writes_continue_after_renaming_the_referencing_column() {
    check_fk(
        &["ALTER TABLE c RENAME COLUMN pcode TO pcode2"],
        ["p", "code", "c", "pcode2"],
    );
}

#[test]
fn writes_continue_after_renaming_the_referenced_table() {
    check_fk(
        &["ALTER TABLE p RENAME TO p2"],
        ["p2", "code", "c", "pcode"],
    );
}

#[test]
fn writes_continue_after_renaming_the_referencing_table() {
    check_fk(
        &["ALTER TABLE c RENAME TO c2"],
        ["p", "code", "c2", "pcode"],
    );
}

#[test]
fn writes_continue_after_widening_the_referencing_column() {
    check_fk(
        &["ALTER TABLE c ALTER COLUMN pcode TYPE BIGINT"],
        ["p", "code", "c", "pcode"],
    );
}

#[test]
fn writes_continue_after_widening_the_referenced_column() {
    check_fk(
        &["ALTER TABLE p ALTER COLUMN code TYPE BIGINT"],
        ["p", "code", "c", "pcode"],
    );
}

/// DDL が無くても、大きい表で参照元の索引を初めて使う親の書き込みが、作り直しと同じ形になる。
#[test]
fn the_first_parent_change_can_build_the_referencing_index() {
    let path = unique_db_path("key-rebuild-first-use");
    let _g = CleanupGuard(path.clone());
    seed_fk_rows(&path);
    let after = stuck_writes(&path, &fk_writes("p", "code", "c", "pcode"));
    assert_eq!(after, Vec::<String>::new());
}

/// 大きい表への `ADD FOREIGN KEY` は、検証と索引の登録を 1 つの commit で行う。
#[test]
fn a_foreign_key_can_be_added_to_a_large_table() {
    let path = unique_db_path("key-rebuild-add-fk");
    let _g = CleanupGuard(path.clone());
    seed_fk(&path);
    run(&path, &["ALTER TABLE c DROP CONSTRAINT c_pcode_fkey"]);
    let core = open(&path, Some(MAX_KEYS));
    let sql = "ALTER TABLE c ADD CONSTRAINT c_fk FOREIGN KEY (pcode) REFERENCES p (code)";
    assert_eq!(exec(&core, sql), Ok(()));
}

fn seed_gin(path: &Path) {
    run(
        path,
        &[
            "CREATE TABLE g (id INT PRIMARY KEY, doc JSONB, note INT)".to_string(),
            format!(
                "INSERT INTO g (id, doc, note) VALUES {}",
                values(|i| format!("({i}, '{{\"k\": {i}}}', 0)"))
            ),
            "CREATE INDEX g_doc ON g USING gin (doc)".to_string(),
        ],
    );
}

fn gin_writes(doc: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "INSERT",
            format!("INSERT INTO g (id, {doc}, note) VALUES (900, '{{}}', 0)"),
        ),
        (
            "UPDATE doc",
            format!("UPDATE g SET {doc} = '{{\"k\": 0}}' WHERE id = 1"),
        ),
        (
            "UPDATE other",
            "UPDATE g SET note = 1 WHERE id = 1".to_string(),
        ),
        ("DELETE", "DELETE FROM g WHERE id = 1".to_string()),
    ]
}

#[test]
fn writes_continue_after_renaming_a_gin_column() {
    let path = unique_db_path("gin-rebuild");
    let _g = CleanupGuard(path.clone());
    seed_gin(&path);
    assert_eq!(
        stuck_writes(&path, &gin_writes("doc")),
        Vec::<String>::new(),
        "control"
    );
    run(&path, &["ALTER TABLE g RENAME COLUMN doc TO doc2"]);
    assert_eq!(
        stuck_writes(&path, &gin_writes("doc2")),
        Vec::<String>::new()
    );
}
