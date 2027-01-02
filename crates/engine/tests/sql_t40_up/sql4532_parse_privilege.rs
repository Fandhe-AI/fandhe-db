//! 拡張クエリの Parse が失敗しても、参照する relation のどれかに権限を 1 つも持たないロールには
//! 型に依らない `42501` を返す（SQL-40 のポインタ。親 #3562・#4532）。簡易クエリと `COPY` も同じ順番で判定する。
//!
//! 権限を 1 つでも持つロール（列単位の権限だけを含む）と運用者の応答は変えない。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::params::DeclaredParamType;
use engine::sql::transaction::SessionTransaction;

use crate::sql3748_common::{auto, base_world, ctx, session_for, verdict};

/// `rb` は権限なし、`rc` は `ka (id, s)` の列単位の権限だけ、`rd` は表の権限あり、`re` は `ka` の `INSERT` だけ。
/// `ka` は行ポリシーを持つ。`kv` は `kc` のビュー。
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
        "CREATE ROLE re",
        "CREATE TABLE kc (id BIGINT PRIMARY KEY, s TEXT, k INTEGER)",
        "CREATE VIEW kv AS SELECT id, s, k FROM kc",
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
        "GRANT INSERT ON ka TO re",
    ] {
        let out = verdict(&core.execute_sql_in_session(&ctx("alice"), &mut owner, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    auto(&core, "alice", "INSERT INTO kb (id, aid) VALUES (1, 1)");
    (core, g)
}

/// `tenant` のロールのセッション。ID は作成順（`ra`=1・`rb`=2・`rc`=3・`rd`=4・`re`=5）。
fn role_session(tenant: &str, role: u64) -> SessionState {
    let mut session = SessionState::default();
    assert!(session.bind_resolution_tenant(tenant));
    session.bind_role_ids(role, role);
    session
}

/// bob の `rb` の ID（ロール ID は全テナントの通し番号で、alice の 5 つと bob の `ra` の次）。
const BOB_RB: u64 = 7;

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
            "SELECT a.id FROM kb AS a WHERE a.id IN (SELECT id FROM ka WHERE {c} = $1)",
            "SELECT a.id FROM kb AS a WHERE EXISTS (SELECT 1 FROM ka AS x WHERE x.{c} = $1)",
            "WITH w AS (SELECT id FROM ka WHERE {c} = $1) SELECT id FROM w",
            "SELECT id FROM kb UNION SELECT id FROM ka WHERE {c} = $1",
            "SELECT count(*) FROM ka WHERE {c} = $1",
            "SELECT a.id FROM kb AS y, ka AS a WHERE a.{c} = $1",
            "INSERT INTO kb (id) SELECT id FROM ka WHERE {c} = $1 USING OPERATION_ID 'op-is'",
            "UPDATE ka SET k = 1 WHERE {c} = $1 USING OPERATION_ID 'op-uw'",
            "DELETE FROM ka WHERE {c} = $1 USING OPERATION_ID 'op-d'",
            "DELETE FROM kb USING ka AS a WHERE a.id = kb.id AND a.{c} = $1 USING OPERATION_ID 'op-du'",
            "SELECT {c} FROM ka WHERE id = 1 FOR UPDATE",
            "EXPLAIN SELECT id FROM ka WHERE {c} = $1",
            "SELECT id FROM kv WHERE {c} = $1",
            "COPY (SELECT {c} FROM ka WHERE k + 'a' > 0) TO STDOUT",
        ]
        .map(String::from),
    );
    out
}

/// 拡張クエリの Parse の誤りのコード。
fn parse_code(
    core: &EngineCore,
    session: &SessionState,
    sql: &str,
    declared: Option<DeclaredParamType>,
) -> Option<&'static str> {
    core.parse_sql_prepared_with_declared_in_session(session, sql, &[declared, declared])
        .err()
        .map(|e| e.wire_code())
}

