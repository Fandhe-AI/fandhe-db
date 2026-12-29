//! 保存した定義を開き直しても、引用付きの日時の語は列を読み、関数本体の裸の語は値を読み続ける
//! （SQL-37 のポインタ。Issue #4636）。

use super::EngineCore;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::sql::SqlOutcome;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

const WORDS: [&str; 5] = [
    "current_date",
    "current_time",
    "current_timestamp",
    "localtime",
    "localtimestamp",
];

fn run(core: &EngineCore, ddl: bool, sql: &str) -> String {
    let ctx =
        PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
            .expect("tenant");
    let mut s = SessionState::default();
    if ddl {
        s.allow_ddl();
    }
    assert!(s.bind_resolution_tenant("tenant-a"));
    core.load_session_udfs(&ctx, &mut s)
        .expect("load functions");
    match core.execute_sql_in_session(&ctx, &mut s, sql) {
        Ok(SqlOutcome::Query(q)) => {
            format!("{:?}", q.rows.iter().map(|r| &r.cells).collect::<Vec<_>>())
        }
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{}|{e}", e.wire_code()),
    }
}

fn open(path: &std::path::Path) -> EngineCore {
    let storage = Storage::open(path).expect("open storage");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
}

#[test]
fn stored_definitions_keep_their_meaning_after_reopen() {
    for word in WORDS {
        let path = unique_db_path(&format!("sql4636-stored-{word}"));
        let _g = CleanupGuard(path.clone());
        {
            let core = open(&path);
            for sql in [
                "CREATE TABLE c (id BIGINT PRIMARY KEY, {n} TEXT CHECK ({n} <> 'bad'), \
                 g TEXT GENERATED ALWAYS AS (upper({n})) STORED)",
                "CREATE UNIQUE INDEX ie ON c (lower({n}))",
                "CREATE INDEX ip ON c (id) WHERE {n} = 'one'",
                "CREATE POLICY p ON c USING ({n} = 'one') WITH CHECK ({n} <> 'blocked')",
                "ALTER TABLE c ENABLE ROW LEVEL SECURITY",
                "CREATE VIEW v AS SELECT id, {n} FROM c WHERE {n} = 'one'",
                // 裸の語は値、引用付きは列。
                "CREATE FUNCTION a({n} INTEGER) RETURNS INTEGER AS {n} + 1",
                "CREATE FUNCTION b() RETURNS TEXT LANGUAGE sql AS 'SELECT max({n}) FROM c'",
                "CREATE FUNCTION d() RETURNS TEXT LANGUAGE plpgsql AS \
                 'BEGIN IF {w} IS NOT NULL THEN RETURN ''value''; END IF; RETURN ''none''; END'",
            ] {
                let sql = sql
                    .replace("{n}", &format!("\"{word}\""))
                    .replace("{w}", word);
                assert_eq!(run(&core, true, &sql), "ok", "{sql}");
            }
        }
        let core = open(&path);
        let insert = |id: u32, v: &str| {
            format!(
                "INSERT INTO c (id, \"{word}\") VALUES ({id}, '{v}') USING OPERATION_ID 'o{id}'"
            )
        };
        assert_eq!(run(&core, true, &insert(1, "one")), "ok", "{word}");
        assert_eq!(run(&core, true, &insert(2, "two")), "ok", "{word}");
        assert!(run(&core, true, &insert(3, "bad")).starts_with("23514"));
        assert!(run(&core, true, &insert(3, "ONE")).starts_with("23505"));
        for (ddl, sql, want) in [
            (true, "SELECT g FROM c", "[[Text(\"ONE\")]]"),
            (true, "SELECT id FROM v", "[[SignedInteger(1)]]"),
            (true, "SELECT a(1)", "[[SignedInteger(2)]]"),
            (true, "SELECT b()", "[[Text(\"one\")]]"),
            (
                false,
                "SELECT id FROM c ORDER BY id",
                "[[SignedInteger(1)]]",
            ),
        ] {
            assert_eq!(run(&core, ddl, sql), want, "{word}: {sql}");
        }
        assert!(run(&core, false, &insert(4, "blocked")).starts_with("42501"));
        // 値の語を本体に持つ関数は、列の値ではなく実行時の日時を返す。
        // `current_time`（timetz）は未対応のため、実行時の確認は他の 4 語で行う。
        if word != "current_time" {
            let value = run(&core, true, "SELECT d()");
            assert_eq!(value, "[[Text(\"value\")]]", "{word}");
        }
    }
}
