//! 拡張クエリの Parse は、読み取り権限の無いロールへ列の有無・型で違う応答を返さない（SQL-40 のポインタ）。
//!
//! Parse の型推論はカタログの列型で固定の誤り（`42601` 等）を返すため、権限の判定より先に返すと、
//! 列の型と存在を区別できた。権限の無い主体には、どの列を指しても同じ応答を返す。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::params::DeclaredParamType;
use engine::sql::transaction::SessionTransaction;

use crate::sql3748_common::{auto, base_world, ctx, session_for, verdict};

/// `rb` は権限なし、`rc` は `ka (id, s)` の列単位の権限だけ、`rd` は表の権限あり。`ka` は行ポリシーを持つ。
fn world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = base_world(label, false);
    let mut operator = session_for("alice");
    operator.allow_ddl();
    for sql in [
        "CREATE TABLE ka (id BIGINT PRIMARY KEY, s TEXT, v VARCHAR(8), k INTEGER, b BOOLEAN, \
         c CHAR(3), ts TIMESTAMP, j JSONB, ar TEXT[])",
        "CREATE TABLE kb (id BIGINT PRIMARY KEY, aid INTEGER)",
        "CREATE ROLE ra",
        "CREATE ROLE rb",
        "CREATE ROLE rc",
        "CREATE ROLE rd",
        "ALTER TABLE ka ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON ka USING (k > 0)",
    ] {
        let out = verdict(&core.execute_sql_in_session(&ctx("alice"), &mut operator, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    // 作成順の先頭のロール（`ra`）はすべての権限を持つ主体として権限を配る。
    let mut owner = SessionState::default();
    assert!(owner.bind_resolution_tenant("alice"));
    owner.bind_role_ids(1, 1);
    owner.allow_ddl();
    for sql in [
        "GRANT SELECT (id, s) ON ka TO rc",
        "GRANT SELECT ON kb TO rc",
        "GRANT SELECT, INSERT, UPDATE ON ka TO rd",
        "GRANT SELECT ON kb TO rd",
    ] {
        let out = verdict(&core.execute_sql_in_session(&ctx("alice"), &mut owner, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    auto(&core, "alice", "INSERT INTO kb (id, aid) VALUES (1, 1)");
    (core, g)
}

/// `tenant` のロールのセッション。ID は作成順（`ra`=1・`rb`=2・`rc`=3・`rd`=4）。
fn role_session(tenant: &str, role: u64) -> SessionState {
    let mut session = SessionState::default();
    assert!(session.bind_resolution_tenant(tenant));
    session.bind_role_ids(role, role);
    session
}

/// 拡張クエリの Parse → Describe → Bind → Execute と簡易クエリの応答。
fn respond(
    core: &EngineCore,
    tenant: &str,
    session: &mut SessionState,
    sql: &str,
    declared: Option<DeclaredParamType>,
    value: Option<&str>,
) -> String {
    let parsed =
        core.parse_sql_prepared_with_declared_in_session(session, sql, &[declared, declared]);
    let extended = match parsed {
        Err(e) => format!("parse {}", e.wire_code()),
        Ok(prepared) => {
            let values: Vec<_> = (0..prepared.param_count())
                .map(|_| value.map(|v| v.as_bytes().to_vec()))
                .collect();
            let described = core
                .describe_prepared_in_session(session, &prepared)
                .err()
                .map(|e| e.wire_code());
            let executed = core
                .bind_prepared_in_session(session, &prepared, &values)
                .and_then(|p| core.execute_parsed_in_session(&ctx(tenant), session, &p))
                .err()
                .map(|e| e.wire_code());
            format!("describe {described:?} execute {executed:?}")
        }
    };
    let literal = sql
        .replace("$1", "'1'")
        .replace("$2", "'1'")
        .replace("$3", "'1'");
    let simple = core
        .execute_sql_in_session(&ctx(tenant), session, &literal)
        .err()
        .map(|e| e.wire_code());
    format!("{extended} / simple {simple:?}")
}

const BODY: &str = "SELECT t.id FROM (SELECT a.id AS id FROM ka AS a JOIN kb AS x ON a.id = x.id \
                    WHERE {w}) AS t";

const LATERAL: &str = "SELECT t.id FROM ka AS t, LATERAL (SELECT s FROM ka x WHERE x.s = t.s AND \
                       x.{c} = $1) l";

/// `{c}` を列名に置き換える文。
fn templates() -> Vec<String> {
    let mut out: Vec<String> = [
        "a.{c} LIKE $1",
        "a.{c} = $1",
        "a.{c} IN ($1, $2)",
        "a.{c} = $1::text",
        "a.{c} = NULL",
        "a.{c} = $1 AND true",
        "a.id = $1 AND a.{c} = NULL",
    ]
    .iter()
    .map(|w| BODY.replace("{w}", w))
    .collect();
    out.extend(
        [
            "SELECT id FROM ka WHERE {c} = $1",
            "SELECT id FROM ka WHERE {c} LIKE $1",
            "SELECT id FROM ka WHERE {c} IN ($1, $2)",
            "SELECT id FROM ka WHERE {c} = $1::text",
            "SELECT id FROM ka WHERE {c} + $1 > 0",
            "SELECT id FROM ka WHERE length({c}) = $1",
            "SELECT id FROM ka ORDER BY {c} LIMIT $1",
            LATERAL,
            "SELECT m.id FROM ka AS m JOIN kb AS e ON m.id = e.id JOIN (SELECT a.id AS did FROM ka AS a \
             JOIN kb AS x ON a.id = x.id) AS d ON m.id = d.did WHERE m.{c} = $1",
            "SELECT a.id FROM ka AS a JOIN kb AS x ON a.id = x.id WHERE a.{c} = $1",
            "SELECT a.id FROM ka AS a JOIN kb AS x ON a.id = x.id WHERE a.{c} = NULL",
            "UPDATE ka SET {c} = $1 WHERE id = 1 USING OPERATION_ID 'op-u'",
            "INSERT INTO ka (id, {c}) VALUES (9, $1) USING OPERATION_ID 'op-i'",
            "INSERT INTO ka (id, k) VALUES (9, 1) ON CONFLICT (id) DO UPDATE SET {c} = ka.{c} + $1 \
             USING OPERATION_ID 'op-x'",
            "UPDATE kb SET aid = 1 FROM ka AS a WHERE a.id = kb.id AND a.{c} = $1 \
             USING OPERATION_ID 'op-j'",
            "MERGE INTO ka AS t USING kb AS y ON t.id = y.id WHEN MATCHED THEN UPDATE SET {c} = $1 \
             USING OPERATION_ID 'op-m'",
        ]
        .map(String::from),
    );
    out
}

fn assert_uniform(core: &EngineCore, tenant: &str, role: u64, columns: &[&str]) {
    let mut failures = Vec::new();
    for template in templates() {
        for declared in [
            None,
            Some(DeclaredParamType::Int4),
            Some(DeclaredParamType::Bool),
        ] {
            for value in [Some("1"), None] {
                let mut seen: Vec<(String, &str)> = Vec::new();
                for column in columns {
                    // LATERAL の本文の無い列は、束縛段が権限より先に `42703` を返す（簡易クエリも同じ。
                    // `main` からの挙動で、PostgreSQL の応答と同じ）。型推論とは別の経路。
                    // tracked: #4532
                    if template == LATERAL && *column == "nosuch" {
                        continue;
                    }
                    let mut session = role_session(tenant, role);
                    let sql = template.replace("{c}", column);
                    let out = respond(core, tenant, &mut session, &sql, declared, value);
                    if !seen.iter().any(|(o, _)| *o == out) {
                        seen.push((out, column));
                    }
                }
                if seen.len() != 1 {
                    failures.push(format!("{template} {declared:?} {value:?}: {seen:?}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "role {role}:\n{}", failures.join("\n"));
}

#[test]
fn responses_without_select_privilege_do_not_depend_on_the_column() {
    let (core, _g) = world("sql4532-parse-priv");
    assert_uniform(
        &core,
        "alice",
        2,
        &["id", "s", "v", "k", "b", "c", "ts", "j", "ar", "nosuch"],
    );
}

// 無い列名は、実行段の列の解決が権限より先に `42703` を返すため含めない（PostgreSQL と同じ）。
#[test]
fn responses_with_column_privileges_do_not_depend_on_ungranted_columns() {
    let (core, _g) = world("sql4532-parse-column");
    assert_uniform(&core, "alice", 3, &["v", "k", "b", "c", "ts", "j", "ar"]);
}

#[test]
fn responses_of_another_tenant_do_not_depend_on_the_column() {
    let (core, _g) = world("sql4532-parse-tenant");
    let mut operator = session_for("bob");
    operator.allow_ddl();
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        let out = verdict(&core.execute_sql_in_session(&ctx("bob"), &mut operator, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    assert_uniform(
        &core,
        "bob",
        2,
        &["id", "s", "v", "k", "b", "c", "ts", "j", "ar", "nosuch"],
    );
}

/// 権限のある主体の応答は変わらない（型の合わない位置は Parse で固定の誤り）。
#[test]
fn privileged_roles_keep_the_parse_time_type_errors() {
    let (core, _g) = world("sql4532-parse-granted");
    for (w, code) in [("a.k LIKE $1", "42601"), ("a.b = $1", "42601")] {
        for session in [role_session("alice", 4), session_for("alice")] {
            let out = core
                .parse_sql_prepared_with_declared_in_session(&session, &BODY.replace("{w}", w), &[])
                .err()
                .map(|e| e.wire_code());
            assert_eq!(out, Some(code), "{w}");
        }
    }
}

/// 宣言型の合わない `LIKE $n` は、`=` と同じく `42883`（PostgreSQL と同じ）。
#[test]
fn like_parameters_reject_declared_types_as_equality_does() {
    let (core, _g) = world("sql4532-parse-declared");
    for declared in [DeclaredParamType::Int4, DeclaredParamType::Bool] {
        for w in ["a.s LIKE $1", "a.s = $1", "a.v LIKE $1"] {
            let out = core
                .parse_sql_prepared_with_declared_in_session(
                    &session_for("alice"),
                    &BODY.replace("{w}", w),
                    &[Some(declared)],
                )
                .err()
                .map(|e| e.wire_code());
            assert_eq!(out, Some("42883"), "{w} {declared:?}");
        }
    }
}

/// 照合順序つきの列の定数の項の `0A000` は束縛段が返すため、権限の無いロールには出ない。
#[test]
fn collated_columns_stay_hidden_without_select_privilege() {
    let (core, _g) = world("sql4532-parse-collation");
    let mut operator = session_for("alice");
    operator.allow_ddl();
    let out = core.execute_sql_in_session(
        &ctx("alice"),
        &mut operator,
        "CREATE TABLE kn (id BIGINT PRIMARY KEY, n TEXT COLLATE \"ja-x-icu\", s TEXT)",
    );
    assert!(!verdict(&out).contains('|'), "{}", verdict(&out));
    for column in ["n", "s", "nosuch"] {
        let mut session = role_session("alice", 2);
        let sql =
            format!("SELECT a.id FROM kn AS a JOIN kb AS x ON a.id = x.id WHERE a.{column} = NULL");
        let out = respond(&core, "alice", &mut session, &sql, None, None);
        assert_eq!(out, "parse 42501 / simple Some(\"42501\")", "{column}");
    }
}

/// LATERAL の本文の `$n` の形は、権限のある主体が文字列の列で受理される（上の比較が形の拒否だけを
/// 見ていないことの確認）。
#[test]
fn lateral_template_is_an_accepted_shape() {
    let (core, _g) = world("sql4532-parse-lateral");
    let mut session = session_for("alice");
    let sql = LATERAL.replace("{c}", "s");
    let out = respond(&core, "alice", &mut session, &sql, None, Some("x"));
    assert_eq!(out, "describe None execute None / simple None");
}

/// 他テナントの SCHEMA 配下の表は、どの列を指しても同じ応答になる。
#[test]
fn another_tenants_schema_responds_uniformly() {
    let (core, _g) = world("sql4532-parse-schema");
    let mut operator = session_for("alice");
    operator.allow_ddl();
    for sql in [
        "CREATE SCHEMA hidden",
        "CREATE TABLE hidden.t (id BIGINT PRIMARY KEY, s TEXT, k INTEGER)",
    ] {
        let out = verdict(&core.execute_sql_in_session(&ctx("alice"), &mut operator, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    let mut bob = session_for("bob");
    bob.allow_ddl();
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        let out = verdict(&core.execute_sql_in_session(&ctx("bob"), &mut bob, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    let template = BODY
        .replace("{w}", "a.{c} LIKE $1")
        .replace("ka AS a", "hidden.t AS a");
    let mut seen: Vec<String> = Vec::new();
    for column in ["id", "s", "k", "nosuch"] {
        let mut session = role_session("bob", 2);
        let sql = template.replace("{c}", column);
        let out = respond(&core, "bob", &mut session, &sql, None, Some("x"));
        if !seen.contains(&out) {
            seen.push(out);
        }
    }
    assert_eq!(seen.len(), 1, "{seen:?}");
}

/// 所有者（ロール 1）として `txn` で文を実行する。
fn run_as_owner<'e>(
    core: &'e EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    sql: &str,
) {
    session.bind_role_ids(1, 1);
    let out = verdict(&core.execute_sql_in_txn(&ctx("alice"), session, txn, sql));
    assert!(!out.contains('|'), "{sql}: {out}");
}

/// DDL の権限を持たないロール `role` のセッションで `txn` の Parse を行い、誤りのコードを返す。
fn parse_as<'e>(
    core: &'e EngineCore,
    txn: &SessionTransaction<'e>,
    role: u64,
    sql: &str,
) -> Option<&'static str> {
    core.parse_sql_prepared_with_declared_in_txn(&role_session("alice", role), txn, sql, &[])
        .err()
        .map(|e| e.wire_code())
}

/// 明示 Tx の Parse は、その Tx の未 commit の `GRANT`・`REVOKE`・`CREATE ROLE` を反映した権限で判定する。
#[test]
fn parse_in_a_transaction_follows_its_own_grants() {
    let (core, _g) = world("sql4532-parse-txn");
    let sql = BODY.replace("{w}", "a.k LIKE $1");
    let mut session = role_session("alice", 1);
    session.allow_ddl();
    let mut txn = core.new_session_transaction();
    run_as_owner(&core, &mut session, &mut txn, "BEGIN");
    assert_eq!(parse_as(&core, &txn, 2, &sql), Some("42501"));
    run_as_owner(&core, &mut session, &mut txn, "GRANT SELECT ON ka TO rb");
    run_as_owner(&core, &mut session, &mut txn, "GRANT SELECT ON kb TO rb");
    assert_eq!(parse_as(&core, &txn, 2, &sql), Some("42601"));
    run_as_owner(&core, &mut session, &mut txn, "REVOKE SELECT ON ka FROM rd");
    assert_eq!(parse_as(&core, &txn, 4, &sql), Some("42501"));
    // 同じ Tx で作ったロール（作成順で 5）。
    run_as_owner(&core, &mut session, &mut txn, "CREATE ROLE re");
    assert_eq!(parse_as(&core, &txn, 5, &sql), Some("42501"));
    run_as_owner(&core, &mut session, &mut txn, "GRANT SELECT ON ka TO re");
    run_as_owner(&core, &mut session, &mut txn, "GRANT SELECT ON kb TO re");
    assert_eq!(parse_as(&core, &txn, 5, &sql), Some("42601"));
    run_as_owner(&core, &mut session, &mut txn, "ROLLBACK");
}

/// 再 Parse の型の誤りの前の権限の判定も、その Tx の未 commit の `GRANT` を反映する（反映しないと
/// `42501` になる）。
#[test]
fn reparse_in_a_transaction_follows_its_own_grants() {
    let (core, _g) = world("sql4532-reparse-txn");
    let mut owner = role_session("alice", 1);
    owner.allow_ddl();
    let mut txn = core.new_session_transaction();
    for sql in [
        "BEGIN",
        "GRANT SELECT ON ka TO rb",
        "GRANT SELECT ON kb TO rb",
    ] {
        run_as_owner(&core, &mut owner, &mut txn, sql);
    }
    let reader = role_session("alice", 2);
    let prepared = core
        .parse_sql_prepared_with_declared_in_txn(
            &reader,
            &txn,
            &BODY.replace("{w}", "a.s LIKE $1"),
            &[],
        )
        .expect("parse");
    run_as_owner(
        &core,
        &mut owner,
        &mut txn,
        "ALTER TABLE ka ALTER COLUMN s TYPE INTEGER USING 0",
    );
    let out = core
        .refresh_prepared_in_txn(&reader, &txn, &std::sync::Arc::new(prepared))
        .err()
        .map(|e| e.wire_code());
    assert_eq!(out, Some("42601"));
    run_as_owner(&core, &mut owner, &mut txn, "ROLLBACK");
}