fn assert_every_parse_is_denied(core: &EngineCore, tenant: &str, role: u64) {
    let mut failures = Vec::new();
    for template in templates() {
        for declared in [
            None,
            Some(DeclaredParamType::Int4),
            Some(DeclaredParamType::Bool),
        ] {
            for column in ["id", "s", "v", "k", "b", "c", "ts", "j", "ar", "nosuch"] {
                let session = role_session(tenant, role);
                let sql = template.replace("{c}", column);
                let out = parse_code(core, &session, &sql, declared);
                if out != Some("42501") {
                    failures.push(format!("{sql} {declared:?}: {out:?}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "role {role}:\n{}", failures.join("\n"));
}

#[test]
fn roles_without_any_privilege_get_the_same_denial_for_every_statement() {
    let (core, _g) = world("sql4532-parse-priv");
    assert_every_parse_is_denied(&core, "alice", 2);
}

#[test]
fn another_tenants_role_gets_the_same_denial_for_every_statement() {
    let (core, _g) = world("sql4532-parse-tenant");
    let mut operator = session_for("bob");
    operator.allow_ddl();
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        let out = verdict(&core.execute_sql_in_session(&ctx("bob"), &mut operator, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    assert_every_parse_is_denied(&core, "bob", BOB_RB);
}

/// 権限を 1 つでも持つロール（表・列・別の種類の権限）の応答は、運用者と同じ誤りのまま。運用者が成功する文は、文に必要な権限を
/// 持つロールだけが成功し、ほかは `42501` になる。
#[test]
fn roles_with_any_privilege_keep_their_errors() {
    let (core, _g) = world("sql4532-parse-some");
    let templates = [
        "SELECT id FROM ka WHERE {c} LIKE $1",
        "SELECT id FROM ka WHERE {c} + $1 > 0",
        "UPDATE ka SET {c} = $1 WHERE id = 1 USING OPERATION_ID 'op-u'",
    ];
    let (mut accepted, mut denied) = (0usize, 0usize);
    for template in templates {
        for column in ["s", "k", "b", "nosuch"] {
            let sql = template.replace("{c}", column);
            let operator = parse_code(&core, &session_for("alice"), &sql, None);
            // `rc`（`id`・`s` の列単位の `SELECT`）・`rd`（表の `SELECT`・`UPDATE`）・`re`（`INSERT` だけ）。無い列は権限の
            // 対象にならない（後の段が `42703` にする）。
            let reads = template.starts_with("SELECT") && column != "k" && column != "b";
            for (role, permitted) in [(3, reads), (4, true), (5, false)] {
                let out = parse_code(&core, &role_session("alice", role), &sql, None);
                let expected = match operator {
                    None if !permitted => Some("42501"),
                    same => same,
                };
                assert_eq!(out, expected, "{role} {sql}");
                accepted += usize::from(out.is_none());
                denied += usize::from(out == Some("42501"));
            }
        }
    }
    assert!(accepted > 0 && denied > 0, "{accepted} {denied}");
}

/// ビューは、ビュー自身の権限で判定する。
#[test]
fn views_are_judged_by_their_own_privileges() {
    let (core, _g) = world("sql4532-parse-view");
    let sql = "SELECT id FROM kv WHERE k LIKE $1";
    assert_eq!(
        parse_code(&core, &role_session("alice", 4), sql, None),
        Some("42501")
    );
    let mut owner = role_session("alice", 1);
    owner.allow_ddl();
    let out = core.execute_sql_in_session(&ctx("alice"), &mut owner, "GRANT SELECT ON kv TO rb");
    assert!(!verdict(&out).contains('|'), "{}", verdict(&out));
    assert_eq!(
        parse_code(&core, &role_session("alice", 2), sql, None),
        Some("42601")
    );
}

/// 参照先が無いだけの文は `42P01` のまま。権限の無い relation と併せた文は型に依らず `42501`。
#[test]
fn missing_relations_keep_their_error_unless_another_relation_is_denied() {
    let (core, _g) = world("sql4532-parse-missing");
    let session = role_session("alice", 2);
    for sql in [
        "SELECT id FROM nosuch WHERE id = $1",
        "SELECT a.id FROM nosuch AS a JOIN other AS b ON a.id = b.id",
    ] {
        assert_eq!(
            parse_code(&core, &session, sql, None),
            parse_code(&core, &session_for("alice"), sql, None),
            "{sql}"
        );
    }
    for w in ["a.k LIKE $1", "a.s LIKE $1"] {
        let sql = format!("SELECT a.id FROM ka AS a JOIN nosuch AS b ON a.id = b.id WHERE {w}");
        assert_eq!(
            parse_code(&core, &session, &sql, None),
            Some("42501"),
            "{w}"
        );
    }
}

/// `public` が見えない `search_path` では、参照ゲートを権限より先に判定する（表の有無を区別させない）。
#[test]
fn the_search_path_gate_precedes_the_privilege_check() {
    let (core, _g) = world("sql4532-parse-path");
    let mut session = role_session("alice", 2);
    let out = core.execute_sql_in_session(&ctx("alice"), &mut session, "SET search_path = s0");
    assert!(!verdict(&out).contains('|'), "{}", verdict(&out));
    // `LIKE $1`・`+ $1` は、`$n` を置ける位置でないことが表を引く前に分かるため、表・列によらず `42601` のまま。
    for (template, code) in [
        ("SELECT id FROM {t} WHERE {c} LIKE $1", "42601"),
        ("SELECT id FROM {t} WHERE {c} + $1 > 0", "42601"),
        ("SELECT id FROM {t} WHERE {c} LIKE 'x'", "42P01"),
        ("SELECT id FROM {t} WHERE {c} = $1", "42P01"),
    ] {
        for table in ["ka", "nosuch"] {
            for column in ["k", "s", "nosuch"] {
                let sql = template.replace("{t}", table).replace("{c}", column);
                assert_eq!(parse_code(&core, &session, &sql, None), Some(code), "{sql}");
            }
        }
    }
}

/// SCHEMA の USAGE の無いロールは、型の合否によらず Parse が `42501`。
#[test]
fn schema_usage_is_checked_at_parse_whether_or_not_the_types_match() {
    let (core, _g) = world("sql4532-parse-usage");
    let mut operator = session_for("alice");
    operator.allow_ddl();
    for sql in [
        "CREATE SCHEMA hidden",
        "CREATE TABLE hidden.t (id BIGINT PRIMARY KEY, s TEXT, k INTEGER)",
    ] {
        let out = verdict(&core.execute_sql_in_session(&ctx("alice"), &mut operator, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    let mut owner = role_session("alice", 1);
    owner.allow_ddl();
    let grant = |owner: &mut SessionState, sql: &str| {
        let out = verdict(&core.execute_sql_in_session(&ctx("alice"), owner, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    };
    grant(&mut owner, "GRANT SELECT ON hidden.t TO rb");
    let statements = [
        "SELECT id FROM hidden.t WHERE s = $1",
        "SELECT id FROM hidden.t WHERE k LIKE $1",
        "SELECT id FROM hidden.t WHERE nosuch = $1",
    ];
    for sql in statements {
        let out = parse_code(&core, &role_session("alice", 2), sql, None);
        assert_eq!(out, Some("42501"), "{sql}");
    }
    grant(&mut owner, "GRANT USAGE ON SCHEMA hidden TO rb");
    for sql in statements {
        let out = parse_code(&core, &role_session("alice", 2), sql, None);
        assert_eq!(
            out,
            parse_code(&core, &session_for("alice"), sql, None),
            "{sql}"
        );
    }
}

/// 権限のある主体の応答は変わらない（型の合わない位置は Parse で固定の誤り）。
#[test]
fn privileged_roles_keep_the_parse_time_type_errors() {
    let (core, _g) = world("sql4532-parse-granted");
    for (w, code) in [("a.k NOT LIKE $1", "42601"), ("a.b = $1", "42601")] {
        for session in [role_session("alice", 4), session_for("alice")] {
            let out = core
                .parse_sql_prepared_with_declared_in_session(&session, &BODY.replace("{w}", w), &[])
                .err()
                .map(|e| e.wire_code());
            assert_eq!(out, Some(code), "{w}");
        }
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

/// 他テナントの SCHEMA 配下の表は、無い SCHEMA と区別できない。
#[test]
fn another_tenants_schema_looks_missing() {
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
    for column in ["id", "s", "k", "nosuch"] {
        let session = role_session("bob", BOB_RB);
        let sql = format!("SELECT id FROM hidden.t WHERE {column} LIKE $1");
        let other = parse_code(&core, &session, &sql, None);
        let missing = parse_code(&core, &session, &sql.replace("hidden", "nowhere"), None);
        assert_eq!(other, missing, "{column}");
    }
}

/// SCHEMA `{r}` を参照する文の種類。`{r}` は修飾した関係名。
const SCHEMA_REFERENCES: &[&str] = &[
    "SELECT id FROM {r}",
    "SELECT id FROM {r} WHERE k = $1",
    "SELECT id FROM {r} WHERE k LIKE $1",
    "SELECT id FROM {r} WHERE nosuch = $1",
    "SELECT a.id FROM {r} AS a JOIN {r} AS b ON a.id = b.id",
    "SELECT t.id FROM (SELECT id FROM {r}) AS t",
    "INSERT INTO {r} (id) VALUES (1)",
    "UPDATE {r} SET k = 1",
    "DELETE FROM {r}",
    "TRUNCATE {r}",
    "COPY {r} TO STDOUT",
    "EXPLAIN SELECT id FROM {r}",
    "DECLARE c CURSOR FOR SELECT id FROM {r}",
];

/// 無い SCHEMA を参照する文の SQLSTATE。列の修飾（`a.id`）が残る文は、SCHEMA の解決の誤りより構文の誤り `42601` を優先する
/// （`sql::relation_name` の既存の規則。実在しない SCHEMA でも他テナントの SCHEMA でも同じ）。
fn missing_schema_code(template: &str) -> &'static str {
    if template.contains(" AS ") {
        "42601|"
    } else {
        "3F000|"
    }
}

/// 拡張クエリの Parse の応答（受理は `ok`、失敗は `<SQLSTATE>|<文言>`）。
fn parse_response(core: &EngineCore, session: &SessionState, sql: &str) -> String {
    core.parse_sql_prepared_with_declared_in_session(session, sql, &[])
        .map_or_else(|e| format!("{}|{e}", e.wire_code()), |_| "ok".to_string())
}

/// 簡易クエリの応答（`$1` は定数にする）。
fn simple_response(
    core: &EngineCore,
    tenant: &str,
    session: &mut SessionState,
    sql: &str,
) -> String {
    verdict(&core.execute_sql_in_session(&ctx(tenant), session, &sql.replace("$1", "'1'")))
}

/// alice の SCHEMA `hidden`（表 `t`）を作る。
fn create_hidden_schema(core: &EngineCore) {
    let mut operator = session_for("alice");
    operator.allow_ddl();
    for sql in [
        "CREATE SCHEMA hidden",
        "CREATE TABLE hidden.t (id BIGINT PRIMARY KEY, s TEXT, k INTEGER)",
    ] {
        let out = verdict(&core.execute_sql_in_session(&ctx("alice"), &mut operator, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    }
}

/// 別テナントに同じ名前の SCHEMA・表があるかどうかで、Parse の応答は文言まで変わらない。どの文も、どこにも無い SCHEMA と同じ
/// 応答（SCHEMA の名前だけが違う）。
#[test]
fn schemas_of_other_tenants_never_change_the_parse_response() {
    let observe = |exists: bool| {
        let (core, _g) = world(&format!("sql4532-parse-foreign-{exists}"));
        if exists {
            create_hidden_schema(&core);
        }
        let mut bob = session_for("bob");
        bob.allow_ddl();
        for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
            let out = verdict(&core.execute_sql_in_session(&ctx("bob"), &mut bob, sql));
            assert!(!out.contains('|'), "{sql}: {out}");
        }
        let mut out = Vec::new();
        for template in SCHEMA_REFERENCES {
            for relation in ["hidden.t", "hidden.nosuch"] {
                let sql = template.replace("{r}", relation);
                for session in [role_session("bob", BOB_RB), session_for("bob")] {
                    let response = parse_response(&core, &session, &sql);
                    assert!(
                        response.starts_with(missing_schema_code(template)),
                        "{sql}: {response}"
                    );
                    let nowhere =
                        parse_response(&core, &session, &sql.replace("hidden", "nowhere"));
                    assert_eq!(response, nowhere.replace("nowhere", "hidden"), "{sql}");
                    out.push((sql.clone(), response));
                }
            }
        }
        out
    };
    assert_eq!(observe(true), observe(false));
}

/// 同じテナントの SCHEMA の USAGE が無いロールには、表の有無・列・型によらず簡易クエリと同じ `42501`。無い SCHEMA は無い SCHEMA の
/// 誤りのまま。USAGE を付けると、無い表は運用者と同じ `42P01` に戻る。
#[test]
fn missing_relations_in_a_schema_without_usage_look_like_existing_ones() {
    let (core, _g) = world("sql4532-parse-usage-missing");
    create_hidden_schema(&core);
    let mut reader = role_session("alice", 2);
    let denied = simple_response(&core, "alice", &mut reader, "SELECT id FROM hidden.t");
    assert!(denied.starts_with("42501|"), "{denied}");
    for template in SCHEMA_REFERENCES {
        for relation in ["hidden.t", "hidden.nosuch"] {
            let sql = template.replace("{r}", relation);
            assert_eq!(parse_response(&core, &reader, &sql), denied, "{sql}");
        }
        let missing_schema = template.replace("{r}", "nowhere.t");
        let response = parse_response(&core, &reader, &missing_schema);
        assert!(
            response.starts_with(missing_schema_code(template)),
            "{missing_schema}: {response}"
        );
    }
    let missing = "SELECT id FROM hidden.nosuch WHERE k = $1";
    assert_eq!(
        simple_response(&core, "alice", &mut reader, missing),
        denied
    );
    let mut owner = role_session("alice", 1);
    owner.allow_ddl();
    let grant = "GRANT USAGE ON SCHEMA hidden TO rb";
    let out = verdict(&core.execute_sql_in_session(&ctx("alice"), &mut owner, grant));
    assert!(!out.contains('|'), "{out}");
    let with_usage = parse_response(&core, &reader, missing);
    assert!(with_usage.starts_with("42P01|"), "{with_usage}");
    assert_eq!(
        with_usage,
        parse_response(&core, &session_for("alice"), missing)
    );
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
    let sql = "SELECT id FROM ka WHERE k LIKE $1".to_string();
    let mut session = role_session("alice", 1);
    session.allow_ddl();
    let mut txn = core.new_session_transaction();
    run_as_owner(&core, &mut session, &mut txn, "BEGIN");
    assert_eq!(parse_as(&core, &txn, 2, &sql), Some("42501"));
    run_as_owner(&core, &mut session, &mut txn, "GRANT SELECT ON ka TO rb");
    run_as_owner(&core, &mut session, &mut txn, "GRANT SELECT ON kb TO rb");
    assert_eq!(parse_as(&core, &txn, 2, &sql), Some("42601"));
    run_as_owner(
        &core,
        &mut session,
        &mut txn,
        "REVOKE SELECT, INSERT, UPDATE ON ka FROM rd",
    );
    assert_eq!(parse_as(&core, &txn, 4, &sql), Some("42501"));
    // 同じ Tx で作ったロール（作成順で 6）。
    run_as_owner(&core, &mut session, &mut txn, "CREATE ROLE rf");
    assert_eq!(parse_as(&core, &txn, 6, &sql), Some("42501"));
    run_as_owner(&core, &mut session, &mut txn, "GRANT SELECT ON ka TO rf");
    run_as_owner(&core, &mut session, &mut txn, "GRANT SELECT ON kb TO rf");
    assert_eq!(parse_as(&core, &txn, 6, &sql), Some("42601"));
    run_as_owner(&core, &mut session, &mut txn, "ROLLBACK");
}

/// 権限を取り消した後の再解析は、列の型の変化を返さない。
#[test]
fn reparse_after_revocation_does_not_report_type_changes() {
    let (core, _g) = world("sql4532-reparse-revoke");
    let reader = role_session("alice", 2);
    let mut owner = role_session("alice", 1);
    owner.allow_ddl();
    let run = |owner: &mut SessionState, sql: &str| {
        let out = verdict(&core.execute_sql_in_session(&ctx("alice"), owner, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    };
    run(&mut owner, "GRANT SELECT ON kb TO rb");
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(
            &reader,
            "SELECT id FROM kb WHERE aid = $1",
            &[],
        )
        .expect("parse");
    run(&mut owner, "REVOKE SELECT ON kb FROM rb");
    run(&mut owner, "ALTER TABLE kb ALTER COLUMN aid TYPE TEXT");
    let bound = core
        .bind_prepared_in_session(&reader, &prepared, &[Some(b"x".to_vec())])
        .err()
        .map(|e| e.wire_code());
    assert_eq!(bound, Some("42501"));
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
            "SELECT id FROM ka WHERE s = $1",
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
    assert_eq!(out, Some("42883"));
    run_as_owner(&core, &mut owner, &mut txn, "ROLLBACK");
}

/// 運用者として文を流す。
fn run_as_operator(core: &EngineCore, sqls: &[&str]) {
    let mut operator = session_for("alice");
    operator.allow_ddl();
    for sql in sqls {
        let out = verdict(&core.execute_sql_in_session(&ctx("alice"), &mut operator, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    }
}

/// `public.tt` と、列 `k` の型だけが違う（または `k` が無い）同名の表を持つ SCHEMA。`rb` は `public.tt` の `SELECT` と各 SCHEMA の
/// USAGE を持ち、SCHEMA の中の表の権限は持たない。
const SHADOWS: [&str; 3] = ["sa", "sb", "sc"];

fn create_shadowed_tables(core: &EngineCore) {
    run_as_operator(
        core,
        &[
            "CREATE TABLE tt (id BIGINT PRIMARY KEY, k INTEGER)",
            "CREATE SCHEMA sa",
            "CREATE TABLE sa.tt (id BIGINT PRIMARY KEY, k INTEGER)",
            "CREATE SCHEMA sb",
            "CREATE TABLE sb.tt (id BIGINT PRIMARY KEY, k TEXT)",
            "CREATE SCHEMA sc",
            "CREATE TABLE sc.tt (id BIGINT PRIMARY KEY)",
        ],
    );
    let mut owner = role_session("alice", 1);
    owner.allow_ddl();
    for sql in [
        "GRANT SELECT ON tt TO rb",
        "GRANT USAGE ON SCHEMA sa TO rb",
        "GRANT USAGE ON SCHEMA sb TO rb",
        "GRANT USAGE ON SCHEMA sc TO rb",
    ] {
        let out = verdict(&core.execute_sql_in_session(&ctx("alice"), &mut owner, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    }
}

/// `$n` の型が変わる文・結果列の型だけが変わる文・どちらも変わらない文。
const SHADOWED_READS: [&str; 4] = [
    "SELECT id FROM tt WHERE k = $1",
    "SELECT k FROM tt",
    "SELECT k FROM tt WHERE id = $1",
    "SELECT id FROM tt",
];

fn set_search_path(core: &EngineCore, session: &mut SessionState, path: &str) {
    let sql = format!("SET search_path = {path}");
    let out = verdict(&core.execute_sql_in_session(&ctx("alice"), session, &sql));
    assert!(!out.contains('|'), "{sql}: {out}");
}

/// Parse の後に `search_path` を変えて別の表へ解決し直す文は、Describe でも Bind でも、新しい参照先の権限を先に判定する。
#[test]
fn a_statement_that_moves_to_another_relation_is_judged_by_that_relation() {
    let (core, _g) = world("sql4532-moved");
    create_shadowed_tables(&core);
    let denied = {
        let mut reader = role_session("alice", 2);
        simple_response(&core, "alice", &mut reader, "SELECT id FROM sa.tt")
    };
    assert!(denied.starts_with("42501|"), "{denied}");
    let mut failures = Vec::new();
    for sql in SHADOWED_READS {
        for schema in SHADOWS {
            let mut reader = role_session("alice", 2);
            let prepared = core
                .parse_sql_prepared_with_declared_in_session(&reader, sql, &[])
                .expect("parse");
            let values: Vec<_> = (0..prepared.param_count())
                .map(|_| Some(b"1".to_vec()))
                .collect();
            set_search_path(&core, &mut reader, schema);
            let described = core
                .describe_prepared_in_session(&reader, &prepared)
                .map_or_else(|e| format!("{}|{e}", e.wire_code()), |_| "ok".to_string());
            let bound = core
                .bind_prepared_in_session(&reader, &prepared, &values)
                .map_or_else(|e| format!("{}|{e}", e.wire_code()), |_| "ok".to_string());
            for (step, got) in [("describe", described), ("bind", bound)] {
                if got != denied {
                    failures.push(format!("{schema} {step} {sql}: {got}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// DDL 済みの Tx でも同じ。型を Parse の時点のまま再計画する経路の診断より、新しい参照先の権限を先に判定する。
#[test]
fn a_statement_that_moves_in_a_ddl_transaction_is_judged_by_the_new_relation() {
    let (core, _g) = world("sql4532-moved-txn");
    create_shadowed_tables(&core);
    let mut failures = Vec::new();
    for sql in SHADOWED_READS {
        for schema in SHADOWS {
            let mut owner = role_session("alice", 1);
            owner.allow_ddl();
            let mut txn = core.new_session_transaction();
            run_as_owner(&core, &mut owner, &mut txn, "BEGIN");
            let mut reader = role_session("alice", 2);
            let prepared = std::sync::Arc::new(
                core.parse_sql_prepared_with_declared_in_txn(&reader, &txn, sql, &[])
                    .expect("parse"),
            );
            run_as_owner(
                &core,
                &mut owner,
                &mut txn,
                "ALTER TABLE kb ADD COLUMN extra INTEGER",
            );
            set_search_path(&core, &mut reader, schema);
            let described = core
                .describe_prepared_in_txn(&reader, &txn, &prepared)
                .err()
                .map(|e| e.wire_code());
            if described != Some("42501") {
                failures.push(format!("{schema} describe {sql}: {described:?}"));
            }
            let values: Vec<_> = (0..prepared.param_count())
                .map(|_| Some(b"1".to_vec()))
                .collect();
            let bound = core
                .refresh_prepared_in_txn(&reader, &txn, &prepared)
                .and_then(|p| core.bind_refreshed_in_txn(&reader, &txn, &p, &values))
                .err()
                .map(|e| e.wire_code());
            if bound != Some("42501") {
                failures.push(format!("{schema} bind {sql}: {bound:?}"));
            }
            run_as_owner(&core, &mut owner, &mut txn, "ROLLBACK");
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 簡易クエリで流す文。`{c}` は列、`{t}` は表（実表とビュー）。
fn simple_templates() -> Vec<String> {
    let mut out: Vec<String> = [
        "SELECT id FROM {t} WHERE {c} LIKE 'x'",
        "SELECT id FROM {t} WHERE {c} + 'a' > 0",
        "SELECT a.id FROM {t} AS a JOIN kb AS x ON a.id = x.id WHERE a.{c} LIKE 'x'",
        "SELECT t.id FROM (SELECT a.id AS id FROM {t} AS a JOIN kb AS x ON a.id = x.id \
         WHERE a.{c} LIKE 'x') AS t",
        "SELECT t.id FROM (SELECT {c} AS id FROM {t}) AS t WHERE t.id LIKE 'x'",
        "WITH w AS (SELECT {c} FROM {t}) SELECT 1",
        "WITH w AS (SELECT id, {c} AS z FROM {t}) SELECT id FROM w WHERE z LIKE 'x'",
        "SELECT id FROM kb UNION SELECT {c} FROM {t}",
        "SELECT id FROM kb WHERE id IN (SELECT id FROM {t} WHERE {c} LIKE 'x')",
        "INSERT INTO {t} (id, {c}) VALUES (9, 'x', 1)",
        "INSERT INTO {t} (id, {c}) VALUES (9, true)",
        "INSERT INTO {t} (id, {c}) SELECT id, aid FROM kb",
        "INSERT INTO kb (id, aid) SELECT id, {c} FROM {t}",
        "INSERT INTO {t} (id, k) VALUES (9, 1) ON CONFLICT ({c}) DO NOTHING",
        "INSERT INTO {t} (id, k) VALUES (9, 1) ON CONFLICT (id) DO UPDATE SET {c} = {c} + 1",
        "UPDATE {t} SET {c} = true WHERE id = 1",
        "UPDATE {t} SET {c} = 'x' WHERE k LIKE 'x'",
        "UPDATE {t} AS g SET {c} = b.aid FROM kb AS b WHERE b.id = g.id",
        "UPDATE kb SET aid = a.{c} FROM {t} AS a WHERE a.id = kb.id",
        "DELETE FROM {t} WHERE {c} LIKE 'x'",
        "DELETE FROM kb USING {t} AS a WHERE a.id = kb.id AND a.{c} LIKE 'x'",
        "DELETE FROM kb WHERE id IN (SELECT id FROM {t} AS x WHERE x.{c} LIKE 'x')",
        "MERGE INTO {t} AS t USING kb AS y ON t.id = y.id WHEN MATCHED THEN UPDATE SET {c} = true",
        "MERGE INTO kb AS t USING {t} AS y ON t.id = y.{c} WHEN MATCHED THEN DELETE",
        "WITH d AS (DELETE FROM {t} WHERE {c} LIKE 'x' RETURNING id) SELECT id FROM d",
        "EXPLAIN SELECT id FROM {t} WHERE {c} LIKE 'x'",
        "EXPLAIN (ANALYZE) SELECT id FROM {t} WHERE {c} LIKE 'x'",
        "EXPLAIN UPDATE {t} SET {c} = true",
        "SELECT {c} FROM {t} FOR UPDATE",
        "DECLARE c CURSOR FOR SELECT {c} FROM {t} WHERE {c} LIKE 'x'",
        "SELECT id, FROM {t} WHERE {c} = 1",
        "SELECT id FROM {t} WHERE {c} = 1 nonsense",
        "TRUNCATE {t}, kb, {t}",
    ]
    .map(String::from)
    .to_vec();
    for i in 0..out.len() {
        let qualified = out[i].replace("{t}", "public.{t}");
        out.push(qualified);
    }
    out
}

const SIMPLE_COLUMNS: [&str; 10] = ["id", "s", "v", "k", "b", "c", "ts", "j", "ar", "nosuch"];

/// 簡易クエリも、参照先に権限を 1 つも持たないロールには、解析の成否・列・型によらず同じ `42501` を返す（自動コミットと明示 Tx）。
#[test]
fn simple_queries_judge_privileges_before_reporting_parse_errors() {
    let (core, _g) = world("sql4532-simple");
    let denied = {
        let mut reader = role_session("alice", 2);
        simple_response(&core, "alice", &mut reader, "SELECT id FROM ka")
    };
    assert!(denied.starts_with("42501|"), "{denied}");
    let mut failures = Vec::new();
    let mut rejected_for_operator = 0usize;
    for template in simple_templates() {
        for table in ["ka", "kv"] {
            for column in SIMPLE_COLUMNS {
                let sql = template.replace("{t}", table).replace("{c}", column);
                let auto_commit =
                    simple_response(&core, "alice", &mut role_session("alice", 2), &sql);
                let mut session = role_session("alice", 2);
                let mut txn = core.new_session_transaction();
                let mut in_txn = |sql: &str| {
                    verdict(&core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, sql))
                };
                let begin = in_txn("BEGIN");
                assert!(!begin.contains('|'), "{begin}");
                let explicit = in_txn(&sql);
                for (entry, got) in [("autocommit", &auto_commit), ("transaction", &explicit)] {
                    if *got != denied {
                        failures.push(format!("{entry} {sql}: {got}"));
                    }
                }
                // 運用者では失敗する文が並んでいること（成功する文だけの比較になっていない）。書き込む文は流さない。
                if template.starts_with("SELECT") || template.starts_with("EXPLAIN SELECT") {
                    let out = simple_response(&core, "alice", &mut session_for("alice"), &sql);
                    rejected_for_operator += usize::from(out.contains('|'));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(rejected_for_operator > 0);
}

/// 権限を持つロールが受け取る誤りは、判定を足しても運用者と同じまま。無い表だけを参照する文も変わらない。
#[test]
fn simple_query_errors_are_unchanged_for_privileged_roles() {
    let (core, _g) = world("sql4532-simple-granted");
    let mut rejected = 0usize;
    for template in [
        "SELECT id FROM ka WHERE {c} LIKE 'x'",
        "SELECT a.id FROM ka AS a JOIN kb AS x ON a.id = x.id WHERE a.{c} LIKE 'x'",
        "WITH w AS (SELECT {c} FROM ka) SELECT 1",
        "SELECT id, FROM ka WHERE {c} = 1",
        "SELECT id FROM ka WHERE {c} = 1 nonsense",
        "SELECT id FROM missing WHERE {c} = 1",
        "SELECT a.id FROM ka AS a JOIN missing AS b ON a.id = b.id WHERE a.{c} = 1",
    ] {
        for column in SIMPLE_COLUMNS {
            let sql = template.replace("{c}", column);
            let operator = simple_response(&core, "alice", &mut session_for("alice"), &sql);
            let granted = simple_response(&core, "alice", &mut role_session("alice", 4), &sql);
            assert_eq!(granted, operator, "{sql}");
            rejected += usize::from(operator.contains('|'));
        }
    }
    assert!(rejected > 0);
    for column in SIMPLE_COLUMNS {
        let sql = format!("SELECT id FROM missing WHERE {column} = 1");
        assert_eq!(
            simple_response(&core, "alice", &mut role_session("alice", 2), &sql),
            simple_response(&core, "alice", &mut session_for("alice"), &sql),
            "{sql}"
        );
    }
}

/// `DO` の本体の文も、呼び出したロールの権限を先に判定する。
#[test]
fn statements_in_do_blocks_judge_privileges_first() {
    let (core, _g) = world("sql4532-simple-do");
    let run = |column: &str, body: &str| {
        let sql = format!("DO $$ BEGIN {} END $$", body.replace("{c}", column));
        simple_response(&core, "alice", &mut role_session("alice", 2), &sql)
    };
    for body in [
        "UPDATE ka SET k = 1 WHERE {c} LIKE 'x';",
        "DELETE FROM ka WHERE {c} LIKE 'x';",
        "INSERT INTO ka (id, {c}) VALUES (9, true);",
    ] {
        for column in SIMPLE_COLUMNS {
            let out = run(column, body);
            assert!(out.starts_with("42501|"), "{column} {body}: {out}");
        }
    }
}

/// 簡易クエリの `COPY` も、検証の失敗より権限を先に判定する（自動コミットと明示 Tx）。
#[test]
fn copy_judges_privileges_before_reporting_validation_errors() {
    let (core, _g) = world("sql4532-simple-copy");
    let mut rejected_for_operator = 0usize;
    for template in [
        "COPY (SELECT {c} FROM ka WHERE k + 'a' > 0) TO STDOUT",
        "COPY (SELECT id FROM ka WHERE {c} LIKE 'x') TO STDOUT",
        "COPY ka ({c}) TO STDOUT",
        "COPY ka ({c}, {c}) TO STDOUT",
        "COPY ka (id, {c}) FROM STDIN",
        "COPY ka ({c}, {c}) FROM STDIN",
        "COPY ka ({c}) FROM STDIN nonsense",
    ] {
        for column in SIMPLE_COLUMNS {
            let sql = template.replace("{c}", column);
            let reader = role_session("alice", 2);
            let auto_commit = core
                .begin_copy(&ctx("alice"), &reader, &sql)
                .err()
                .map(|e| e.wire_code());
            assert_eq!(auto_commit, Some("42501"), "{sql}");
            let mut session = role_session("alice", 2);
            let mut txn = core.new_session_transaction();
            let begin =
                verdict(&core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, "BEGIN"));
            assert!(!begin.contains('|'), "{begin}");
            let explicit = core
                .begin_copy_in_txn(&ctx("alice"), &session, &mut txn, &sql)
                .err()
                .map(|e| e.wire_code());
            assert_eq!(explicit, Some("42501"), "{sql}");
            rejected_for_operator += usize::from(
                core.begin_copy(&ctx("alice"), &session_for("alice"), &sql)
                    .is_err(),
            );
        }
    }
    assert!(rejected_for_operator > 0);
}

/// DDL 済みの Tx の Parse は、権限の無いビューと表に同じ応答を返す（ビューを読む形だけの拒否を、権限より先に返さない）。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn views_and_tables_are_denied_alike_after_ddl() {
    let (core, _g) = world("sql4532-view-after-ddl");
    let mut owner = role_session("alice", 1);
    owner.allow_ddl();
    let mut txn = core.new_session_transaction();
    run_as_owner(&core, &mut owner, &mut txn, "BEGIN");
    run_as_owner(
        &core,
        &mut owner,
        &mut txn,
        "CREATE TABLE made (id BIGINT PRIMARY KEY)",
    );
    let respond = |session: &SessionState, sql: &str| {
        core.parse_sql_prepared_with_declared_in_txn(session, &txn, sql, &[])
            .map_or_else(|e| format!("{}|{e}", e.wire_code()), |_| "ok".to_string())
    };
    let (reader, operator) = (role_session("alice", 2), session_for("alice"));
    let mut closed_for_operator = Vec::new();
    for template in [
        "SELECT id FROM {t}",
        "SELECT id FROM {t} WHERE k = $1",
        "SELECT a.id FROM {t} AS a JOIN {t} AS b ON a.id = b.id",
        "SELECT id FROM {t} UNION SELECT id FROM {t}",
        "SELECT id FROM {t} UNION SELECT id FROM kb",
        "SELECT id FROM {t} FOR UPDATE",
        "SELECT t.id FROM (SELECT id FROM {t}) AS t",
        "WITH w AS (SELECT id FROM {t}) SELECT id FROM w",
        "DECLARE c CURSOR FOR SELECT id FROM {t}",
        "EXPLAIN SELECT id FROM {t}",
        "INSERT INTO kb (id) SELECT id FROM {t}",
        "UPDATE {t} SET k = 1",
        "DELETE FROM {t}",
        "INSERT INTO {t} (id) VALUES (1)",
    ] {
        let [view, table] = ["kv", "kc"].map(|t| respond(&reader, &template.replace("{t}", t)));
        assert!(view.starts_with("42501|"), "{template}: {view}");
        assert_eq!(view, table, "{template}");
        if respond(&operator, &template.replace("{t}", "kv")).starts_with("0A000|") {
            closed_for_operator.push(template);
        }
    }
    // ビューだけが閉じる形が並んでいること。
    assert!(
        closed_for_operator.contains(&"SELECT id FROM {t} FOR UPDATE"),
        "{closed_for_operator:?}"
    );
    run_as_owner(&core, &mut owner, &mut txn, "ROLLBACK");
}

/// `public` の無い `search_path` では、表を引く前に見つかった構文の誤りだけが `42601` のままで、ほかは参照ゲートの `42P01` が先に
/// なる。どちらになるかは文だけで決まり、表の有無・列・型・権限によらない。
#[test]
fn only_syntax_errors_found_before_any_lookup_precede_the_search_path_gate() {
    let (core, _g) = world("sql4532-hidden-public");
    let mut failures = Vec::new();
    for (template, expected) in [
        ("SELECT id, FROM {t}", Some("42601")),
        ("SELECT id FROM {t} WHERE {c} LIKE 'x'", Some("42P01")),
        ("SELECT id FROM {t}", Some("42P01")),
        ("SELECT id FROM {t} WHERE {c} = 1 nonsense", None),
        ("UPDATE {t} SET {c} = true WHERE id = 1", None),
        ("UPDATE {t} SET {c}, k = 1", None),
        ("INSERT INTO {t} (id, {c}) VALUES (1", None),
        ("DELETE FROM {t} WHERE {c} LIKE 'x' nonsense", None),
        (
            "DELETE FROM kb USING {t} AS a WHERE a.{c} LIKE 'x' nonsense",
            None,
        ),
    ] {
        let mut seen: Vec<(&str, String)> = Vec::new();
        for table in ["ka", "nosuch"] {
            for column in ["k", "s", "b", "nosuch"] {
                let sql = template.replace("{t}", table).replace("{c}", column);
                for role in [2, 4] {
                    let mut session = role_session("alice", role);
                    set_search_path(&core, &mut session, "s0");
                    let code = |r: String| r.split('|').next().unwrap_or_default().to_string();
                    seen.push(("extended", code(parse_response(&core, &session, &sql))));
                    seen.push((
                        "simple",
                        code(simple_response(&core, "alice", &mut session, &sql)),
                    ));
                }
            }
        }
        for entry in ["extended", "simple"] {
            let codes: Vec<&String> = seen
                .iter()
                .filter(|(e, _)| *e == entry)
                .map(|(_, c)| c)
                .collect();
            let uniform = codes.iter().all(|c| *c == codes[0]);
            let known = expected.map_or(codes[0] == "42601" || codes[0] == "42P01", |e| {
                codes[0] == e
            });
            if !uniform || !known {
                failures.push(format!("{entry} {template}: {codes:?}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 権限を配るロール（`ra`）として文を流す。
fn run_as_grantor(core: &EngineCore, sqls: &[&str]) {
    let mut grantor = role_session("alice", 1);
    grantor.allow_ddl();
    for sql in sqls {
        let out = verdict(&core.execute_sql_in_session(&ctx("alice"), &mut grantor, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    }
}

/// 一時表 `k` を持つ `role` のセッション。
fn session_with_temp_table(core: &EngineCore, role: u64) -> SessionState {
    let mut session = role_session("alice", role);
    let out = simple_response(
        core,
        "alice",
        &mut session,
        "CREATE TEMP TABLE k (a INTEGER)",
    );
    assert!(!out.contains('|'), "{out}");
    session
}

/// 一時表と同じ綴りの列・別名を含む文。`{t}` は永続の関係。
const BESIDE_TEMP_TABLE: [&str; 15] = [
    "SELECT id FROM {t} WHERE k LIKE 'x'",
    "SELECT k FROM {t}",
    "SELECT k.id FROM {t} AS k WHERE k.s = 1",
    "SELECT id FROM kb UNION SELECT k FROM {t}",
    "SELECT k, count(*) FROM {t} GROUP BY k",
    "WITH w AS (SELECT k FROM {t}) SELECT k FROM w WHERE k LIKE 'x'",
    "SELECT x.id FROM {t} AS x JOIN k ON x.id = k.a WHERE x.k LIKE 'x'",
    "SELECT id FROM {t} WHERE k LIKE 'x' FOR UPDATE",
    "EXPLAIN SELECT id FROM {t} WHERE k LIKE 'x'",
    "INSERT INTO {t} (id, k) VALUES (9, true)",
    "INSERT INTO k (a) SELECT k FROM {t}",
    "UPDATE {t} SET k = true WHERE id = 1",
    "DELETE FROM {t} WHERE k LIKE 'x'",
    "DELETE FROM {t} RETURNING k",
    "WITH d AS (DELETE FROM {t} WHERE k LIKE 'x' RETURNING id) SELECT id FROM d",
];

/// 一時表の名前と同じ識別子を含む文も、永続の関係の権限を先に判定する（自動コミットと明示 Tx）。
#[test]
fn statements_sharing_a_word_with_a_temporary_table_judge_privileges_first() {
    let (core, _g) = world("sql4532-temp-word");
    run_as_operator(
        &core,
        &[
            "CREATE VIEW kw AS SELECT id, s FROM kc",
            "CREATE TABLE kd (id BIGINT PRIMARY KEY, s TEXT)",
        ],
    );
    let denied = simple_response(
        &core,
        "alice",
        &mut role_session("alice", 2),
        "SELECT id FROM ka",
    );
    assert!(denied.starts_with("42501|"), "{denied}");
    let mut failures = Vec::new();
    for template in BESIDE_TEMP_TABLE {
        for relation in ["ka", "kc", "kd", "kv", "kw"] {
            let sql = template.replace("{t}", relation);
            let mut session = session_with_temp_table(&core, 2);
            let auto_commit = simple_response(&core, "alice", &mut session, &sql);
            let mut txn = core.new_session_transaction();
            let mut in_txn = |sql: &str| {
                verdict(&core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, sql))
            };
            assert!(!in_txn("BEGIN").contains('|'));
            for (entry, got) in [("autocommit", auto_commit), ("transaction", in_txn(&sql))] {
                if got != denied {
                    failures.push(format!("{entry} {sql}: {got}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 一時表だけを読み書きする文と、永続の関係に権限を持つロールの文の応答は、運用者と同じまま。
#[test]
fn statements_on_temporary_tables_keep_their_responses() {
    let (core, _g) = world("sql4532-temp-own");
    let operator = || {
        let mut session = session_for("alice");
        session.allow_ddl();
        let out = simple_response(
            &core,
            "alice",
            &mut session,
            "CREATE TEMP TABLE k (a INTEGER)",
        );
        assert!(!out.contains('|'), "{out}");
        session
    };
    let mut rejected = 0usize;
    // `ka`・`kb` は、権限の無いロールが持つ列名・別名としても現れる。
    for sql in [
        "SELECT a FROM k",
        "SELECT nosuch FROM k",
        "SELECT a FROM k WHERE a LIKE 'x'",
        "SELECT ka.a FROM k AS ka WHERE ka.nosuch = 1",
        "SELECT a AS kb FROM k",
        "WITH w AS (SELECT nosuch FROM k) SELECT 1 FROM w",
        "SELECT a, FROM k",
        "INSERT INTO k (a) VALUES (true)",
        "INSERT INTO k (nosuch) VALUES (1)",
        "UPDATE k SET nosuch = 1",
        "DELETE FROM k WHERE nosuch = 1",
        "SELECT k.a FROM k JOIN missing AS m ON k.a = m.id",
    ] {
        let expected = simple_response(&core, "alice", &mut operator(), sql);
        let got = simple_response(&core, "alice", &mut session_with_temp_table(&core, 2), sql);
        assert_eq!(got, expected, "{sql}");
        rejected += usize::from(expected.contains('|'));
    }
    assert!(rejected > 0);
    // `rd` は `ka` の SELECT・INSERT・UPDATE と `kb` の SELECT を持つ。
    for template in BESIDE_TEMP_TABLE {
        if template.contains("DELETE") {
            continue;
        }
        let sql = template.replace("{t}", "ka");
        let expected = simple_response(&core, "alice", &mut operator(), &sql);
        let got = simple_response(&core, "alice", &mut session_with_temp_table(&core, 4), &sql);
        assert_eq!(got, expected, "{sql}");
    }
}

/// 本体に置くデータ変更 CTE。`{t}` は関係、`{c}` は列。
const BODY_CTES: [&str; 7] = [
    "WITH d AS (DELETE FROM {t} WHERE {c} LIKE 'x' RETURNING id) SELECT count(*) INTO n FROM d;",
    "WITH d AS (DELETE FROM {t} RETURNING {c}) SELECT count(*) INTO n FROM d;",
    "WITH d AS (DELETE FROM {t} WHERE id = n RETURNING {c}) SELECT count(*) INTO n FROM d;",
    "WITH d AS (UPDATE {t} SET {c} = true RETURNING id) SELECT count(*) INTO n FROM d;",
    "WITH d AS (INSERT INTO {t} (id, {c}) VALUES (1, n) RETURNING id) SELECT count(*) INTO n FROM d;",
    "WITH v AS (SELECT {c} FROM {t}), d AS (DELETE FROM kb RETURNING id) SELECT count(*) INTO n FROM d;",
    "WITH d AS (DELETE FROM kb WHERE id IN (SELECT id FROM {t} WHERE {c} LIKE 'x') RETURNING id) \
     SELECT count(*) INTO n FROM d;",
];

/// 文を実行する形・実行されない分岐に置く形・誤りを捕まえる形の本体。
fn body_forms(statement: &str) -> [(&'static str, String); 3] {
    let block = |inner: &str| format!("DO $$ DECLARE n BIGINT; BEGIN {inner} END $$");
    [
        ("run", block(statement)),
        (
            "skipped",
            block(&format!("IF false THEN {statement} END IF;")),
        ),
        (
            "caught",
            block(&format!(
                "BEGIN {statement} EXCEPTION WHEN insufficient_privilege THEN NULL; END;"
            )),
        ),
    ]
}

/// `DO` の本体のデータ変更 CTE も、参照先に権限を 1 つも持たないロールには、列の有無や型によらず同じ結果になる。文を実行したときに
/// `42501` を返し、実行しなければ何も起きず、例外処理で捕まえられる。
#[test]
fn data_modifying_ctes_in_bodies_judge_privileges_first() {
    let (core, _g) = world("sql4532-body-cte");
    run_as_operator(&core, &["CREATE VIEW kw AS SELECT id, s FROM kc"]);
    run_as_grantor(&core, &["GRANT SELECT, DELETE ON kb TO rb"]);
    let denied = simple_response(
        &core,
        "alice",
        &mut role_session("alice", 2),
        "SELECT id FROM ka",
    );
    let mut failures = Vec::new();
    for template in BODY_CTES {
        for relation in ["ka", "kv", "kw"] {
            for column in ["k", "s", "b", "nosuch"] {
                let statement = template.replace("{t}", relation).replace("{c}", column);
                for (form, sql) in body_forms(&statement) {
                    let expected = if form == "run" { denied.as_str() } else { "ok" };
                    let got = simple_response(&core, "alice", &mut role_session("alice", 2), &sql);
                    let got = if got.contains('|') {
                        got.as_str()
                    } else {
                        "ok"
                    };
                    if got != expected {
                        failures.push(format!("{form} {statement}: {got}"));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 参照先に権限を持つロールの本体の応答は、運用者と同じまま。一時表が同名の永続の表を隠していても、永続の表の列は応答に出ない。
#[test]
fn data_modifying_ctes_in_bodies_are_unchanged_for_privileged_roles() {
    let (core, _g) = world("sql4532-body-cte-granted");
    run_as_operator(&core, &["CREATE TABLE kd (id BIGINT PRIMARY KEY, s TEXT)"]);
    run_as_grantor(
        &core,
        &["GRANT DELETE ON ka TO rd", "GRANT DELETE ON kb TO rd"],
    );
    let mut rejected = 0usize;
    for template in BODY_CTES {
        for (relation, column) in [("ka", "nosuch"), ("missing", "k"), ("ka", "k")] {
            let statement = template.replace("{t}", relation).replace("{c}", column);
            let [_, (_, skipped), _] = body_forms(&statement);
            let expected = simple_response(&core, "alice", &mut session_for("alice"), &skipped);
            let got = simple_response(&core, "alice", &mut role_session("alice", 4), &skipped);
            assert_eq!(got, expected, "{statement}");
            rejected += usize::from(expected.contains('|'));
        }
    }
    assert!(rejected > 0);
    let shadowed = ["kc", "kd"].map(|table| {
        let mut session = role_session("alice", 2);
        let created = simple_response(
            &core,
            "alice",
            &mut session,
            &format!("CREATE TEMP TABLE {table} (a INTEGER)"),
        );
        assert!(!created.contains('|'), "{created}");
        let sql = format!(
            "DO $$ DECLARE n BIGINT; BEGIN WITH d AS (DELETE FROM {table} RETURNING k) \
             SELECT count(*) INTO n FROM d; END $$"
        );
        simple_response(&core, "alice", &mut session, &sql)
    });
    assert_eq!(shadowed[0], shadowed[1]);
}

/// `EXCEPTION` 節で捕まえた誤りのコードと文言も、参照先・列の有無・列の型によらず同じになる。
#[test]
fn caught_errors_of_data_modifying_ctes_do_not_describe_the_relation() {
    let (core, _g) = world("sql4532-body-cte-caught");
    run_as_operator(&core, &["CREATE VIEW kw AS SELECT id, s FROM kc"]);
    run_as_grantor(&core, &["GRANT SELECT, DELETE ON kb TO rb"]);
    let mut seen = Vec::new();
    for template in BODY_CTES {
        for relation in ["ka", "kv", "kw"] {
            for column in ["k", "s", "nosuch"] {
                let statement = template.replace("{t}", relation).replace("{c}", column);
                let sql = format!(
                    "DO $$ DECLARE n BIGINT; BEGIN BEGIN {statement} EXCEPTION WHEN OTHERS THEN \
                     RAISE EXCEPTION 'caught % %', SQLSTATE, SQLERRM; END; END $$"
                );
                let got = simple_response(&core, "alice", &mut role_session("alice", 2), &sql);
                if !seen.contains(&got) {
                    seen.push(got);
                }
            }
        }
    }
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen[0].contains("caught 42501 "), "{seen:?}");
}

/// 明示 Tx の `DO` の本体のデータ変更 CTE は、同じ Tx の先の `SET ROLE` の後のロールで、CTE の無い `DELETE` と同じに判定する。同じ Tx で
/// `GRANT`・`REVOKE` をした後の `DO` は、どのロールにも一様に未対応（`0A000`）で、列の有無も応答に出ない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn data_modifying_ctes_in_bodies_follow_the_transaction_like_plain_statements() {
    let (core, _g) = world("sql4532-body-cte-txn");
    run_as_grantor(
        &core,
        &["GRANT SELECT, DELETE ON kb TO rb", "GRANT rb TO ra"],
    );
    let block = |statement: &str| format!("DO $$ DECLARE n BIGINT; BEGIN {statement} END $$");
    let cte = |table: &str, column: &str| {
        block(&format!(
            "WITH d AS (DELETE FROM {table} RETURNING {column}) SELECT count(*) INTO n FROM d;"
        ))
    };
    let plain = |table: &str| block(&format!("DELETE FROM {table};"));
    for (table, before, expected) in [
        ("kb", "SET ROLE rb", "ok"),
        ("kc", "SET ROLE rb", "42501"),
        ("kc", "GRANT SELECT, DELETE ON kc TO rb", "0A000"),
        ("kb", "REVOKE ALL ON kb FROM rb", "0A000"),
    ] {
        let mut statements = vec![cte(table, "id"), plain(table)];
        if expected != "ok" {
            statements.push(cte(table, "nosuch"));
        }
        let outcomes: Vec<String> = statements
            .iter()
            .map(|sql| {
                let mut session = role_session("alice", 1);
                session.allow_ddl();
                let mut txn = core.new_session_transaction();
                run_as_owner(&core, &mut session, &mut txn, "BEGIN");
                run_as_owner(&core, &mut session, &mut txn, before);
                let mut granted = role_session("alice", 2);
                let reader = if before.starts_with("SET ROLE") {
                    &mut session
                } else {
                    &mut granted
                };
                let out = verdict(&core.execute_sql_in_txn(&ctx("alice"), reader, &mut txn, sql));
                if out.contains('|') {
                    out
                } else {
                    "ok".to_string()
                }
            })
            .collect();
        assert!(
            outcomes.iter().all(|o| *o == outcomes[0]),
            "{table} {before}: {outcomes:?}"
        );
        assert_eq!(
            outcomes[0].split('|').next(),
            Some(expected),
            "{table} {before}: {outcomes:?}"
        );
    }
}

/// 明示 Tx の `BEGIN` の後に別の接続が権限を変えても、本体のデータ変更 CTE は CTE の無い `DELETE` と同じに判定する。`BEGIN` の時点と
/// いまのどちらかで権限が無ければ `42501` で、列の有無は応答に出ない。
#[test]
fn data_modifying_ctes_in_bodies_follow_privileges_changed_after_begin() {
    for (first, change) in [
        (None, "GRANT SELECT, DELETE ON kb TO rb"),
        (
            Some("GRANT SELECT, DELETE ON kb TO rb"),
            "REVOKE ALL ON kb FROM rb",
        ),
    ] {
        for body in [
            "DELETE FROM kb;",
            "WITH d AS (DELETE FROM kb RETURNING id) SELECT count(*) INTO n FROM d;",
            "WITH d AS (DELETE FROM kb RETURNING nosuch) SELECT count(*) INTO n FROM d;",
        ] {
            let (core, _g) = world("sql4532-body-cte-begin");
            if let Some(first) = first {
                run_as_grantor(&core, &[first]);
            }
            let mut reader = role_session("alice", 2);
            let mut txn = core.new_session_transaction();
            let begin =
                verdict(&core.execute_sql_in_txn(&ctx("alice"), &mut reader, &mut txn, "BEGIN"));
            assert!(!begin.contains('|'), "{begin}");
            run_as_grantor(&core, &[change]);
            let sql = format!("DO $$ DECLARE n BIGINT; BEGIN {body} END $$");
            let out = verdict(&core.execute_sql_in_txn(&ctx("alice"), &mut reader, &mut txn, &sql));
            assert!(out.starts_with("42501|"), "{change} {sql}: {out}");
        }
    }
}

/// 権限・ロール・表を変える文は本体の中では実行できない（`EXECUTE` でも）。したがって、本体の検証から実行までの間に権限が変わるのは、
/// 別の接続が確定したときだけになる。
// intentional: docs/design/plpgsql-subset.md
#[test]
fn bodies_cannot_change_privileges_before_a_later_statement() {
    let (core, _g) = world("sql4532-body-acl-ddl");
    for statement in [
        "GRANT SELECT, DELETE ON kc TO rb",
        "REVOKE ALL ON ka FROM rd",
        "SET ROLE rd",
        "CREATE TABLE kn (id BIGINT PRIMARY KEY)",
    ] {
        for body in [format!("{statement};"), format!("EXECUTE '{statement}';")] {
            let sql = format!("DO $$ BEGIN {body} END $$");
            let mut owner = role_session("alice", 1);
            owner.allow_ddl();
            let out = simple_response(&core, "alice", &mut owner, &sql);
            assert!(
                out.starts_with("0A000|") || out.starts_with("42601|"),
                "{sql}: {out}"
            );
        }
    }
}

/// 運用者が作った関数・トリガの本体も、呼び出した（書き込んだ）ロールの権限で判定する。作った後に列が消えたかどうか・表が
/// 消えた列を持つかどうかは応答に出ない。権限を持つロールには、運用者と同じ応答を返す。
#[test]
fn routine_and_trigger_bodies_judge_data_modifying_ctes_by_the_caller() {
    let (core, _g) = world("sql4532-body-cte-call");
    let mut setup = vec!["CREATE SCHEMA s".to_string()];
    for (suffix, table) in [("a", "ta"), ("b", "tb")] {
        let cte = format!("WITH d AS (DELETE FROM {table} RETURNING k) SELECT count(*)");
        setup.extend([
            format!("CREATE TABLE {table} (id BIGINT PRIMARY KEY, k INTEGER)"),
            format!(
                "CREATE FUNCTION f{suffix}() RETURNS BIGINT LANGUAGE plpgsql AS \
                 $$ DECLARE n BIGINT; BEGIN {cte} INTO n FROM d; RETURN n; END $$"
            ),
            format!(
                "CREATE FUNCTION q{suffix}() RETURNS BIGINT LANGUAGE sql AS $$ {cte} FROM d $$"
            ),
            format!(
                "CREATE FUNCTION g{suffix}() RETURNS TRIGGER LANGUAGE plpgsql AS \
                 $$ DECLARE n BIGINT; BEGIN {cte} INTO n FROM d; RETURN NEW; END $$"
            ),
            format!("CREATE TABLE s.w{suffix} (id BIGINT PRIMARY KEY)"),
            format!(
                "CREATE TRIGGER tr BEFORE INSERT ON s.w{suffix} FOR EACH ROW \
                 EXECUTE FUNCTION g{suffix}()"
            ),
        ]);
    }
    setup.push("ALTER TABLE tb DROP COLUMN k".to_string());
    run_as_operator(&core, &setup.iter().map(String::as_str).collect::<Vec<_>>());
    run_as_grantor(
        &core,
        &[
            "GRANT USAGE ON SCHEMA s TO rb",
            "GRANT USAGE ON SCHEMA s TO rd",
            "GRANT INSERT ON s.wa TO rb",
            "GRANT INSERT ON s.wb TO rb",
            "GRANT INSERT ON s.wa TO rd",
            "GRANT INSERT ON s.wb TO rd",
            "GRANT SELECT, DELETE ON ta TO rd",
            "GRANT SELECT, DELETE ON tb TO rd",
        ],
    );
    let respond = |mut caller: SessionState, sql: &str| {
        core.load_session_udfs(&ctx("alice"), &mut caller)
            .expect("functions");
        let out = simple_response(&core, "alice", &mut caller, sql);
        if out.contains('|') {
            out
        } else {
            "ok".to_string()
        }
    };
    let denied = respond(role_session("alice", 2), "SELECT id FROM ta");
    let mut failures = Vec::new();
    for template in [
        "SELECT f{}()",
        "SELECT q{}()",
        "INSERT INTO s.w{} (id) VALUES ({n})",
    ] {
        for (index, suffix) in ["a", "b"].into_iter().enumerate() {
            let sql = |n: usize| {
                template
                    .replace("{n}", &n.to_string())
                    .replace("{}", suffix)
            };
            let got = respond(role_session("alice", 2), &sql(index));
            if got != denied {
                failures.push(format!("{}: {got}", sql(index)));
            }
            let granted = respond(role_session("alice", 4), &sql(10));
            let operator = respond(session_for("alice"), &sql(20));
            if granted != operator || granted == denied {
                failures.push(format!("{}: {granted} / {operator}", sql(10)));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 本体のデータ変更 CTE は、実行が使う表（`search_path` で解決した表）の権限で判定する。その表の権限があれば、`public` の同名の表に
/// 権限が無くても成功し、応答は `public` の表の列の有無・型によらない。
/// トリガの本体のデータ変更 CTE は権限があっても未対応なので、権限の拒否か未対応かで判定した表を確かめる。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn data_modifying_ctes_in_bodies_are_judged_by_the_table_they_use() {
    const CTE: &str = "WITH d AS (DELETE FROM pt WHERE k = 1 RETURNING c) SELECT count(*)";
    let mut failures = Vec::new();
    for public_change in [
        None,
        Some("ALTER TABLE pt DROP COLUMN c"),
        Some("ALTER TABLE pt ALTER COLUMN k TYPE TEXT"),
    ] {
        let (core, _g) = world("sql4532-body-cte-path");
        let define = [
            "CREATE SCHEMA s".to_string(),
            "CREATE TABLE s.pt (id BIGINT PRIMARY KEY, k INTEGER, c INTEGER)".to_string(),
            "CREATE TABLE pt (id BIGINT PRIMARY KEY, k INTEGER, c INTEGER)".to_string(),
            format!(
                "CREATE FUNCTION fp() RETURNS BIGINT LANGUAGE plpgsql AS \
                 $$ DECLARE n BIGINT; BEGIN {CTE} INTO n FROM d; RETURN n; END $$"
            ),
            format!("CREATE FUNCTION fq() RETURNS BIGINT LANGUAGE sql AS $$ {CTE} FROM d $$"),
            format!(
                "CREATE FUNCTION fg() RETURNS TRIGGER LANGUAGE plpgsql AS \
                 $$ DECLARE n BIGINT; BEGIN {CTE} INTO n FROM d; RETURN NEW; END $$"
            ),
            "CREATE TABLE s.wt (id BIGINT PRIMARY KEY)".to_string(),
            "CREATE TRIGGER tr BEFORE INSERT ON s.wt FOR EACH ROW EXECUTE FUNCTION fg()"
                .to_string(),
        ];
        let mut setup: Vec<&str> = define.iter().map(String::as_str).collect();
        setup.extend(public_change);
        run_as_operator(&core, &setup);
        run_as_grantor(
            &core,
            &[
                "GRANT USAGE ON SCHEMA s TO rb",
                "GRANT USAGE ON SCHEMA s TO rd",
                "GRANT SELECT, DELETE ON s.pt TO rb",
                "GRANT INSERT ON s.wt TO rb",
                "GRANT INSERT ON s.wt TO rd",
            ],
        );
        let block = format!(
            "DO $$ DECLARE n BIGINT; v INTEGER := 1; BEGIN {} INTO n FROM d; END $$",
            CTE.replace("k = 1", "k = v")
        );
        for (role, path, expected) in [
            (2, "s, public", None),
            (2, "s", None),
            (2, "public, s", Some("42501")),
            (4, "s, public", Some("42501")),
            (4, "s", Some("42501")),
        ] {
            const FIRE: &str = "INSERT INTO s.wt (id) VALUES (1)";
            for sql in [block.as_str(), "SELECT fp()", "SELECT fq()", FIRE] {
                let expected = expected.or((sql == FIRE).then_some("0A000"));
                let caller = || {
                    let mut session = role_session("alice", role);
                    set_search_path(&core, &mut session, path);
                    core.load_session_udfs(&ctx("alice"), &mut session)
                        .expect("functions");
                    session
                };
                let got = respond(&core, "alice", &mut caller(), sql, None, None);
                let want = format!("describe None execute {expected:?} / simple {expected:?}");
                if got != want {
                    failures.push(format!("{public_change:?} {role} {path} {sql}: {got}"));
                }
                let mut session = caller();
                let mut txn = core.new_session_transaction();
                let mut run = |sql: &str| {
                    core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, sql)
                        .err()
                        .map(|e| e.wire_code())
                };
                assert_eq!(run("BEGIN"), None);
                let got = run(sql);
                // `public` の表で分類していれば、同じ `0A000` でも文言が変わる。
                let message = simple_response(&core, "alice", &mut caller(), sql);
                let classified = !message.contains("could not be classified");
                if got != expected || !classified {
                    failures.push(format!(
                        "txn {public_change:?} {role} {path} {sql}: {got:?}"
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 本体のデータ変更 CTE の参照先が一時表なら、`public` の同名の表の権限・列によらず、本体の外と同じ未対応の応答になる。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn data_modifying_ctes_in_bodies_do_not_mistake_temporary_tables() {
    let mut seen = Vec::new();
    for columns in ["k INTEGER, c INTEGER", "k INTEGER", "k TEXT, c INTEGER"] {
        let (core, _g) = world("sql4532-body-cte-temp");
        let create = format!("CREATE TABLE pt (id BIGINT PRIMARY KEY, {columns})");
        run_as_operator(&core, &[create.as_str()]);
        let mut session = role_session("alice", 2);
        let created = simple_response(
            &core,
            "alice",
            &mut session,
            "CREATE TEMP TABLE pt (id BIGINT, k INTEGER, c INTEGER)",
        );
        assert!(!created.contains('|'), "{created}");
        let cte = "WITH d AS (DELETE FROM pt WHERE k = 1 RETURNING c) SELECT count(*)";
        for sql in [
            format!("{cte} FROM d"),
            format!("DO $$ DECLARE n BIGINT; BEGIN {cte} INTO n FROM d; END $$"),
        ] {
            let got = simple_response(&core, "alice", &mut session, &sql);
            if !seen.contains(&got) {
                seen.push(got);
            }
        }
    }
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen[0].starts_with("0A000|"), "{seen:?}");
}

/// Parse の後に USAGE が取り消された文は、表も消えたかどうかによらず、Describe でも Bind でも同じ `42501` になる。表の権限が残って
/// いない別の表がある文も同じ。
#[test]
fn a_dropped_relation_is_not_reported_before_missing_privileges() {
    const SHAPES: [&str; 4] = [
        "SELECT id FROM s.m WHERE k = $1",
        "SELECT a.id FROM s.m AS a JOIN ow AS b ON a.id = b.id",
        "DELETE FROM s.m WHERE k = $1",
        "UPDATE s.m SET k = $1",
    ];
    let mut failures = Vec::new();
    for (revoke, usage) in [
        ("REVOKE USAGE ON SCHEMA s FROM rb", true),
        ("REVOKE ALL ON ow FROM rb", false),
    ] {
        for sql in SHAPES {
            // 2 つ目の取り消しは、消えた表のほかに表を読む文だけで意味がある。
            if !usage && !sql.contains("ow") {
                continue;
            }
            for in_txn in [false, true] {
                let respond = |changes: &[&str]| {
                    let (core, _g) = world("sql4532-dropped");
                    run_as_operator(
                        &core,
                        &[
                            "CREATE SCHEMA s",
                            "CREATE TABLE s.m (id BIGINT PRIMARY KEY, k INTEGER)",
                            "CREATE TABLE ow (id BIGINT PRIMARY KEY)",
                        ],
                    );
                    run_as_grantor(
                        &core,
                        &[
                            "GRANT USAGE ON SCHEMA s TO rb",
                            "GRANT SELECT, UPDATE, DELETE ON s.m TO rb",
                            "GRANT SELECT ON ow TO rb",
                        ],
                    );
                    let mut reader = role_session("alice", 2);
                    let mut txn = core.new_session_transaction();
                    if in_txn {
                        let out = verdict(&core.execute_sql_in_txn(
                            &ctx("alice"),
                            &mut reader,
                            &mut txn,
                            "BEGIN",
                        ));
                        assert!(!out.contains('|'), "{out}");
                    }
                    let prepared = core
                        .parse_sql_prepared_with_declared_in_txn(&reader, &txn, sql, &[])
                        .expect("parse");
                    let prepared = std::sync::Arc::new(prepared);
                    run_as_grantor(&core, changes);
                    let show = |r: Result<(), engine::sql::allowlist::SqlSurfaceError>| {
                        r.map_or_else(|e| format!("{}|{e}", e.wire_code()), |()| "ok".to_string())
                    };
                    let values: Vec<_> = (0..prepared.param_count())
                        .map(|_| Some(b"1".to_vec()))
                        .collect();
                    [
                        show(
                            core.refresh_prepared_in_txn(&reader, &txn, &prepared)
                                .map(|_| ()),
                        ),
                        show(
                            core.describe_prepared_in_txn(&reader, &txn, &prepared)
                                .map(|_| ()),
                        ),
                        show(
                            core.bind_prepared_in_txn(&reader, &txn, &prepared, &values)
                                .map(|_| ()),
                        ),
                    ]
                };
                let revoked = respond(&[revoke]);
                let dropped = respond(&[revoke, "DROP TABLE s.m"]);
                let steps = ["refresh", "describe", "bind"];
                for ((step, revoked), dropped) in steps.iter().zip(&revoked).zip(&dropped) {
                    // 権限を見ない段（照合だけの段）は、表が残っている間は通る。
                    if revoked != "ok" && revoked != dropped {
                        failures.push(format!(
                            "{step} txn={in_txn} {revoke} {sql}: {revoked} / {dropped}"
                        ));
                    }
                    if dropped.starts_with("42P01|") {
                        failures.push(format!("{step} txn={in_txn} {revoke} {sql}: {dropped}"));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `search_path` で解決したデータ変更 CTE の判定は、CTE の無い `DELETE` と同じ応答になる。表を 2 つ読む文は片方だけ権限が無くても
/// `42501`、表の権限があっても SCHEMA の `USAGE` が無ければ拒否し（`search_path` の解決がその SCHEMA を飛ばすので、後ろに `public` が
/// 無ければ `42P01`）、DDL を積んだ明示 Tx では権限によらず一様に未対応になる。列の有無は
/// 応答に出ない。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn resolved_data_modifying_ctes_are_denied_like_plain_statements() {
    let (core, _g) = world("sql4532-body-cte-two");
    run_as_operator(
        &core,
        &[
            "CREATE SCHEMA s",
            "CREATE TABLE s.pt (id BIGINT PRIMARY KEY, k INTEGER)",
            "CREATE TABLE s.qt (id BIGINT PRIMARY KEY, k INTEGER)",
            "CREATE TABLE pt (id BIGINT PRIMARY KEY, k INTEGER)",
            "CREATE TABLE qt (id BIGINT PRIMARY KEY, k INTEGER)",
        ],
    );
    run_as_grantor(
        &core,
        &[
            "GRANT USAGE ON SCHEMA s TO rb",
            "GRANT USAGE ON SCHEMA s TO rd",
            // `rb` は片方だけ、`rd` は両方、`re` は両方の権限があるが `USAGE` が無い。
            "GRANT SELECT, DELETE ON s.pt TO rb",
            "GRANT SELECT, DELETE ON s.pt TO rd",
            "GRANT SELECT ON s.qt TO rd",
            "GRANT SELECT, DELETE ON s.pt TO re",
            "GRANT SELECT ON s.qt TO re",
        ],
    );
    let block = |body: &str| format!("DO $$ DECLARE n BIGINT; BEGIN {body} END $$");
    let filter = "k IN (SELECT k FROM qt)";
    let cte = |column: &str| {
        block(&format!(
            "WITH d AS (DELETE FROM pt WHERE {filter} RETURNING {column}) SELECT count(*) INTO n FROM d;"
        ))
    };
    let plain = block(&format!("DELETE FROM pt WHERE {filter};"));
    for (role, expected) in [(2, Some("42501")), (4, None), (5, Some("42501"))] {
        for path in ["s, public", "s"] {
            for staged in [None, Some("CREATE TABLE s.zz (id BIGINT PRIMARY KEY)")] {
                let mut statements = vec![plain.clone(), cte("id")];
                if expected.is_some() {
                    statements.push(cte("nosuch"));
                }
                let outcomes: Vec<String> = statements
                    .iter()
                    .map(|sql| {
                        let mut session = role_session("alice", role);
                        set_search_path(&core, &mut session, path);
                        let mut txn = core.new_session_transaction();
                        let mut owner = session_for("alice");
                        owner.allow_ddl();
                        run_as_owner(&core, &mut owner, &mut txn, "BEGIN");
                        if let Some(ddl) = staged {
                            run_as_owner(&core, &mut owner, &mut txn, ddl);
                        }
                        let out =
                            core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, sql);
                        let out = verdict(&out);
                        if out.contains('|') {
                            out
                        } else {
                            "ok".to_string()
                        }
                    })
                    .collect();
                let want = match staged {
                    Some(_) => "0A000",
                    None if role == 5 && path == "s" => "42P01",
                    None => expected.unwrap_or("ok"),
                };
                assert!(
                    outcomes.iter().all(|o| o.split('|').next() == Some(want)),
                    "{role} {path} {staged:?}: {outcomes:?}"
                );
                assert!(
                    outcomes.iter().all(|o| *o == outcomes[0]),
                    "{role} {path} {staged:?}: {outcomes:?}"
                );
            }
        }
    }
}

/// `rb` の権限を、明示 Tx の `BEGIN` の時点と段を試す時点のそれぞれで付け外しするための文。
struct Toggle {
    grant: &'static str,
    revoke: &'static str,
}

const TOGGLES: [Toggle; 2] = [
    Toggle {
        grant: "GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA s TO rb",
        revoke: "REVOKE ALL ON ALL TABLES IN SCHEMA s FROM rb",
    },
    Toggle {
        grant: "GRANT USAGE ON SCHEMA s TO rb",
        revoke: "REVOKE USAGE ON SCHEMA s FROM rb",
    },
];

/// `public` と SCHEMA `s` に同名の表を 2 つずつ持つ。`same` は同じ形、`other` は列 `k` の型が `s` の側だけ違う。
/// `rb` は全部の表の `SELECT`・`UPDATE` と `s` の `USAGE` を持つ。
fn create_point_tables(core: &EngineCore) {
    run_as_operator(
        core,
        &[
            "CREATE SCHEMA s",
            "CREATE TABLE same (id BIGINT PRIMARY KEY, k INTEGER)",
            "CREATE TABLE other (id BIGINT PRIMARY KEY, k INTEGER)",
            "CREATE TABLE s.same (id BIGINT PRIMARY KEY, k INTEGER)",
            "CREATE TABLE s.other (id BIGINT PRIMARY KEY, k TEXT)",
        ],
    );
    run_as_grantor(
        core,
        &[
            "GRANT SELECT, UPDATE ON same TO rb",
            "GRANT SELECT, UPDATE ON other TO rb",
            TOGGLES[0].grant,
            TOGGLES[1].grant,
        ],
    );
}

/// 応答を `コード|文言` か `ok` にする。
fn outcome<T>(r: Result<T, engine::sql::allowlist::SqlSurfaceError>) -> String {
    r.map_or_else(|e| format!("{}|{e}", e.wire_code()), |_| "ok".to_string())
}

/// 準備した文の解決し直し・Describe・Bind は、失敗したときも、成功したときと同じ時点の権限で判定する。明示 Tx では `BEGIN` の時点と
/// 最新の両方で権限を満たすときだけ、値や型の誤りを返す。
#[test]
fn failed_steps_after_begin_use_the_same_points_as_successful_ones() {
    let mut failures = Vec::new();
    let mut reported = 0usize;
    for toggle in TOGGLES {
        for (at_begin, latest) in [(true, true), (true, false), (false, true), (false, false)] {
            let (core, _g) = world("sql4532-points");
            create_point_tables(&core);
            // `moved` は Parse の後に `search_path` を変えて `s` の表へ解決し直す。
            let run = |sql: &str, value: &str, moved: bool| {
                run_as_grantor(&core, &[toggle.grant]);
                let mut reader = role_session("alice", 2);
                let prepared = core
                    .parse_sql_prepared_with_declared_in_session(&reader, sql, &[])
                    .expect("parse");
                let prepared = std::sync::Arc::new(prepared);
                if moved {
                    set_search_path(&core, &mut reader, "s");
                }
                if !at_begin {
                    run_as_grantor(&core, &[toggle.revoke]);
                }
                let mut txn = core.new_session_transaction();
                let begin = core.execute_sql_in_txn(&ctx("alice"), &mut reader, &mut txn, "BEGIN");
                assert_eq!(outcome(begin), "ok");
                if at_begin != latest {
                    run_as_grantor(&core, &[if latest { toggle.grant } else { toggle.revoke }]);
                }
                let values: Vec<_> = (0..prepared.param_count())
                    .map(|_| Some(value.as_bytes().to_vec()))
                    .collect();
                [
                    outcome(core.refresh_prepared_in_txn(&reader, &txn, &prepared)),
                    outcome(core.describe_prepared_in_txn(&reader, &txn, &prepared)),
                    outcome(core.bind_prepared_in_txn(&reader, &txn, &prepared, &values)),
                ]
            };
            let allowed = at_begin && latest;
            for (good, bad, moved) in [
                (
                    ("SELECT id FROM s.same WHERE k = $1", "1"),
                    ("SELECT id FROM s.same WHERE k = $1", "x"),
                    false,
                ),
                (
                    ("UPDATE s.same SET k = $1 WHERE id = 1", "1"),
                    ("UPDATE s.same SET k = $1 WHERE id = 1", "x"),
                    false,
                ),
                (
                    ("SELECT id FROM same WHERE k = $1", "1"),
                    ("SELECT id FROM other WHERE k = $1", "1"),
                    true,
                ),
                (
                    ("SELECT k FROM same", ""),
                    ("SELECT k FROM other", ""),
                    true,
                ),
            ] {
                let succeeded = run(good.0, good.1, moved);
                // 見えない表の誤りに出る名前だけは、文の字句で決まるので揃える。
                let failed =
                    run(bad.0, bad.1, moved).map(|r| r.replace("table: other", "table: same"));
                let bind = &succeeded[2];
                assert_eq!(
                    bind == "ok",
                    allowed,
                    "{} {at_begin} {latest}: {bind}",
                    good.0
                );
                for (step, got) in ["refresh", "describe", "bind"].iter().zip(&failed) {
                    if allowed {
                        assert!(!got.starts_with("42501|"), "{step} {}: {got}", bad.0);
                        reported += usize::from(got != "ok");
                    } else if !(*step == "refresh" && got == "ok") && got != bind {
                        failures.push(format!(
                            "{step} {} begin={at_begin} latest={latest} {}: {got} / {bind}",
                            bad.0, toggle.revoke
                        ));
                    }
                }
                if !allowed && failed[2] == "ok" {
                    failures.push(format!("bind {}: accepted", bad.0));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(reported >= 12, "{reported}");
}

/// 明示 Tx の実行しない `EXPLAIN` は、`BEGIN` の時点と最新の両方で検証に失敗したとき、権限を判定した時点（最新）の誤りを返す。
/// 表の列の削除・作り直し・ビューへの置き換えで、Tx の外の応答（最新の検証の誤り）と比べる。権限は `BEGIN` の時点と最新を別々に
/// 変えて確かめる。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn failed_static_explain_reports_the_error_of_the_catalog_it_is_authorized_on() {
    let join = "SELECT a.id FROM s.same AS a JOIN kb AS x ON a.id = x.id WHERE a.k = 1";
    let statements = [
        join.to_string(),
        join.replace("= 1", "NOT LIKE 'x'"),
        // どちらの時点でも失敗し、誤りの文言が表とビューで違う。
        format!(
            "SELECT t.id FROM ({}) AS t",
            join.replace("a.id FROM", "a.id AS id FROM")
        ),
    ];
    let changes: [&[&str]; 3] = [
        &["ALTER TABLE s.same DROP COLUMN k"],
        &[
            "DROP TABLE s.same",
            "CREATE TABLE s.same (id BIGINT PRIMARY KEY, k BOOLEAN)",
        ],
        &[
            "DROP TABLE s.same",
            "CREATE VIEW s.same AS SELECT count(*) AS id FROM s.other",
        ],
    ];
    let (mut failures, mut both_failed) = (Vec::new(), 0usize);
    for change in changes {
        for (at_begin, latest) in [(true, true), (true, false), (false, true), (false, false)] {
            for statement in &statements {
                let sql = format!("EXPLAIN {statement}");
                let (core, _g) = world("sql4532-explain-points");
                create_point_tables(&core);
                run_as_grantor(&core, &["GRANT SELECT ON kb TO rb"]);
                let now = || {
                    let mut reader = role_session("alice", 2);
                    outcome(core.execute_sql_in_session(&ctx("alice"), &mut reader, &sql))
                };
                if !at_begin {
                    run_as_grantor(&core, &[TOGGLES[0].revoke]);
                }
                let before = now();
                let mut reader = role_session("alice", 2);
                let mut txn = core.new_session_transaction();
                let begin = core.execute_sql_in_txn(&ctx("alice"), &mut reader, &mut txn, "BEGIN");
                assert_eq!(outcome(begin), "ok");
                run_as_operator(&core, change);
                let toggle = &TOGGLES[0];
                run_as_grantor(&core, &[if latest { toggle.grant } else { toggle.revoke }]);
                let after = now();
                let got =
                    outcome(core.execute_sql_in_txn(&ctx("alice"), &mut reader, &mut txn, &sql));
                if got != after {
                    failures.push(format!(
                        "{change:?} begin={at_begin} latest={latest} {sql}: {got} / {after}"
                    ));
                }
                both_failed += usize::from(
                    before != after
                        && [&before, &after]
                            .iter()
                            .all(|r| *r != "ok" && !r.starts_with("42501|")),
                );
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(both_failed > 0, "no change altered a failure");
}

/// 明示 Tx の簡易クエリは、解析に失敗したときも、成功したときと同じ時点の権限で判定する。読み取りの文は `BEGIN` の時点、書き込みの文は
/// `BEGIN` の時点と最新の両方、実行しない `EXPLAIN` は最新だけを見る。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn failed_simple_statements_in_a_transaction_use_the_same_points_as_successful_ones() {
    let join = "SELECT a.id FROM s.same AS a JOIN kb AS x ON a.id = x.id WHERE a.k";
    let pairs = [
        (format!("{join} = 1"), format!("{join} NOT LIKE 'x'")),
        (
            format!(
                "{} = 1",
                join.replace("same AS a", "same AS plan")
                    .replace("a.", "plan.")
            ),
            format!(
                "{} NOT LIKE 'x'",
                join.replace("same AS a", "same AS plan")
                    .replace("a.", "plan.")
            ),
        ),
        (
            format!("EXPLAIN {join} = 1"),
            format!("EXPLAIN {join} NOT LIKE 'x'"),
        ),
        (
            format!("EXPLAIN ANALYZE {join} = 1"),
            format!("EXPLAIN ANALYZE {join} NOT LIKE 'x'"),
        ),
        (
            format!("EXPLAIN ANALYSE {join} = 1"),
            format!("EXPLAIN ANALYSE {join} NOT LIKE 'x'"),
        ),
        (
            format!("WITH w AS (SELECT id FROM kb) {join} = 1"),
            format!("WITH w AS (SELECT id FROM kb) {join} NOT LIKE 'x'"),
        ),
        (
            format!("DECLARE c CURSOR FOR {join} = 1"),
            format!("DECLARE c CURSOR FOR {join} NOT LIKE 'x'"),
        ),
        (
            format!("EXPLAIN (ANALYZE) {join} = 1"),
            format!("EXPLAIN (ANALYZE) {join} NOT LIKE 'x'"),
        ),
        (
            "SELECT id FROM s.same WHERE k = 1 FOR UPDATE".to_string(),
            "SELECT id FROM s.same WHERE k = 1 FOR UPDATE nosuch".to_string(),
        ),
        (
            "SELECT id FROM s.same WHERE k = 1 FOR SHARE".to_string(),
            "SELECT id FROM s.same WHERE k = 1 FOR SHARE nosuch".to_string(),
        ),
        (
            "SELECT id FROM s.same WHERE k = 1 FOR KEY SHARE".to_string(),
            "SELECT id FROM s.same WHERE k = 1 FOR KEY SHARE nosuch".to_string(),
        ),
        (
            "UPDATE s.same SET k = 1 WHERE id = 1".to_string(),
            "UPDATE s.same SET k = 1 WHERE id = 1 nosuch".to_string(),
        ),
        (
            "DELETE FROM s.same WHERE id = 1".to_string(),
            "DELETE FROM s.same WHERE id = 1 nosuch".to_string(),
        ),
        (
            "COPY s.same (id) TO STDOUT".to_string(),
            "COPY s.same (id, id) TO STDOUT".to_string(),
        ),
        (
            "INSERT INTO s.same (id, k) VALUES (9, 1)".to_string(),
            "INSERT INTO s.same (id, k) VALUES (9, 1, 1)".to_string(),
        ),
        (
            "WITH d AS (DELETE FROM s.same RETURNING id) SELECT id FROM d".to_string(),
            "WITH d AS (DELETE FROM s.same RETURNING nosuch) SELECT nosuch FROM d".to_string(),
        ),
    ];
    let mut failures = Vec::new();
    for toggle in TOGGLES {
        for (at_begin, latest) in [(true, true), (true, false), (false, true), (false, false)] {
            let (core, _g) = world("sql4532-simple-points");
            create_point_tables(&core);
            run_as_grantor(&core, &["GRANT SELECT ON kb TO rb"]);
            // 失敗する文は、どれも実行より前の解析の段で失敗する。
            for (good, bad) in &pairs {
                let parse = |sql: &str| {
                    core.parse_sql_prepared_with_declared_in_session(
                        &session_for("alice"),
                        sql,
                        &[],
                    )
                };
                assert!(parse(good).is_ok(), "{good}");
                assert!(parse(bad).is_err(), "{bad}");
            }
            let run = |sql: &str| {
                run_as_grantor(
                    &core,
                    &[if at_begin {
                        toggle.grant
                    } else {
                        toggle.revoke
                    }],
                );
                let mut reader = role_session("alice", 2);
                let mut txn = core.new_session_transaction();
                let begin = core.execute_sql_in_txn(&ctx("alice"), &mut reader, &mut txn, "BEGIN");
                assert_eq!(outcome(begin), "ok");
                if at_begin != latest {
                    run_as_grantor(&core, &[if latest { toggle.grant } else { toggle.revoke }]);
                }
                if sql.starts_with("COPY") {
                    outcome(core.begin_copy_in_txn(&ctx("alice"), &reader, &mut txn, sql))
                } else {
                    outcome(core.execute_sql_in_txn(&ctx("alice"), &mut reader, &mut txn, sql))
                }
            };
            for (good, bad) in &pairs {
                let (succeeded, failed) = (run(good), run(bad));
                let same = if succeeded.starts_with("42501|") {
                    failed == succeeded
                } else {
                    assert_eq!(succeeded, "ok", "{good}");
                    failed != "ok" && !failed.starts_with("42501|")
                };
                // `plan` という名前と、括弧で書いたオプションの `EXPLAIN` は、字句で文の種類を見分けられないので、両方の時点で判定する
                // （どちらかで権限が無ければ `42501`）。
                let stricter = (good.contains(" plan") || good.starts_with("EXPLAIN ("))
                    && !(at_begin && latest)
                    && failed.starts_with("42501|");
                if !same && !stricter {
                    failures.push(format!(
                        "begin={at_begin} latest={latest} {} {bad}: {failed} / {succeeded}",
                        toggle.revoke
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `USING PLAN` の文は、解析に失敗したときは `BEGIN` の時点と最新の両方で判定する。どちらかで権限が無ければ `42501`、両方で持てば
/// 元の誤りになる。成功する文は最新だけを見る。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn failed_using_plan_statements_in_a_transaction_need_the_privilege_at_both_points() {
    use crate::sql3743_common as plan;
    let good = "SELECT path FROM files USING PLAN('find alpha') LIMIT 10";
    let bad = "SELECT path FROM files USING PLAN('find alpha') LIMIT 10 nosuch";
    for (at_begin, latest) in [(true, true), (true, false), (false, true), (false, false)] {
        let w = plan::world_without_roles("sql4532-using-plan-points");
        let mut operator = plan::operator("alice");
        for sql in [plan::CREATE, "CREATE ROLE ra", "CREATE ROLE rb"] {
            w.core
                .execute_sql_in_session(&plan::ctx("alice"), &mut operator, sql)
                .expect(sql);
        }
        let toggle = |held: bool| {
            let sql = if held {
                "GRANT SELECT ON files TO rb"
            } else {
                "REVOKE SELECT ON files FROM rb"
            };
            let mut owner = role_session("alice", 1);
            owner.allow_ddl();
            w.core
                .execute_sql_in_session(&plan::ctx("alice"), &mut owner, sql)
                .expect(sql);
        };
        let run = |sql: &str| {
            toggle(at_begin);
            let mut reader = role_session("alice", 2);
            let mut txn = w.core.new_session_transaction();
            w.core
                .execute_sql_in_txn(&plan::ctx("alice"), &mut reader, &mut txn, "BEGIN")
                .expect("begin");
            toggle(latest);
            outcome(
                w.core
                    .execute_sql_in_txn(&plan::ctx("alice"), &mut reader, &mut txn, sql),
            )
        };
        let (succeeded, failed) = (run(good), run(bad));
        assert_eq!(
            succeeded.starts_with("42501|"),
            !latest,
            "{at_begin} {latest}: {succeeded}"
        );
        assert_ne!(failed, "ok");
        assert_eq!(
            failed.starts_with("42501|"),
            !(at_begin && latest),
            "{at_begin} {latest}: {failed}"
        );
    }
}

/// 解決し直した先の権限の拒否は、元の参照先が残っているかどうか・新しい参照先の列の型によらず同じ応答になる。
#[test]
fn moved_statements_report_the_denial_of_the_relation_they_resolve_to() {
    let mut seen = std::collections::BTreeSet::new();
    for table in ["same", "other"] {
        for dropped in [false, true] {
            for sql in [
                format!("SELECT id FROM {table} WHERE k = $1"),
                format!("SELECT k FROM {table}"),
            ] {
                let (core, _g) = world("sql4532-moved-denied");
                create_point_tables(&core);
                let mut reader = role_session("alice", 2);
                let prepared = core
                    .parse_sql_prepared_with_declared_in_session(&reader, &sql, &[])
                    .expect("parse");
                let prepared = std::sync::Arc::new(prepared);
                run_as_grantor(&core, &[TOGGLES[0].revoke]);
                if dropped {
                    run_as_operator(&core, &[&format!("DROP TABLE public.{table}")]);
                }
                set_search_path(&core, &mut reader, "s");
                let values: Vec<_> = (0..prepared.param_count())
                    .map(|_| Some(b"1".to_vec()))
                    .collect();
                seen.insert(outcome(
                    core.describe_prepared_in_session(&reader, &prepared),
                ));
                seen.insert(outcome(
                    core.bind_prepared_in_session(&reader, &prepared, &values),
                ));
                let txn = core.new_session_transaction();
                seen.insert(outcome(
                    core.describe_prepared_in_txn(&reader, &txn, &prepared),
                ));
                seen.insert(outcome(
                    core.bind_prepared_in_txn(&reader, &txn, &prepared, &values),
                ));
            }
        }
    }
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen.iter().all(|r| r.starts_with("42501|")), "{seen:?}");
}
