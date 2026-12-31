//! HTTP の書き込みの op が要する権限の行列（SQL-40・NOSQL-6・NOSQL-12・NOSQL-13・NOSQL-21 のポインタ。Issue #4675。設計記録:
//! `docs/design/privilege-check-paths.md` の「HTTP（NoSQL）表層の bound 書き込み入口」節）。
//!
//! 表の権限 `SELECT`・`INSERT`・`UPDATE`・`DELETE` の 16 通りの組を持つロールで各 op を流し、要る権限が 1 つでも
//! 足りなければ `42501` で何も書かないこと、ロールに束縛されない接続は権限の行に関係なく通ることを確かめる。占有を待つ間の
//! 変化は engine の `core/writer_precheck_tests.rs` が受け持つ。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};
use wire_server::http::session::store::{SessionRole, SessionStore};

use crate::common;
use crate::http_common::{self, temp_db, AfterWrite};

const S: u32 = 1;
const I: u32 = 2;
const U: u32 = 4;
const D: u32 = 8;
const TENANT: &str = "tenant-a";

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// 運用者（ロール `adm`）で流し、結果を文字列で返す。
fn admin(core: &EngineCore, sql: &str) -> String {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant(TENANT));
    s.bind_role_ids(1, 1);
    s.allow_ddl();
    match core.execute_sql_in_session(&ctx(), &mut s, sql) {
        Ok(r) => format!("{r:?}"),
        Err(e) => panic!("{sql}: {e}"),
    }
}

