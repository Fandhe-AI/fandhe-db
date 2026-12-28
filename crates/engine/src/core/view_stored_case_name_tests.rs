//! 別名なしの `CASE` を本文に持つ保存済みビューの互換性（SQL-26。Issue #4608）。以前に作られた本文は
//! 名前を持たないため、読み取りは旧来の列名（`case`・`CAST` で包んだ形は型名）のまま扱う。
//!
//! 現行の作成の入口は本文へ印を付けるため、対照の本文でビューを作ってから `VIEWS_TABLE` の値を
//! 印の無い本文へ差し替える。カタログの内部へ書くので crate 内に置く。

use super::EngineCore;
use crate::catalog::{encode_view_def, ViewCheckOption, ViewDef, VIEWS_TABLE};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::exec::{Cell, ColumnMeta};
use crate::sql::mode::SessionState;
use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

const CONTROL: &str = "SELECT a FROM t ORDER BY a LIMIT 10";
const CASE: &str = "CASE WHEN id = 1 THEN 9 ELSE a END";

fn run(core: &EngineCore, sql: &str) -> Result<(Vec<String>, Vec<String>), &'static str> {
    let ctx =
        PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
            .expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    let outcome = core
        .execute_sql_in_session(&ctx, &mut session, sql)
        .map_err(|e| e.wire_code())?;
    let crate::sql::SqlOutcome::Query(q) = outcome else {
        return Ok((Vec::new(), Vec::new()));
    };
    let names = q
        .columns
        .into_iter()
        .map(|c| match c {
            ColumnMeta::Id => "id".to_string(),
            ColumnMeta::AliasedId { name }
            | ColumnMeta::Scalar { name, .. }
            | ColumnMeta::Computed { name, .. }
            | ColumnMeta::Record { name, .. } => name,
        })
        .collect();
    let first = q
        .rows
        .iter()
        .map(|r| match r.cells.first() {
            Some(Cell::SignedInteger(v)) => v.to_string(),
            Some(Cell::Integer(v)) => v.to_string(),
            other => format!("{other:?}"),
        })
        .collect();
    Ok((names, first))
}

fn open(path: &std::path::Path) -> EngineCore {
    let storage = Storage::open(path).expect("open storage");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
}

/// ビュー `v` の保存本文を `body`（名前なし）へ差し替えた DB を作る。`marker` は本文の先頭へ付ける。
fn seed(label: &str, body: &str, marker: &str) -> (std::path::PathBuf, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    {
        let core = open(&path);
        run(&core, "CREATE TABLE t (id INTEGER, a INTEGER, u TEXT)").expect("create table");
        for id in 1..=3 {
            run(
                &core,
                &format!(
                    "INSERT INTO t (id, a, u) VALUES ({id}, {id}, 'x') \
                     USING OPERATION_ID 'op-{id}'"
                ),
            )
            .expect("insert");
        }
        run(&core, &format!("CREATE VIEW v AS {CONTROL}")).expect("control view");
    }
    let storage = Storage::open(&path).expect("reopen storage");
    let tokens = crate::sql::lexer::tokenize(body).expect("tokenize");
    let rendered = crate::sql::lexer::render_tokens(&tokens).expect("render");
    let encoded = encode_view_def(&ViewDef {
        base_relation: "t".to_string(),
        body_sql: format!("{marker}{rendered}"),
        column_aliases: Vec::new(),
        check_option: ViewCheckOption::None,
    })
    .expect("encode");
    let write_txn = storage.begin_write_txn().expect("write txn");
    write_txn
        .open_table_logged(VIEWS_TABLE)
        .expect("views")
        .insert("v", encoded.as_slice())
        .expect("overwrite");
    // 試験用の差し替えなので世代を進めない commit を使う。
    write_txn.commit_raw_for_test().expect("commit");
    (path, guard)
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| v.to_string()).collect()
}

#[test]
fn stored_body_without_alias_keeps_the_old_column_name_and_order() {
    let body = format!("SELECT {CASE} FROM t ORDER BY a LIMIT 10");
    for (n, marker) in ["", crate::sql::lexer::STORED_BODY_BOOL_LITERAL_MARKER]
        .into_iter()
        .enumerate()
    {
        let (path, _g) = seed(&format!("view-case-old-{n}"), &body, marker);
        let core = open(&path);
        let want = (strings(&["case"]), strings(&["9", "2", "3"]));
        assert_eq!(run(&core, "SELECT * FROM v"), Ok(want.clone()));
        assert_eq!(run(&core, "SELECT \"case\" FROM v"), Ok(want.clone()));
        run(
            &core,
            "CREATE VIEW w AS SELECT \"case\" FROM v ORDER BY \"case\" LIMIT 10",
        )
        .expect("dependent view");
        run(&core, "ALTER TABLE t ADD COLUMN extra INTEGER").expect("add column");
        drop(core);
        let core = open(&path);
        assert_eq!(run(&core, "SELECT * FROM v"), Ok(want));
        assert_eq!(
            run(&core, "SELECT * FROM w"),
            Ok((strings(&["case"]), strings(&["2", "3", "9"])))
        );
    }
}

