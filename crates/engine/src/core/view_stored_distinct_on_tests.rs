//! 保存済みのビュー本文に非相関 LATERAL の `DISTINCT ON` を持つ DB の互換性（SQL-25・SQL-62。
//! Issue #4586）。`0A000` にするのは作成の入口だけで、保存済みの本文を読む経路（参照・依存検査を通る
//! DDL・再起動後）は、`DISTINCT ON` の無い同じ形のビューと同じ結果になる。
//!
//! 作成の入口はこの形を受け付けないため、対照の本文でビューを作ってから `VIEWS_TABLE` の値だけを
//! 差し替える。カタログの内部へ書くので crate 内に置く。
//!
//! `current_schema()` を `ORDER BY` に持つ本文（TABLE-27。Issue #4530 より前は作成できた）も同じ扱いにする。

use super::EngineCore;
use crate::catalog::{
    encode_view_def, ColumnDef, ColumnType, TableSchema, ViewCheckOption, ViewDef, VIEWS_TABLE,
};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

const CONTROL: &str = "SELECT dw.id, x.grp FROM dw, \
                       LATERAL (SELECT grp, id FROM dv ORDER BY grp, id LIMIT 10) x LIMIT 10";
const STORED: &str = "SELECT dw.id, x.grp FROM dw, \
                      LATERAL (SELECT DISTINCT ON (grp) grp, id FROM dv ORDER BY grp, id LIMIT 10) x \
                      LIMIT 10";

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn run(core: &EngineCore, sql: &str) -> Result<usize, &'static str> {
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx(), &mut session, sql)
        .map(|outcome| match outcome {
            crate::sql::SqlOutcome::Query(result) => result.rows.len(),
            _ => 0,
        })
        .map_err(|e| e.wire_code())
}

fn open(path: &std::path::Path) -> EngineCore {
    let storage = Storage::open(path).expect("open storage");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
}

/// `dv`・`dw`・無関係な `other` とビュー `v` を作る。`body` が `None` でなければ保存値を差し替える。
fn seed(label: &str, body: Option<&str>) -> (std::path::PathBuf, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    {
        let storage = Storage::open(&path).expect("open storage");
        for name in ["dv", "dw", "other"] {
            storage
                .create_table(&TableSchema::new(
                    name,
                    vec![ColumnDef::new("grp", ColumnType::Text, true)],
                ))
                .expect("create table");
        }
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        for (table, id, grp) in [
            ("dv", 1, "k"),
            ("dv", 2, "k"),
            ("dv", 3, "m"),
            ("dw", 1, "w"),
        ] {
            run(
                &core,
                &format!(
                    "INSERT INTO {table} (id, grp) VALUES ({id}, '{grp}') \
                     USING OPERATION_ID 'op-{table}-{id}'"
                ),
            )
            .expect("insert");
        }
        run(&core, &format!("CREATE VIEW v AS {CONTROL}")).expect("control view");
    }
    if let Some(body) = body {
        let storage = Storage::open(&path).expect("reopen storage");
        let tokens = crate::sql::lexer::tokenize(body).expect("tokenize");
        let encoded = encode_view_def(&ViewDef {
            base_relation: "dw".to_string(),
            body_sql: crate::sql::lexer::render_tokens(&tokens).expect("render"),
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
    }
    (path, guard)
}

/// 1 文ずつ新しい DB で流し、続けて参照した結果と合わせて返す。
fn outcomes(label: &str, body: Option<&str>) -> Vec<String> {
    let statements = [
        "SELECT * FROM v",
        "DROP VIEW v",
        "DROP TABLE dv",
        "DROP TABLE dv RESTRICT",
        "DROP TABLE dv CASCADE",
        "DROP TABLE dw CASCADE",
        "DROP TABLE other",
        "DROP TABLE other CASCADE",
        "ALTER TABLE dv ADD COLUMN extra TEXT",
        "ALTER TABLE other ADD COLUMN extra TEXT",
        "ALTER TABLE dv RENAME COLUMN grp TO grp2",
        "ALTER TABLE other RENAME COLUMN grp TO grp2",
        "ALTER TABLE dv DROP COLUMN grp",
        "ALTER TABLE other DROP COLUMN grp",
        "ALTER TABLE dv RENAME TO dv2",
        "ALTER VIEW v RENAME TO v2",
    ];
    statements
        .iter()
        .enumerate()
        .map(|(n, sql)| {
            let (path, _g) = seed(&format!("{label}-{n}"), body);
            let applied = run(&open(&path), sql);
            // 開き直して参照する（再起動後の参照）。
            let after = run(&open(&path), "SELECT * FROM v");
            format!("{sql}: {applied:?} then {after:?}")
        })
        .collect()
}

#[test]
fn stored_view_with_lateral_distinct_on_behaves_like_the_control_view() {
    let control = outcomes("view-don-control", None);
    let stored = outcomes("view-don-stored", Some(STORED));
    // 参照の行数だけは重複排除の分だけ違う（`dv` の grp は 2 種）。
    let normalized: Vec<String> = stored.iter().map(|o| o.replace("Ok(2)", "Ok(3)")).collect();
    assert_eq!(normalized, control, "{}", stored.join("\n"));
    let (path, _g) = seed("view-don-stored-read", Some(STORED));
    assert_eq!(run(&open(&path), "SELECT * FROM v"), Ok(2));
}

/// 作成の入口で拒否する `current_schema()` も、保存済みの本文なら参照と無関係な表の DDL を失敗させない。
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn stored_view_ordered_by_current_schema_behaves_like_the_control_view() {
    let control = outcomes(
        "view-sfn-control",
        Some("SELECT id FROM dw ORDER BY id LIMIT 10"),
    );
    let stored = outcomes(
        "view-sfn-stored",
        Some("SELECT id FROM dw ORDER BY current_schema() LIMIT 10"),
    );
    assert_eq!(stored, control, "{}", stored.join("\n"));
    let (path, _g) = seed("view-sfn-create", None);
    let create = "CREATE VIEW w AS SELECT id FROM dw ORDER BY current_schema() LIMIT 10";
    assert_eq!(run(&open(&path), create), Err("0A000"));
}