struct World {
    core: Arc<EngineCore>,
    addr: SocketAddr,
    /// `(表示名, 持つ権限, Bearer トークン)`。束縛の無い接続と、全権限の初期ロールは `None`。
    subjects: Vec<(String, Option<u32>, String)>,
    /// `(表示名, DDL の可否, Bearer トークン)`。
    ddl: Vec<(&'static str, bool, String)>,
    _g: temp_db::CleanupGuard,
}

fn world() -> World {
    let path = temp_db::unique_db_path("sql40-http-write-privileges");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let columns = vec![
        ColumnDef::new("lang", ColumnType::Text, true),
        ColumnDef::new("n", ColumnType::BigInt, true),
    ];
    storage
        .create_table(&TableSchema::new("docs", columns))
        .expect("docs");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    admin_role(&core, "adm");
    for mask in 0..16u32 {
        admin_role(&core, &format!("r{mask}"));
        for (bit, name) in [(S, "SELECT"), (I, "INSERT"), (U, "UPDATE"), (D, "DELETE")] {
            if mask & bit != 0 {
                admin(&core, &format!("GRANT {name} ON docs TO r{mask}"));
            }
        }
    }
    admin_role(&core, "boot");
    let sessions = SessionStore::new();
    let issue = |ddl: bool, role: Option<(u64, String, bool)>| {
        let role = role.map(|(role_id, role_name, all_object_privileges)| SessionRole {
            role_id,
            role_name,
            all_object_privileges,
        });
        sessions
            .issue_with_grant(ctx(), ddl, role, Instant::now())
            .expect("issue")
            .encoded()
            .to_string()
    };
    let role = |mask: u32| Some((2 + u64::from(mask), format!("r{mask}"), false));
    let mut subjects = vec![
        ("unbound".to_string(), None, issue(false, None)),
        (
            "bootstrap".to_string(),
            None,
            issue(false, Some((18, "boot".to_string(), true))),
        ),
    ];
    for mask in 0..16u32 {
        subjects.push((format!("r{mask}"), Some(mask), issue(false, role(mask))));
    }
    let ddl = vec![
        ("bound, no ddl", false, issue(false, role(15))),
        ("unbound, no ddl", false, issue(false, None)),
        ("bound, ddl", true, issue(true, role(0))),
        ("unbound, ddl", true, issue(true, None)),
    ];
    let core = Arc::new(core);
    let users = common::write_user_store_file(&[("alice", TENANT, "pw-alice")]);
    let addr = http_common::spawn_router_listener_with_engine(&users, sessions, core.clone());
    World {
        core,
        addr,
        subjects,
        ddl,
        _g: guard,
    }
}

fn admin_role(core: &EngineCore, name: &str) {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant(TENANT));
    let sql = format!("CREATE ROLE {name}");
    core.execute_sql_in_session(&ctx(), &mut s, &sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// 状態コードと本文。
fn post(w: &World, token: &str, body: &str) -> (u16, String) {
    let auth = format!("Bearer {token}");
    let len = body.len().to_string();
    let headers: Vec<(&str, &str)> = vec![
        ("Authorization", &auth),
        ("Content-Type", "application/json"),
        ("Content-Length", &len),
    ];
    let request = http_common::build_request("/v1/query", &headers, body.as_bytes());
    let raw = http_common::send_raw(w.addr, &request, AfterWrite::HalfClose);
    let r = http_common::parse_single_response(&raw);
    (r.status, String::from_utf8_lossy(&r.body).to_string())
}

/// `(名前, 本文, 要る権限)`。`{k}` は対象の既存の行、`{f}` は新しい行の id、`{op}` は一意な `operation_id`。
const OPS: [(&str, &str, u32); 14] = [
    (
        "insert",
        r#"{"op":"insert","table":"docs","rows":[{"id":{f},"lang":"new","n":1}],"operation_id":"{op}"}"#,
        I,
    ),
    (
        "insert returning",
        r#"{"op":"insert","table":"docs","rows":[{"id":{f},"lang":"new","n":1}],"operation_id":"{op}","returning":"*"}"#,
        I | S,
    ),
    (
        "upsert nothing",
        r#"{"op":"upsert","table":"docs","rows":[{"id":{f},"lang":"new","n":1}],"on_conflict":{"columns":["id"],"do":"nothing"},"operation_id":"{op}"}"#,
        I | S,
    ),
    (
        "upsert update, new row",
        r#"{"op":"upsert","table":"docs","rows":[{"id":{f},"lang":"new","n":1}],"on_conflict":{"columns":["id"],"do":"update"},"operation_id":"{op}"}"#,
        I | U | S,
    ),
    (
        "upsert update, conflict",
        r#"{"op":"upsert","table":"docs","rows":[{"id":{k},"lang":"new","n":7}],"on_conflict":{"columns":["id"],"do":"update"},"operation_id":"{op}"}"#,
        I | U | S,
    ),
    (
        "update by id",
        r#"{"op":"update","table":"docs","set":{"n":7},"where":{"id":{k}},"operation_id":"{op}"}"#,
        U | S,
    ),
    (
        "update by id returning",
        r#"{"op":"update","table":"docs","set":{"n":7},"where":{"id":{k}},"operation_id":"{op}","returning":"*"}"#,
        U | S,
    ),
    (
        "update by filter",
        r#"{"op":"update","table":"docs","set":{"n":7},"filter":[{"column":"lang","op":"eq","value":"k{k}"}],"operation_id":"{op}"}"#,
        U | S,
    ),
    (
        "update by filter returning",
        r#"{"op":"update","table":"docs","set":{"n":7},"filter":[{"column":"lang","op":"eq","value":"k{k}"}],"operation_id":"{op}","returning":"*"}"#,
        U | S,
    ),
    (
        "update partitioned",
        r#"{"op":"update","table":"docs","set":{"n":7},"filter":[{"column":"lang","op":"eq","value":"k{k}"}],"mode":"partitioned","operation_id":"{op}"}"#,
        U | S,
    ),
    (
        "delete by id",
        r#"{"op":"delete","table":"docs","where":{"id":{k}},"operation_id":"{op}"}"#,
        D | S,
    ),
    (
        "delete by id returning",
        r#"{"op":"delete","table":"docs","where":{"id":{k}},"operation_id":"{op}","returning":"*"}"#,
        D | S,
    ),
    (
        "delete by filter",
        r#"{"op":"delete","table":"docs","filter":[{"column":"lang","op":"eq","value":"k{k}"}],"operation_id":"{op}"}"#,
        D | S,
    ),
    (
        "delete partitioned",
        r#"{"op":"delete","table":"docs","filter":[{"column":"lang","op":"eq","value":"k{k}"}],"mode":"partitioned","operation_id":"{op}"}"#,
        D | S,
    ),
];

#[test]
fn every_missing_table_privilege_is_refused_and_unbound_sessions_pass() {
    let w = world();
    let mut wrong = Vec::new();
    let mut denied_body: Option<String> = None;
    let mut k = 0u64;
    let rows = || admin(&w.core, "SELECT id, lang, n FROM docs ORDER BY id");
    for (name, body, need) in OPS {
        for (subject, held, token) in &w.subjects {
            k += 1;
            admin(
                &w.core,
                &format!(
                    "INSERT INTO docs (id, lang, n) VALUES ({k}, 'k{k}', 0) USING OPERATION_ID 's{k}'"
                ),
            );
            let body = body
                .replace("{k}", &k.to_string())
                .replace("{f}", &(100_000 + k).to_string())
                .replace("{op}", &format!("w{k}"));
            let before = rows();
            let (status, answer) = post(&w, token, &body);
            let changed = rows() != before;
            let allowed = held.is_none_or(|held| held & need == need);
            let ok = if allowed {
                status == 200 && changed
            } else {
                // どの権限が足りないかで、応答の本文は変わらない。
                let first = denied_body.get_or_insert_with(|| answer.clone());
                status == 403 && answer.contains("42501") && !changed && *first == answer
            };
            if !ok {
                wrong.push(format!(
                    "{name} as {subject}: {status} {answer} changed={changed}, want allowed={allowed}"
                ));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// DDL の op は、表の全権限があっても DDL の権限が無ければ `42501`。表の有無で応答は変わらない。
#[test]
fn ddl_ops_need_the_ddl_privilege() {
    let w = world();
    for (i, (subject, allowed, token)) in w.ddl.iter().enumerate() {
        let create = format!(
            r#"{{"op":"create_table","table":"made{i}","columns":[{{"name":"n","type":"bigint"}}]}}"#
        );
        let alter = |table: &str| {
            format!(
                r#"{{"op":"alter_table","table":"{table}","add_column":{{"name":"m","type":"bigint"}}}}"#
            )
        };
        let alter_made = alter(&format!("made{i}"));
        let drop_made = format!(r#"{{"op":"drop_table","table":"made{i}"}}"#);
        let drop_docs = r#"{"op":"drop_table","table":"docs"}"#.to_string();
        if *allowed {
            for body in [&create, &alter_made, &drop_made] {
                let (status, answer) = post(&w, token, body);
                assert_eq!(status, 200, "{subject}: {body}: {answer}");
            }
        } else {
            let answers = [&create, &alter_made, &alter("docs"), &drop_made, &drop_docs]
                .map(|body| post(&w, token, body));
            for (status, answer) in &answers {
                assert_eq!(*status, 403, "{subject}: {answer}");
                assert!(answer.contains("42501"), "{subject}: {answer}");
            }
            assert!(answers.iter().all(|a| *a == answers[0]), "{subject}");
        }
    }
    admin(&w.core, "SELECT id FROM docs LIMIT 1");
}