/// 項目が表名や別名で修飾した列を読む本文も同じ扱いにする。
#[test]
fn stored_body_with_qualified_columns_keeps_the_old_column_name() {
    for (n, body) in [
        "SELECT CASE WHEN t.id = 1 THEN 9 ELSE t.a END FROM t LIMIT 10",
        "SELECT CASE WHEN x.id = 1 THEN 9 ELSE x.a END FROM t AS x LIMIT 10",
    ]
    .into_iter()
    .enumerate()
    {
        let (path, _g) = seed(&format!("view-case-qualified-{n}"), body, "");
        let (names, _) = run(&open(&path), "SELECT * FROM v").expect("read");
        assert_eq!(names, strings(&["case"]), "{body}");
    }
}

#[test]
fn stored_cast_of_case_keeps_the_type_name() {
    let body =
        "SELECT CAST(CASE WHEN id = 1 THEN u ELSE u END AS TEXT) FROM t LIMIT 10".to_string();
    let (path, _g) = seed("view-case-cast", &body, "");
    let (names, _) = run(&open(&path), "SELECT * FROM v").unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(names, strings(&["text"]));
}

/// 旧本文のビューを同じ本文で置き換えると列名が変わるため拒否する（PostgreSQL と同じ）。
// intentional: docs/design/case-coalesce-nullif.md
#[test]
fn replacing_an_old_view_with_the_same_body_is_rejected() {
    let body = format!("SELECT {CASE} FROM t LIMIT 10");
    let (path, _g) = seed("view-case-replace", &body, "");
    let replace = format!("CREATE OR REPLACE VIEW v AS {body}");
    assert_eq!(run(&open(&path), &replace), Err("42P16"));
}

/// エクスポートは以前の名前を本文へ補うため、復元先でも列名が変わらない。
#[test]
fn exported_old_view_restores_with_the_same_column_name() {
    let body = format!("SELECT {CASE} FROM t LIMIT 10");
    let (path, _g) = seed("view-case-export", &body, "");
    let mut statements = Vec::new();
    open(&path)
        .export_schema_ddl(
            &crate::catalog::ddl_export::SchemaDdlScope::shared_and_tenant("tenant-a"),
            |st| {
                statements.push(st.sql.to_string());
                Ok::<(), std::convert::Infallible>(())
            },
        )
        .expect("export");
    let restored = unique_db_path("view-case-restore");
    let _restored_guard = CleanupGuard(restored.clone());
    let core = open(&restored);
    for sql in &statements {
        run(&core, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let (names, _) = run(&core, "SELECT * FROM v").expect("read");
    assert_eq!(names, strings(&["case"]));
}

/// 印を持つ現行の本文は、DDL エクスポートの復元先でも `ELSE` から決めた列名と行順を保つ。
#[test]
fn exported_new_view_restores_with_the_else_name() {
    let path = unique_db_path("view-case-new-export");
    let _guard = CleanupGuard(path.clone());
    let core = open(&path);
    run(&core, "CREATE TABLE t (id INTEGER, a INTEGER)").expect("create table");
    for id in 1..=3 {
        let sql = format!("INSERT INTO t (id, a) VALUES ({id}, {id}) USING OPERATION_ID 'op-{id}'");
        run(&core, &sql).expect("insert");
    }
    let create = format!("CREATE VIEW v AS SELECT {CASE} FROM t ORDER BY t.a LIMIT 10");
    run(&core, &create).expect("view");
    let want = Ok((strings(&["a"]), strings(&["9", "2", "3"])));
    assert_eq!(run(&core, "SELECT * FROM v"), want);
    let mut statements = Vec::new();
    core.export_schema_ddl(
        &crate::catalog::ddl_export::SchemaDdlScope::shared_and_tenant("tenant-a"),
        |st| {
            statements.push(st.sql.to_string());
            Ok::<(), std::convert::Infallible>(())
        },
    )
    .expect("export");
    let restored = unique_db_path("view-case-new-restore");
    let _restored_guard = CleanupGuard(restored.clone());
    let core = open(&restored);
    for sql in &statements {
        run(&core, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let (names, _) = run(&core, "SELECT * FROM v").expect("read");
    assert_eq!(names, strings(&["a"]));
}
