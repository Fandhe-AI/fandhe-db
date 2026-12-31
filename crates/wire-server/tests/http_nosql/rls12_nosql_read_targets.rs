//! HTTP（NoSQL）の読み取りを、要求の `table` の表の権限で判定する（RLS-12・SQL-40・NOSQL の経路のポインタ）。
//! 1 つの要求が読む表は 1 つ。SQL 側の行列は engine の `tests/table_rls/sql40_read_target_collection.rs`。

use crate::common;
use crate::http_common;

use std::sync::Arc;
use std::time::Instant;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use crate::sql_words::quotable_words;
use http_common::temp_db;
use http_common::AfterWrite;
use wire_server::http::session::store::{SessionRole, SessionStore};

const TENANT: &str = "tenant-a";
/// 表の定義が列名として受け付けない語（`42601`）。
const NOT_COLUMN_NAMES: [&str; 2] = ["check", "constraint"];

/// `word` の表に置く列の名前。
fn column_of(word: &str) -> &str {
    if NOT_COLUMN_NAMES.contains(&word) {
        "v"
    } else {
        word
    }
}

// intentional: docs/design/privilege-check-paths.md
#[test]
fn http_reads_are_checked_against_the_named_table() {
    let path = temp_db::unique_db_path("http-read-targets");
    let _guard = temp_db::CleanupGuard(path.clone());
    let core = Arc::new(EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    ));
    let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("tenant");
    let run = |s: &mut SessionState, sql: &str| {
        core.execute_sql_in_session(&ctx, s, sql).expect(sql);
    };
    let mut op = SessionState::default();
    op.allow_ddl();
    run(&mut op, "CREATE ROLE reader");
    run(&mut op, "CREATE ROLE own");
    let mut own = SessionState::default();
    own.bind_role_ids(2, 2);
    own.allow_ddl();
    for word in NOT_COLUMN_NAMES {
        let sql = format!("CREATE TABLE refused (\"{word}\" BIGINT)");
        let e = core.execute_sql_in_session(&ctx, &mut own, &sql);
        assert_eq!(e.expect_err(word).wire_code().to_string(), "42601");
    }
    for word in quotable_words() {
        let column = column_of(word);
        for table in ["closed", "open"] {
            run(
                &mut own,
                &format!("CREATE TABLE {table}_{word} (\"{column}\" BIGINT)"),
            );
            run(
                &mut own,
                &format!("INSERT INTO {table}_{word} (\"{column}\") VALUES (7) USING OPERATION_ID 'op-{table}-{word}'"),
            );
        }
        run(&mut own, &format!("GRANT SELECT ON open_{word} TO reader"));
        run(
            &mut own,
            &format!("CREATE TABLE \"{word}\" (id BIGINT PRIMARY KEY)"),
        );
    }
    let users = common::write_user_store_file(&[("alice", TENANT, "pw-alice")]);
    let sessions = SessionStore::new();
    let token = sessions
        .issue_with_grant(
            ctx.clone(),
            false,
            Some(SessionRole {
                role_id: 1,
                role_name: "reader".to_string(),
                all_object_privileges: false,
            }),
            Instant::now(),
        )
        .expect("issue")
        .encoded()
        .to_string();
    let addr = http_common::spawn_router_listener_with_engine(&users, sessions, core.clone());
    let post = |body: &str| {
        let auth = format!("Bearer {token}");
        let len = body.len().to_string();
        let headers: Vec<(&str, &str)> = vec![
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("Content-Length", &len),
        ];
        let request = http_common::build_request("/v1/query", &headers, body.as_bytes());
        let r = http_common::parse_single_response(&http_common::send_raw(
            addr,
            &request,
            AfterWrite::HalfClose,
        ));
        (r.status, String::from_utf8_lossy(&r.body).into_owned())
    };
    for word in quotable_words() {
        let column = column_of(word);
        for (table, allowed) in [
            (format!("closed_{word}"), false),
            (format!("open_{word}"), true),
        ] {
            for body in [
                format!(r#"{{"op":"scan","table":"{table}","limit":5,"explain":true}}"#),
                format!(r#"{{"op":"scan","table":"{table}","limit":5,"columns":["{column}"]}}"#),
                format!(
                    r#"{{"op":"scan","table":"{table}","limit":5,"filter":[{{"column":"{column}","op":"eq","value":7}}]}}"#
                ),
            ] {
                let (status, text) = post(&body);
                assert_eq!(status == 200, allowed, "{body}: {status} {text}");
                assert_eq!(text.contains("42501"), !allowed, "{body}: {text}");
            }
        }
        let (status, text) = post(&format!(r#"{{"op":"scan","table":"{word}","limit":5}}"#));
        assert!(
            status != 200 && text.contains("42501"),
            "{word}: {status} {text}"
        );
    }
}
