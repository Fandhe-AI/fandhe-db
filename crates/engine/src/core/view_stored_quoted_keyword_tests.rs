//! 保存済みのビュー本文の読み方の互換性（SQL-25・Issue #4620）。引用符が保存されている語は列参照、
//! 裸で保存された語は以前と同じリテラルとして読む。カタログの内部へ書くので crate 内に置く。

use super::EngineCore;
use crate::catalog::{
    encode_view_def, ColumnDef, ColumnType, TableSchema, ViewCheckOption, ViewDef, VIEWS_TABLE,
};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::row_codec::Value;
use crate::sql::exec::Cell;
use crate::sql::mode::SessionState;
use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn open(path: &std::path::Path) -> EngineCore {
    let storage = Storage::open(path).expect("open storage");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
}

fn first_cells(core: &EngineCore, sql: &str) -> Vec<Cell> {
    let mut session = SessionState::default();
    match core
        .execute_sql_in_session(&ctx(), &mut session, sql)
        .expect(sql)
    {
        crate::sql::SqlOutcome::Query(result) => result
            .rows
            .into_iter()
            .filter_map(|r| r.cells.into_iter().next())
            .collect(),
        other => panic!("{sql}: {other:?}"),
    }
}

/// `dw(id, "null")` と、本文を `body` へ差し替えたビュー `v` を作る。
fn seed(label: &str, body: &str) -> (std::path::PathBuf, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "dw",
            vec![ColumnDef::new("null", ColumnType::Text, true)],
        ))
        .expect("create table");
    crate::tenant::insert_typed_row(
        &storage,
        "dw",
        &ctx(),
        1,
        Visibility::Public,
        &[Value::Text("w".to_string())],
        &crate::recovery::required_op_id::OperationId::parse("op-4620").expect("operation id"),
    )
    .expect("insert");
    let encoded = encode_view_def(&ViewDef {
        base_relation: "dw".to_string(),
        body_sql: body.to_string(),
        column_aliases: Vec::new(),
        check_option: ViewCheckOption::None,
    })
    .expect("encode");
    let write_txn = storage.begin_write_txn().expect("write txn");
    write_txn
        .open_table_logged(VIEWS_TABLE)
        .expect("views")
        .insert("v", encoded.as_slice())
        .expect("write");
    write_txn.commit_raw_for_test().expect("commit");
    (path, guard)
}

#[test]
fn stored_bodies_keep_the_meaning_of_quoted_and_bare_words() {
    for (n, (body, want)) in [
        (r#"SELECT "null" FROM dw"#, Cell::Text("w".to_string())),
        (
            r#"SELECT COALESCE ( "null" , 'z' ) AS v FROM dw"#,
            Cell::Text("w".to_string()),
        ),
        (
            "SELECT COALESCE ( NULL , 'z' ) AS v FROM dw",
            Cell::Text("z".to_string()),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let (path, _guard) = seed(&format!("view-quoted-keyword-{n}"), body);
        assert_eq!(
            first_cells(&open(&path), "SELECT * FROM v"),
            vec![want],
            "{body}"
        );
    }
}
