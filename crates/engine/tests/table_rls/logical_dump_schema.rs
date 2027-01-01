//! スキーマの DDL 書き出し（論理ダンプの DDL 側。RECOVER-16・Issue #2160。ポインタ:
//! `docs/spec/04-behavior/recovery.md` の RECOVER-16、設計メモ: `docs/design/logical-dump.md`）の結合テスト。
//!
//! 検査する契約:
//! 1. 多様なオブジェクトを作った DB から書き出した DDL を空 DB で再実行し、再度書き出した DDL の列が
//!    元と一致する（往復で同一カタログ）
//! 2. 書き出せないオブジェクト（暗黙 id の表）があればダンプ全体が失敗する（fail-closed）
//! 3. 他テナントのオブジェクトは出力にもエラーにも現れない
//! 4. ロール・権限（所有者・付与者・ACL・既定権限・メンバーシップ・初期権限）も指示文として往復し、
//!    他テナントの分は混ざらない（Issue #3096）

use engine::catalog::ddl_export::{DdlSection, SchemaDdlError, SchemaDdlScope};
use engine::core::{BootstrapUser, EngineCore, UsersFileRoleBinding};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

/// `CREATE ROLE ... PASSWORD 'SCRAM-SHA-256$...'` の SCRAM verifier の値だけを `PASSWORD ''` に置き換える。
/// 越境検査の対象文字列を作る前処理で、乱数を含む base64 の verifier に他テナントの名前が偶然現れても誤検知しないようにする。
/// `LEGACY PASSWORD` の旧形式ハッシュなど、それ以外の値は残し、他テナントの資格情報の漏えいを検出できるようにする。
/// 引用符の二重化（`''`）はリテラルの内側として扱う。
fn strip_password_literals(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    // 取り除くのは乱数を含む SCRAM verifier の値だけ。`LEGACY PASSWORD` の旧形式ハッシュなどは越境検査の対象に残す。
    const HEAD: &str = "PASSWORD 'SCRAM-SHA-256$";
    while let Some(pos) = rest.find(HEAD) {
        let head_end = pos + "PASSWORD '".len();
        if rest[..pos].ends_with("LEGACY ") {
            out.push_str(&rest[..head_end]);
            rest = &rest[head_end..];
            continue;
        }
        out.push_str(&rest[..head_end]);
        let body = &rest[head_end..];
        let bytes = body.as_bytes();
        let mut i = 0;
        let mut close = None;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                close = Some(i);
                break;
            }
            i += 1;
        }
        match close {
            Some(c) => rest = &body[c..],
            // 閉じていないリテラルは取り除かずに残す（検査対象から外さない側）。
            None => {
                out.push_str(body);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// ダンプの各文を、`PASSWORD` の値を除いたうえで改行区切りに連結する。越境検査（部分文字列の不在確認）の入力に使う。
fn dump_text_without_passwords(stmts: &[(DdlSection, String)]) -> String {
    stmts
        .iter()
        .map(|(_, s)| strip_password_literals(s))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `name` が識別子の境界（前後が英数字・`_` でない位置）で現れるか。自テナント側の存在確認に使い、
/// 別の語の一部との偶然の一致を存在の根拠にしない。
fn has_ident(text: &str, name: &str) -> bool {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    text.match_indices(name).any(|(i, m)| {
        let before = text[..i].chars().next_back();
        let after = text[i + m.len()..].chars().next();
        !before.is_some_and(is_word) && !after.is_some_and(is_word)
    })
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn open_core(path: &std::path::Path) -> EngineCore {
    EngineCore::from_storage(
        Storage::open(path).expect("open storage"),
        Box::new(CpuScalarProvider),
    )
}

fn run(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx(tenant), &mut session, sql)
}

fn ok(core: &EngineCore, tenant: &str, sql: &str) {
    run(core, tenant, sql).unwrap_or_else(|e| panic!("{sql} must succeed: {e}"));
}

/// 範囲の DDL を（区分, 文）の列として集める。
fn dump(
    core: &EngineCore,
    scope: &SchemaDdlScope,
) -> Result<Vec<(DdlSection, String)>, SchemaDdlError<std::convert::Infallible>> {
    let mut out = Vec::new();
    core.export_schema_ddl(scope, |st| {
        out.push((st.section, st.sql.to_string()));
        Ok::<(), std::convert::Infallible>(())
    })?;
    Ok(out)
}

fn replay(core: &EngineCore, tenant: &str, stmts: &[(DdlSection, String)]) {
    // 復元指示・式を持つ定義は SQL ではなく engine の復元用入口で適用する（Issue #3096・#4647）。
    let mut replay =
        crate::dump_replay::DumpReplay::new(core, ctx(tenant), SessionState::default());
    for (_, sql) in stmts {
        replay.apply(sql);
    }
    replay.finish();
}

fn populate(core: &EngineCore, t: &str) {
    for sql in [
        "CREATE TYPE mood AS ENUM ('sad', 'ok', 'it''s \"fine\"')",
        "CREATE SEQUENCE plain_seq START WITH 10 INCREMENT BY 5",
        "CREATE TABLE parent (id BIGINT PRIMARY KEY, name TEXT NOT NULL DEFAULT 'x''y', \
         score DOUBLE PRECISION DEFAULT 1.5, flag BOOLEAN DEFAULT TRUE, m mood DEFAULT 'ok', \
         created TIMESTAMP DEFAULT now(), tags TEXT[], emb VECTOR(3), \
         UNIQUE (name), CHECK (score >= 0))",
        "CREATE TABLE child (cid SERIAL PRIMARY KEY, \
         ident INTEGER GENERATED BY DEFAULT AS IDENTITY (START WITH 100 INCREMENT BY 10), \
         pid BIGINT, \
         sv BIGINT DEFAULT nextval('plain_seq'), note VARCHAR(20) COLLATE \"C\")",
        "CREATE VIEW v1 AS SELECT id, name FROM parent WHERE name = 'x'",
        "CREATE VIEW v2 (a) AS SELECT id FROM v1",
        "CREATE INDEX p_score ON parent (score) WHERE score > 1",
        "CREATE UNIQUE INDEX p_flag_id ON parent (name, id)",
        "CREATE INDEX p_lower ON parent ((lower(name)))",
        "CREATE INDEX p_emb ON parent USING hnsw (emb vector_l2_ops) WITH (m = 8, ef_construction = 32)",
        "CREATE SCHEMA app",
        "CREATE TABLE app.items (iid SERIAL PRIMARY KEY, label TEXT NOT NULL, \
         qty INTEGER GENERATED ALWAYS AS IDENTITY, UNIQUE (label))",
        "CREATE VIEW app.vi AS SELECT label FROM app.items",
        "CREATE INDEX items_label ON app.items (label)",
        "INSERT INTO parent (id, name, emb) VALUES (1, 'a', '[1,2,3]')",
        "INSERT INTO child (pid) VALUES (1)",
        "INSERT INTO child (pid) VALUES (1)",
        "CREATE FUNCTION add_one(x INTEGER, tags TEXT[]) RETURNS INTEGER LANGUAGE sql IMMUTABLE STRICT \
         PARALLEL SAFE COST 5 AS $q$ SELECT x + 1 $q$",
        "CREATE FUNCTION rows_of(n INTEGER) RETURNS TABLE(a INTEGER, b TEXT) LANGUAGE sql ROWS 3 \
         AS $q$ SELECT n, 'it''s' $q$",
        "CREATE FUNCTION app.scoped(x INTEGER) RETURNS INTEGER LANGUAGE sql AS $q$ SELECT x $q$",
        "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $q$ BEGIN RETURN NEW; END $q$",
        "CREATE TRIGGER parent_trg BEFORE INSERT OR UPDATE OF label ON app.items \
         FOR EACH ROW EXECUTE FUNCTION trg('a', 'it''s')",
        "CREATE POLICY pol_sel ON parent AS RESTRICTIVE FOR SELECT USING (id > 0)",
        "CREATE POLICY pol_ins ON parent FOR INSERT WITH CHECK (id > 0)",
        "ALTER TABLE parent ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE parent FORCE ROW LEVEL SECURITY",
        "CREATE ROLE reporter LOGIN PASSWORD 'pw' CONNECTION LIMIT 3 VALID UNTIL '2031-02-03 04:05:06.25+09'",
        "CREATE ROLE batch NOLOGIN NOINHERIT CREATEDB",
        "CREATE POLICY pol_role ON parent FOR UPDATE TO reporter, batch USING (id > 0)",
    ] {
        ok(core, t, sql);
    }
}

#[test]
fn schema_ddl_round_trips_to_an_identical_dump() {
    let p1 = unique_db_path("dump-rt-src");
    let _g1 = CleanupGuard(p1.clone());
    let p2 = unique_db_path("dump-rt-dst");
    let _g2 = CleanupGuard(p2.clone());
    let src = open_core(&p1);
    populate(&src, "tenant-a");
    let scope = SchemaDdlScope::shared_and_tenant("tenant-a");
    let first = dump(&src, &scope).expect("dump");
    // `TO` の名前付きロールは ID ではなく名前で書き出す（#4371）。
    assert!(
        first
            .iter()
            .any(|(_, sql)| sql.contains("CREATE POLICY \"pol_role\"")
                && sql.contains(" TO \"reporter\", \"batch\" USING (")),
        "{first:?}"
    );
    let dst = open_core(&p2);
    replay(&dst, "tenant-a", &first);
    let second = dump(&dst, &scope).expect("dump again");
    assert_eq!(first, second);
}

/// 往復して同一の DDL 列になることを確かめる共通処理（元の DDL 列を返す）。
fn assert_round_trip(label: &str, tenant: &str, setup: &[&str]) -> Vec<(DdlSection, String)> {
    let p1 = unique_db_path(&format!("dump-{label}-src"));
    let _g1 = CleanupGuard(p1.clone());
    let p2 = unique_db_path(&format!("dump-{label}-dst"));
    let _g2 = CleanupGuard(p2.clone());
    let src = open_core(&p1);
    for sql in setup {
        ok(&src, tenant, sql);
    }
    let scope = SchemaDdlScope::shared_and_tenant(tenant);
    let first = dump(&src, &scope).expect("dump");
    let dst = open_core(&p2);
    replay(&dst, tenant, &first);
    let second = dump(&dst, &scope).expect("dump again");
    assert_eq!(first, second, "re-dump must match the original dump");
    first
}

/// 集計の `FILTER` の入れ子の内側の表は、ビューの依存先に記録しない。以前の版のダンプには、内側の表がもう無いビューと、
/// 名前順で後ろのビューを内側で読むビューがあり、どちらもそのまま復元できる。
#[test]
fn views_with_nested_filters_restore_from_an_older_dump() {
    let nested = |inner: &str| {
        format!(
            "SELECT count(*) FILTER (WHERE id = (SELECT count(*) FILTER (WHERE id IN \
             (SELECT id FROM {inner})) FROM other)) AS c FROM t"
        )
    };
    let older: Vec<(DdlSection, String)> = [
        "CREATE TABLE other (id BIGINT PRIMARY KEY)".to_string(),
        "CREATE TABLE t (id BIGINT PRIMARY KEY)".to_string(),
        format!("CREATE VIEW a_gone AS {}", nested("gone")),
        format!("CREATE VIEW b_later AS {}", nested("z_ids")),
        "CREATE VIEW z_ids AS SELECT id FROM t".to_string(),
    ]
    .map(|sql| (DdlSection::PreData, sql))
    .into();
    let p1 = unique_db_path("dump-nested-filter-src");
    let _g1 = CleanupGuard(p1.clone());
    let p2 = unique_db_path("dump-nested-filter-dst");
    let _g2 = CleanupGuard(p2.clone());
    let src = open_core(&p1);
    replay(&src, "alice", &older);
    let scope = SchemaDdlScope::shared_and_tenant("alice");
    let first = dump(&src, &scope).expect("dump");
    let views = first.iter().filter(|(_, s)| s.contains("VIEW")).count();
    assert!(views >= 3, "{first:?}");
    let dst = open_core(&p2);
    replay(&dst, "alice", &first);
    assert_eq!(first, dump(&dst, &scope).expect("dump again"));
}

#[test]
fn every_column_type_and_default_form_round_trips() {
    let dump = assert_round_trip(
        "types",
        "tenant-a",
        &[
            "CREATE TYPE color AS ENUM ('red', 'green')",
            "CREATE TABLE wide (\
             c_text TEXT, c_vc VARCHAR, c_vcn VARCHAR(7), c_ch CHAR(3), c_vec VECTOR(4), \
             c_si SMALLINT, c_int INTEGER, \
             c_big BIGINT, c_real REAL, c_dbl DOUBLE PRECISION, c_bool BOOLEAN, c_date DATE, \
             c_ts TIMESTAMP, c_time TIME, c_tstz TIMESTAMPTZ, c_iv INTERVAL, c_bit BIT(5), \
             c_bytea BYTEA, c_json JSON, c_jsonb JSONB, c_uuid UUID, c_num NUMERIC(12, 4), \
             c_enum color, c_arr INTEGER[5], c_arr2 TEXT[][], c_earr color[3], c_narr NUMERIC(5, 2)[])",
            "CREATE TABLE \"MixedCase\" (\"Col\" INTEGER, \"under_score_9\" TEXT)",
            "CREATE VIEW \"MixedView\" AS SELECT \"Col\" FROM \"MixedCase\"",
            "CREATE TABLE vh (id INTEGER, c_half HALFVEC(3))",
            "CREATE TABLE vi (id INTEGER, c_i8 INT8VEC(3))",
            "CREATE TABLE vs (id INTEGER, c_sp SPARSEVEC(8))",
            "CREATE TABLE defaults (\
             d_text TEXT DEFAULT 'it''s', d_int INTEGER DEFAULT -5, d_dbl DOUBLE PRECISION DEFAULT 1.5e3, \
             d_bool BOOLEAN DEFAULT FALSE, d_date DATE DEFAULT CURRENT_DATE, \
             d_ts TIMESTAMP DEFAULT CURRENT_TIMESTAMP(3), d_ts2 TIMESTAMP DEFAULT now(), \
             d_t TIME DEFAULT LOCALTIME, d_enum color DEFAULT 'green', d_bytea BYTEA DEFAULT '\\xdeadbeef', \
             d_arr INTEGER[] DEFAULT '{1,2}', d_nn TEXT NOT NULL DEFAULT '', d_col TEXT COLLATE \"und-x-icu\")",
            "CREATE TABLE pk2 (a INTEGER, b TEXT, CONSTRAINT my_pk PRIMARY KEY (a, b), \
             CONSTRAINT my_uq UNIQUE (b), CONSTRAINT my_ck CHECK (a > 0 AND b = 'x'))",
            "CREATE SEQUENCE sdesc START WITH 100 INCREMENT BY -3 MINVALUE -50 MAXVALUE 100 CYCLE",
            "ALTER SEQUENCE sdesc RESTART WITH 90",
            "CREATE INDEX w_ci ON wide (c_text COLLATE \"C\")",
            "CREATE INDEX w_gin ON wide USING gin (c_jsonb jsonb_path_ops)",
            "CREATE INDEX w_half ON vh USING hnsw (c_half halfvec_ip_ops)",
            "CREATE VIEW wv AS SELECT c_text FROM wide WITH CHECK OPTION",
        ],
    );
    let all: String = dump
        .iter()
        .map(|(_, s)| s.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    for needle in [
        "HALFVEC(3)",
        "SPARSEVEC(8)",
        "NUMERIC(12, 4)",
        "BIT(5)",
        "CHAR(3)",
        "my_pk",
    ] {
        assert!(all.contains(needle), "{needle} must appear in the dump");
    }
}

#[test]
fn pre_data_precedes_post_data_and_shared_only_has_no_tenant_objects() {
    let p1 = unique_db_path("dump-sections");
    let _g1 = CleanupGuard(p1.clone());
    let src = open_core(&p1);
    populate(&src, "tenant-a");
    let all = dump(&src, &SchemaDdlScope::shared_and_tenant("tenant-a")).expect("dump");
    let first_post = all
        .iter()
        .position(|(s, _)| *s == DdlSection::PostData)
        .expect("has post data");
    assert!(all[..first_post]
        .iter()
        .all(|(s, _)| *s == DdlSection::PreData));
    assert!(all[first_post..]
        .iter()
        .all(|(s, _)| *s == DdlSection::PostData));
    let shared = dump(&src, &SchemaDdlScope::shared_only()).expect("shared dump");
    let text: String = shared
        .iter()
        .map(|(_, s)| s.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    for tenant_only in [
        "SCHEMA", "ROLE", "FUNCTION", "TRIGGER", "POLICY", "setval", "app.",
    ] {
        assert!(
            !text.contains(tenant_only),
            "{tenant_only} must not be in a shared-only dump"
        );
    }
    assert!(text.contains("CREATE TABLE \"parent\""));
}

#[test]
fn other_tenants_objects_never_appear_in_a_tenants_dump() {
    let p1 = unique_db_path("dump-tenants");
    let _g1 = CleanupGuard(p1.clone());
    let src = open_core(&p1);
    ok(
        &src,
        "tenant-a",
        "CREATE TABLE shared_t (id BIGINT PRIMARY KEY, v TEXT)",
    );
    ok(&src, "tenant-a", "CREATE SCHEMA a_only");
    ok(&src, "tenant-a", "CREATE TABLE a_only.at1 (x INTEGER)");
    ok(
        &src,
        "tenant-a",
        "CREATE ROLE role_of_a LOGIN PASSWORD 'pw'",
    );
    ok(&src, "tenant-b", "CREATE SCHEMA b_secret");
    ok(&src, "tenant-b", "CREATE TABLE b_secret.bt1 (x INTEGER)");
    ok(
        &src,
        "tenant-b",
        "CREATE VIEW b_secret.bv AS SELECT x FROM b_secret.bt1",
    );
    ok(
        &src,
        "tenant-b",
        "CREATE ROLE role_of_b LOGIN PASSWORD 'pw'",
    );
    ok(
        &src,
        "tenant-b",
        "CREATE FUNCTION fn_of_b(x INTEGER) RETURNS INTEGER LANGUAGE sql AS $q$ SELECT x $q$",
    );
    ok(
        &src,
        "tenant-b",
        "CREATE POLICY pol_of_b ON shared_t USING (id > 0)",
    );
    ok(
        &src,
        "tenant-b",
        "ALTER TABLE shared_t ENABLE ROW LEVEL SECURITY",
    );
    let a = dump(&src, &SchemaDdlScope::shared_and_tenant("tenant-a")).expect("dump a");
    let text = dump_text_without_passwords(&a);
    for secret in [
        "b_secret",
        "bt1",
        "role_of_b",
        "fn_of_b",
        "pol_of_b",
        "ROW LEVEL SECURITY",
    ] {
        assert!(!text.contains(secret), "{secret} leaked into tenant-a dump");
    }
    assert!(has_ident(&text, "a_only") && has_ident(&text, "role_of_a"));
    let b = dump(&src, &SchemaDdlScope::shared_and_tenant("tenant-b")).expect("dump b");
    let text_b = dump_text_without_passwords(&b);
    for secret in ["a_only", "at1", "role_of_a"] {
        assert!(
            !text_b.contains(secret),
            "{secret} leaked into tenant-b dump"
        );
    }
    assert!(has_ident(&text_b, "b_secret") && has_ident(&text_b, "pol_of_b"));
    // 他テナントしか SCHEMA を持たない状況でも、テナントを持たない共有分の書き出しは成功する。
    dump(&src, &SchemaDdlScope::shared_only()).expect("shared dump");
}

#[test]
fn table_with_implicit_id_row_identity_fails_the_whole_dump() {
    use engine::catalog::{ColumnDef, ColumnType, TableSchema};
    let p1 = unique_db_path("dump-legacy");
    let _g1 = CleanupGuard(p1.clone());
    let storage = Storage::open(&p1).expect("open");
    storage
        .create_table(&TableSchema::new(
            "legacy_docs",
            vec![ColumnDef::new("body", ColumnType::Text, true)],
        ))
        .expect("create legacy table");
    let mut seen = 0u32;
    let err = storage
        .export_schema_ddl(&SchemaDdlScope::shared_only(), |_| {
            seen += 1;
            Ok::<(), std::convert::Infallible>(())
        })
        .expect_err("legacy row identity cannot be written as SQL");
    match err {
        SchemaDdlError::Unsupported(u) => {
            assert_eq!(u.kind, "table");
            // 固定文言で、表名を含めない。
            assert!(!u.reason.contains("legacy_docs"));
        }
        other => panic!("expected Unsupported, got {other:?}"),
    }
}

#[test]
fn sink_errors_stop_the_dump() {
    let p1 = unique_db_path("dump-sink");
    let _g1 = CleanupGuard(p1.clone());
    let src = open_core(&p1);
    ok(&src, "tenant-a", "CREATE TABLE t (a INTEGER)");
    let err = src
        .export_schema_ddl(&SchemaDdlScope::shared_only(), |_| {
            Err::<(), &str>("disk full")
        })
        .expect_err("sink error");
    assert!(matches!(err, SchemaDdlError::Sink("disk full")));
}

/// SCHEMA 配下の単独 SEQUENCE（定義・RESTART・現在値）と、SCHEMA 配下の表の SERIAL・IDENTITY の
/// 現在値が往復で一致する（Issue #3097）。
#[test]
fn schema_scoped_sequences_round_trip_with_current_values() {
    let dump = assert_round_trip(
        "scoped-seq",
        "tenant-a",
        &[
            "CREATE SCHEMA app",
            "CREATE SEQUENCE app.counter START WITH 7 INCREMENT BY 3 MAXVALUE 100 CYCLE",
            "ALTER SEQUENCE app.counter RESTART WITH 13",
            "CREATE TABLE app.items (iid SERIAL PRIMARY KEY, \
             qty INTEGER GENERATED BY DEFAULT AS IDENTITY (START WITH 50), \
             n BIGINT DEFAULT nextval('app.counter'))",
            "INSERT INTO app.items (qty) VALUES (1)",
            "INSERT INTO app.items (qty) VALUES (2)",
            "SELECT setval('app.counter', 40, TRUE)",
        ],
    );
    let text: String = dump
        .iter()
        .map(|(_, s)| s.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("CREATE SEQUENCE app.counter START WITH 7"));
    assert!(text.contains("ALTER SEQUENCE app.counter RESTART WITH 13"));
    assert!(text.contains("SELECT setval('app.counter', 40, TRUE)"));
    assert!(text.contains("SELECT setval('app.items_iid_seq', 2, TRUE)"));
}

/// 他テナントの SCHEMA 配下の SEQUENCE（定義・現在値）は、自テナントのダンプの成否にも内容にも
/// 影響しない（Issue #3097）。
#[test]
fn other_tenants_schema_scoped_sequences_do_not_affect_the_dump() {
    let p1 = unique_db_path("dump-scoped-seq-tenants");
    let _g1 = CleanupGuard(p1.clone());
    let src = open_core(&p1);
    ok(&src, "tenant-a", "CREATE SCHEMA app");
    ok(&src, "tenant-a", "CREATE SEQUENCE app.q START WITH 5");
    ok(&src, "tenant-a", "SELECT setval('app.q', 9, TRUE)");
    let scope = SchemaDdlScope::shared_and_tenant("tenant-a");
    let before = dump(&src, &scope).expect("dump");
    ok(&src, "tenant-b", "CREATE SCHEMA b_secret");
    ok(&src, "tenant-b", "CREATE SEQUENCE b_secret.bq START WITH 1");
    ok(&src, "tenant-b", "SELECT setval('b_secret.bq', 77, TRUE)");
    ok(
        &src,
        "tenant-b",
        "CREATE TABLE b_secret.bt (id SERIAL PRIMARY KEY)",
    );
    ok(&src, "tenant-b", "INSERT INTO b_secret.bt DEFAULT VALUES");
    let after = dump(&src, &scope).expect("dump with other tenant state");
    assert_eq!(before, after);
    let text = dump_text_without_passwords(&after);
    assert!(!text.contains("b_secret"));
    let b = dump(&src, &SchemaDdlScope::shared_and_tenant("tenant-b")).expect("dump b");
    assert!(b
        .iter()
        .any(|(_, s)| s.contains("setval('b_secret.bq', 77")));
    assert!(!b.iter().any(|(_, s)| s.contains("app.q")));
}

/// SCHEMA 配下の ENUM 型（`CREATE TYPE s.mood`。Issue #3288）が、同名の public の型と並んで往復で一致し、
/// SCHEMA 修飾の `CREATE TYPE` として書き出される（共有の型が先）。他テナントの同名 SCHEMA・型は自テナントの
/// ダンプの成否にも内容にも影響しない。
#[test]
fn schema_scoped_enum_types_round_trip_and_other_tenants_do_not_leak() {
    let p1 = unique_db_path("dump-scoped-enum-src");
    let _g1 = CleanupGuard(p1.clone());
    let p2 = unique_db_path("dump-scoped-enum-dst");
    let _g2 = CleanupGuard(p2.clone());
    let src = open_core(&p1);
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TYPE mood AS ENUM ('p')",
        "CREATE TYPE app.zeta AS ENUM ('a', 'it''s')",
        "CREATE TYPE app.mood AS ENUM ('s')",
    ] {
        ok(&src, "tenant-a", sql);
    }
    let scope = SchemaDdlScope::shared_and_tenant("tenant-a");
    let before = dump(&src, &scope).expect("dump");
    // 他テナントの同名 SCHEMA・型は自テナントのダンプを変えない。
    ok(&src, "tenant-b", "CREATE SCHEMA app");
    ok(&src, "tenant-b", "CREATE TYPE app.secret AS ENUM ('b')");
    let after = dump(&src, &scope).expect("dump with other tenant state");
    assert_eq!(before, after);
    let types: Vec<&str> = after
        .iter()
        .map(|(_, s)| s.as_str())
        .filter(|s| s.starts_with("CREATE TYPE "))
        .collect();
    assert_eq!(
        types,
        vec![
            "CREATE TYPE \"mood\" AS ENUM ('p')",
            "CREATE TYPE app.mood AS ENUM ('s')",
            "CREATE TYPE app.zeta AS ENUM ('a', 'it''s')",
        ]
    );
    assert!(!dump_text_without_passwords(&after).contains("secret"));
    // 空の DB へ復元して再書き出しが一致する。
    let dst = open_core(&p2);
    replay(&dst, "tenant-a", &before);
    assert_eq!(dump(&dst, &scope).expect("dump again"), before);
    // tenant-b 自身のダンプには自分の型が出る。
    let b = dump(&src, &SchemaDdlScope::shared_and_tenant("tenant-b")).expect("dump b");
    assert!(b
        .iter()
        .any(|(_, s)| s == "CREATE TYPE app.secret AS ENUM ('b')"));
}

/// SCHEMA 配下の ENUM 型を使う列（スカラー・配列。Issue #3289）が、公開名（`schema.name`。内部キーの `#` を
/// 含まない）で書き出され、往復で同一のダンプになる。SCHEMA の改名後は改名後の名前で書き出される。
#[test]
fn schema_scoped_enum_columns_round_trip_with_public_names() {
    let setup = [
        "CREATE SCHEMA app",
        "CREATE TYPE app.mood AS ENUM ('a', 'b')",
        "CREATE TABLE app.t (id BIGINT PRIMARY KEY, m app.mood, ms app.mood[4])",
        "INSERT INTO app.t (id, m) VALUES (1, 'a')",
    ];
    let first = assert_round_trip("scoped-enum-col", "tenant-a", &setup);
    let table = first
        .iter()
        .map(|(_, s)| s.as_str())
        .find(|s| s.starts_with("CREATE TABLE app.t"))
        .expect("table ddl");
    assert!(table.contains("app.mood"), "{table}");
    assert!(!first.iter().any(|(_, s)| s.contains('#')), "{first:?}");
    // 改名後の公開名で書き出され、再往復も一致する。
    let mut renamed: Vec<&str> = setup.to_vec();
    renamed.push("ALTER SCHEMA app RENAME TO app2");
    let after = assert_round_trip("scoped-enum-col-renamed", "tenant-a", &renamed);
    assert!(
        after.iter().any(|(_, s)| s.contains("app2.mood")),
        "{after:?}"
    );
    assert!(!after.iter().any(|(_, s)| s.contains("app.mood")));
}

fn user(line: usize, name: &str, tenant: &str, ddl: bool) -> BootstrapUser {
    BootstrapUser {
        line,
        username: name.to_string(),
        tenant_id: tenant.to_string(),
        phc: format!("$argon2id$v=19$m=1,t=1,p=1$c2FsdA$phc-of-{name}-{tenant}"),
        scram_verifier: None,
        ddl_listed: ddl,
    }
}

/// 認証層が行う束縛の写し（ロールの束縛・全権限フラグ・DDL 権限）。
fn bound_session(core: &EngineCore, tenant: &str, name: &str, ddl: bool) -> SessionState {
    let UsersFileRoleBinding::Role(c) = core.resolve_users_file_role(tenant, name).expect("find")
    else {
        panic!("{name} must be bound");
    };
    let mut s = SessionState::default();
    s.bind_role_ids(c.role_id, c.role_id);
    assert!(s.bind_resolution_tenant(tenant));
    if ddl {
        s.allow_ddl();
    }
    if c.initial_privileges.all_object_privileges {
        s.grant_bootstrap_all_privileges();
    }
    s
}

fn run_as(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
        .unwrap_or_else(|e| panic!("{sql} must succeed: {e}"));
}

/// ロール・権限（所有者・付与者の連鎖・列・PUBLIC・関数・SEQUENCE・既定権限・メンバーシップ・初期権限・
/// 旧形式ハッシュ・マーカー）を持つテナントを作る（Issue #3096）。
fn populate_access(core: &EngineCore, t: &str) {
    core.bootstrap_users_file(&[user(1, "alice", t, true), user(2, "bob", t, false)])
        .expect("bootstrap");
    for sql in [
        "CREATE ROLE reader LOGIN PASSWORD 'pw'",
        "CREATE ROLE writer NOLOGIN NOINHERIT",
    ] {
        ok(core, t, sql);
    }
    let mut alice = bound_session(core, t, "alice", true);
    for sql in [
        "CREATE SCHEMA s1",
        "CREATE TABLE tab (a INTEGER, b INTEGER)",
        "CREATE TABLE s1.u (a INTEGER)",
        "CREATE VIEW vw AS SELECT a FROM tab",
        "CREATE SEQUENCE q",
        "CREATE FUNCTION f(x INTEGER) RETURNS INTEGER LANGUAGE sql AS $q$ SELECT x $q$",
        "CREATE FUNCTION g(x INTEGER, y TEXT) RETURNS INTEGER LANGUAGE sql AS $q$ SELECT x $q$",
        "GRANT SELECT ON tab TO reader WITH GRANT OPTION",
        "GRANT UPDATE (b) ON tab TO PUBLIC",
        "GRANT USAGE ON SCHEMA s1 TO reader",
        "GRANT SELECT ON s1.u TO writer",
        "GRANT SELECT ON vw TO bob",
        "GRANT USAGE ON SEQUENCE q TO reader",
        "REVOKE EXECUTE ON FUNCTION f FROM PUBLIC",
        "GRANT EXECUTE ON FUNCTION f TO reader",
        "GRANT reader TO writer",
        "GRANT writer TO bob WITH ADMIN OPTION",
        "ALTER DEFAULT PRIVILEGES FOR ROLE alice IN SCHEMA s1 GRANT SELECT ON TABLES TO reader",
        "ALTER DEFAULT PRIVILEGES FOR ROLE alice REVOKE EXECUTE ON FUNCTIONS FROM PUBLIC",
    ] {
        run_as(core, t, &mut alice, sql);
    }
    // GRANT OPTION を受けた非所有者が再付与する（付与者の連鎖）。
    let mut reader = bound_session(core, t, "reader", false);
    run_as(core, t, &mut reader, "GRANT SELECT ON tab TO writer");
}

fn dump_text(core: &EngineCore, tenant: &str) -> Vec<(DdlSection, String)> {
    dump(core, &SchemaDdlScope::shared_and_tenant(tenant)).expect("dump")
}

#[test]
fn roles_and_privileges_round_trip_to_an_identical_dump() {
    let p1 = unique_db_path("dump-priv-src");
    let _g1 = CleanupGuard(p1.clone());
    let p2 = unique_db_path("dump-priv-dst");
    let _g2 = CleanupGuard(p2.clone());
    let src = open_core(&p1);
    populate_access(&src, "tenant-a");
    let first = dump_text(&src, "tenant-a");
    let all: String = first
        .iter()
        .map(|(_, s)| s.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    for needle in [
        "RESTORE BOOTSTRAP MARKER",
        "RESTORE ROLE \"alice\" BOOTSTRAP PRIVILEGES ALL_OBJECTS, DDL",
        "RESTORE ROLE \"alice\" LEGACY PASSWORD",
        "RESTORE MEMBERSHIP",
        "RESTORE OWNER TABLE \"tab\" TO \"alice\"",
        "RESTORE OWNER TABLE \"vw\" TO \"alice\"",
        "RESTORE OWNER SCHEMA \"s1\" TO \"alice\"",
        "RESTORE ACL TABLE \"tab\" TO \"writer\" BY \"reader\" PRIVILEGES SELECT",
        "RESTORE ACL COLUMN \"tab\" \"b\" TO PUBLIC BY \"alice\" PRIVILEGES UPDATE",
        "RESTORE ACL INIT FUNCTION",
        "RESTORE DEFAULT ACL ROLE \"alice\" IN SCHEMA \"s1\" KIND TABLES TO \"reader\"",
        "RESTORE DEFAULT ACL INIT ROLE \"alice\"",
    ] {
        assert!(all.contains(needle), "dump must contain {needle:?}\n{all}");
    }
    let dst = open_core(&p2);
    replay(&dst, "tenant-a", &first);
    assert_eq!(first, dump_text(&dst, "tenant-a"), "re-dump must match");
    // 復元先の資格情報（旧形式ハッシュ・初期権限・マーカー）が引ける。
    let UsersFileRoleBinding::Role(c) = dst
        .resolve_users_file_role("tenant-a", "alice")
        .expect("find")
    else {
        panic!("alice must exist");
    };
    assert!(c.initial_privileges.all_object_privileges && c.initial_privileges.ddl);
    assert!(c.bootstrapped);
}

/// ビューの所有者は復元の後も同じで、本文の表の権限をその所有者で判定する（Issue #4693）。
#[test]
fn a_restored_view_is_still_judged_as_its_owner() {
    let p1 = unique_db_path("dump-view-owner-src");
    let _g1 = CleanupGuard(p1.clone());
    let p2 = unique_db_path("dump-view-owner-dst");
    let _g2 = CleanupGuard(p2.clone());
    let src = open_core(&p1);
    populate_access(&src, "tenant-a");
    let mut alice = bound_session(&src, "tenant-a", "alice", true);
    for sql in [
        "CREATE TABLE shut (a INTEGER)",
        "CREATE VIEW moved AS SELECT a FROM shut",
        "GRANT SELECT ON moved TO bob",
        "ALTER VIEW moved OWNER TO reader",
    ] {
        run_as(&src, "tenant-a", &mut alice, sql);
    }
    let dst = open_core(&p2);
    replay(&dst, "tenant-a", &dump_text(&src, "tenant-a"));
    for core in [&src, &dst] {
        let mut alice = bound_session(core, "tenant-a", "alice", true);
        let mut bob = bound_session(core, "tenant-a", "bob", false);
        let mut read = || {
            core.execute_sql_in_session(&ctx("tenant-a"), &mut bob, "SELECT a FROM moved")
                .map(|_| "ok")
                .map_err(|e| e.wire_code().to_string())
        };
        assert_eq!(read(), Err("42501".to_string()));
        run_as(
            core,
            "tenant-a",
            &mut alice,
            "GRANT SELECT ON shut TO reader",
        );
        assert_eq!(read(), Ok("ok"));
    }
}

/// 実体化印（関数 ACL・既定権限）は対応する ACL 行より必ず先に出力される（Issue #3096。
/// 復元は文ごとに別 txn で commit するため、印なしの ACL 行という中間状態を作らない）。
#[test]
fn acl_init_markers_precede_their_acl_rows_in_the_dump() {
    let p1 = unique_db_path("dump-priv-order");
    let _g1 = CleanupGuard(p1.clone());
    let src = open_core(&p1);
    populate_access(&src, "tenant-a");
    let lines: Vec<String> = dump_text(&src, "tenant-a")
        .into_iter()
        .map(|(_, s)| s)
        .collect();
    let pos = |pred: &dyn Fn(&str) -> bool| lines.iter().position(|l| pred(l));
    let last_init = lines
        .iter()
        .rposition(|l| l.starts_with("RESTORE ACL INIT FUNCTION"))
        .expect("init marker");
    let first_fn_acl = pos(&|l| l.starts_with("RESTORE ACL FUNCTION")).expect("function acl row");
    assert!(
        last_init < first_fn_acl,
        "function ACL init must come first"
    );
    let last_def_init = lines
        .iter()
        .rposition(|l| l.starts_with("RESTORE DEFAULT ACL INIT"))
        .expect("default init marker");
    let first_def = pos(&|l| l.starts_with("RESTORE DEFAULT ACL ROLE")).expect("default acl row");
    assert!(
        last_def_init < first_def,
        "default ACL init must come first"
    );
}

#[test]
fn another_tenants_roles_and_privileges_never_reach_the_dump() {
    let p1 = unique_db_path("dump-priv-iso");
    let _g1 = CleanupGuard(p1.clone());
    let src = open_core(&p1);
    populate_access(&src, "tenant-a");
    // 他テナントには同名ロールと、固有名のロール・SCHEMA・権限を作る。
    src.bootstrap_users_file(&[user(3, "alice", "tenant-b", true)])
        .expect("bootstrap b");
    ok(&src, "tenant-b", "CREATE ROLE other_secret NOLOGIN");
    let mut b = bound_session(&src, "tenant-b", "alice", true);
    run_as(&src, "tenant-b", &mut b, "CREATE SCHEMA hidden_schema");
    run_as(
        &src,
        "tenant-b",
        &mut b,
        "GRANT USAGE ON SCHEMA hidden_schema TO other_secret",
    );
    let a_dump = dump_text(&src, "tenant-a");
    let all = dump_text_without_passwords(&a_dump);
    for leaked in [
        "other_secret",
        "hidden_schema",
        "tenant-b",
        "phc-of-alice-tenant-b",
    ] {
        assert!(
            !all.contains(leaked),
            "tenant-a dump must not mention {leaked}"
        );
    }
    // 共有のみのダンプには権限系を一切出さない。
    let shared = dump(&src, &SchemaDdlScope::shared_only()).expect("shared dump");
    assert!(shared.iter().all(|(_, s)| !s.starts_with("RESTORE ")));
    // 復元した tenant-a から tenant-b のロールは引けない。
    let p2 = unique_db_path("dump-priv-iso-dst");
    let _g2 = CleanupGuard(p2.clone());
    let dst = open_core(&p2);
    replay(&dst, "tenant-a", &a_dump);
    let err = dst
        .apply_restore_directive(
            "tenant-a",
            "RESTORE ROLE \"other_secret\" BOOTSTRAP PRIVILEGES DDL",
        )
        .expect_err("unknown role in this tenant");
    assert_eq!(err.wire_code(), "42704");
}

#[test]
fn restore_directives_reject_unknown_names_and_malformed_text_with_fixed_messages() {
    let p1 = unique_db_path("dump-priv-bad");
    let _g1 = CleanupGuard(p1.clone());
    let src = open_core(&p1);
    ok(&src, "tenant-a", "CREATE ROLE r1 NOLOGIN");
    for (text, code) in [
        ("RESTORE OWNER TABLE \"nosuch\" TO \"r1\"", "42704"),
        ("RESTORE OWNER SCHEMA \"nosuch\" TO \"r1\"", "42704"),
        (
            "RESTORE ACL TABLE \"t\" TO PUBLIC BY \"r1\" PRIVILEGES SELECT",
            "42704",
        ),
        ("RESTORE ACL INIT FUNCTION 'nosuch(integer)'", "42704"),
        (
            "RESTORE MEMBERSHIP \"r1\" MEMBER \"nobody\" GRANTOR NONE OPTIONS NONE",
            "42704",
        ),
        (
            "RESTORE ROLE \"r1\" LEGACY PASSWORD 'x'; DROP TABLE t",
            "42601",
        ),
        ("DROP TABLE t", "42601"),
    ] {
        let err = src
            .apply_restore_directive("tenant-a", text)
            .expect_err(text);
        assert_eq!(err.wire_code(), code, "{text}");
        let shown = format!("{err} {err:?}");
        assert!(
            !shown.contains("nosuch") && !shown.contains("nobody"),
            "{shown}"
        );
    }
    // 旧形式ハッシュは 1 度だけ（既にあるロールへの上書きは拒否）。
    src.apply_restore_directive("tenant-a", "RESTORE ROLE \"r1\" LEGACY PASSWORD 'hash-1'")
        .expect("first");
    let err = src
        .apply_restore_directive("tenant-a", "RESTORE ROLE \"r1\" LEGACY PASSWORD 'hash-2'")
        .expect_err("second");
    assert_eq!(err.wire_code(), "22023");
    assert!(!format!("{err} {err:?}").contains("hash-"));
}

/// 所有者・表の権限の指示は matview にも適用できる。列の権限・索引名・SEQUENCE 名・不在の名前・
/// 他テナントの SCHEMA 配下の matview への指示は、同じ `42704` と固定文言で拒否する（Issue #4656）。
// intentional: docs/design/logical-dump.md
#[test]
fn restore_directives_accept_matviews_but_not_columns_or_foreign_names() {
    let p1 = unique_db_path("dump-priv-matview");
    let _g1 = CleanupGuard(p1.clone());
    let src = open_core(&p1);
    for sql in [
        "CREATE ROLE r1 NOLOGIN",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, v TEXT)",
        "CREATE SCHEMA s1",
        "CREATE TABLE s1.u (id BIGINT PRIMARY KEY, v TEXT)",
        "CREATE MATERIALIZED VIEW m AS SELECT id, v FROM t",
        "CREATE MATERIALIZED VIEW s1.m2 AS SELECT id, v FROM s1.u",
        "CREATE INDEX m_v ON m (v)",
        "CREATE SEQUENCE q",
    ] {
        ok(&src, "tenant-a", sql);
    }
    ok(&src, "tenant-b", "CREATE ROLE r2 NOLOGIN");
    for text in [
        "RESTORE OWNER TABLE \"m\" TO \"r1\"",
        "RESTORE OWNER TABLE \"s1\".\"m2\" TO \"r1\"",
        "RESTORE ACL TABLE \"m\" TO PUBLIC BY \"r1\" PRIVILEGES SELECT",
        "RESTORE ACL TABLE \"s1\".\"m2\" TO \"r1\" BY \"r1\" PRIVILEGES MAINTAIN",
    ] {
        src.apply_restore_directive("tenant-a", text)
            .unwrap_or_else(|e| panic!("{text}: {e}"));
    }
    let rejected = |tenant: &str, text: &str| {
        let err = src.apply_restore_directive(tenant, text).expect_err(text);
        assert_eq!(err.wire_code(), "42704", "{text}");
        format!("{err} {err:?}")
    };
    let absent = rejected("tenant-a", "RESTORE OWNER TABLE \"nosuch\" TO \"r1\"");
    for (tenant, text) in [
        // 列の権限は `GRANT` が matview に受理しないため、指示も受理しない。
        (
            "tenant-a",
            "RESTORE ACL COLUMN \"m\" \"v\" TO PUBLIC BY \"r1\" PRIVILEGES SELECT",
        ),
        // 所有者・表の権限を持てない種別と、不在の名前は区別しない。
        ("tenant-a", "RESTORE OWNER TABLE \"m_v\" TO \"r1\""),
        ("tenant-a", "RESTORE OWNER TABLE \"q\" TO \"r1\""),
        (
            "tenant-a",
            "RESTORE ACL TABLE \"q\" TO PUBLIC BY \"r1\" PRIVILEGES SELECT",
        ),
        (
            "tenant-a",
            "RESTORE OWNER TABLE \"s1\".\"nosuch\" TO \"r1\"",
        ),
        // テナント境界。他テナントの SCHEMA は不在と同じ応答にする。
        ("tenant-b", "RESTORE OWNER TABLE \"s1\".\"m2\" TO \"r2\""),
        (
            "tenant-b",
            "RESTORE OWNER TABLE \"s1\".\"nosuch\" TO \"r2\"",
        ),
        (
            "tenant-b",
            "RESTORE ACL TABLE \"s1\".\"m2\" TO PUBLIC BY \"r2\" PRIVILEGES SELECT",
        ),
        // テナント境界。他テナントのロールは指定できない。
        ("tenant-b", "RESTORE OWNER TABLE \"m\" TO \"r1\""),
    ] {
        assert_eq!(rejected(tenant, text), absent, "{tenant}: {text}");
    }
    // 列に所有者は無く、指示の文法が受け付けない。
    let err = src
        .apply_restore_directive("tenant-a", "RESTORE OWNER COLUMN \"m\" \"v\" TO \"r1\"")
        .expect_err("columns have no owner");
    assert_eq!(err.wire_code(), "42601");
}

/// 論理ダンプ（スキーマ・データ・末尾の再計算）の DDL 文だけを集める。
fn logical(core: &EngineCore, scope: &SchemaDdlScope) -> Vec<(DdlSection, String)> {
    use engine::catalog::ddl_export::{LogicalDumpItem, TableDataFormat};
    let mut out = Vec::new();
    core.export_logical_dump(scope, TableDataFormat::Insert, |item| {
        if let LogicalDumpItem::Schema(st) = item {
            out.push((st.section, st.sql.to_string()));
        }
        Ok::<(), std::convert::Infallible>(())
    })
    .expect("logical dump");
    out
}

/// マテリアライズド VIEW（列別名・VIEW を読む・matview を読む・実体化前のまま・索引つき）が、
/// スキーマだけの書き出しで `WITH NO DATA` として往復し、REFRESH は出ない（Issue #3097）。
#[test]
fn materialized_views_round_trip_as_no_data_in_the_schema_dump() {
    let dump = assert_round_trip(
        "matview",
        "tenant-a",
        &[
            "CREATE TABLE base (a INTEGER PRIMARY KEY, b TEXT)",
            "INSERT INTO base (a, b) VALUES (1, 'x')",
            "CREATE VIEW bv AS SELECT a, b FROM base",
            "CREATE MATERIALIZED VIEW mv_z (x, y) AS SELECT a, b FROM bv",
            "CREATE MATERIALIZED VIEW mv_a AS SELECT x FROM mv_z",
            "CREATE MATERIALIZED VIEW mv_empty AS SELECT a FROM base WITH NO DATA",
            "CREATE UNIQUE INDEX mv_z_uq ON mv_z (x)",
            "CREATE INDEX mv_z_y ON mv_z (y)",
        ],
    );
    let stmts: Vec<&str> = dump.iter().map(|(_, s)| s.as_str()).collect();
    assert!(!stmts.iter().any(|s| s.starts_with("REFRESH")));
    let pos = |needle: &str| {
        stmts
            .iter()
            .position(|s| s.contains(needle))
            .unwrap_or_else(|| panic!("{needle} must appear"))
    };
    // 読まれる側が先（bv → mv_z → mv_a）。
    assert!(pos("CREATE VIEW \"bv\"") < pos("CREATE MATERIALIZED VIEW \"mv_z\""));
    assert!(pos("CREATE MATERIALIZED VIEW \"mv_z\"") < pos("CREATE MATERIALIZED VIEW \"mv_a\""));
    assert!(stmts
        .iter()
        .all(|s| !s.starts_with("CREATE MATERIALIZED VIEW") || s.ends_with(" WITH NO DATA")));
    assert!(stmts
        .iter()
        .any(|s| s.contains("CREATE UNIQUE INDEX \"mv_z_uq\" ON \"mv_z\"")));
    assert!(stmts
        .iter()
        .any(|s| s.contains("CREATE INDEX \"mv_z_y\" ON \"mv_z\"")));
}

/// matview は関数の後ろに出す（復元時の `WITH NO DATA` は本文を解析するため、問合せが呼ぶ関数が
/// 先に要る。現行の SQL 表層は VIEW 本文での関数呼び出しを受理しないので、出力順だけを固定する）。
/// matview に依存しない VIEW は関数より前のまま（Issue #3097）。
#[test]
fn materialized_views_are_dumped_after_functions() {
    let dump = assert_round_trip(
        "matview_fn",
        "tenant-a",
        &[
            "CREATE TABLE base (a INTEGER PRIMARY KEY)",
            "CREATE FUNCTION add_one(x INTEGER) RETURNS INTEGER LANGUAGE sql AS $q$ SELECT x + 1 $q$",
            "CREATE VIEW plain_v AS SELECT a FROM base",
            "CREATE MATERIALIZED VIEW mv_f AS SELECT a FROM base",
        ],
    );
    let stmts: Vec<&str> = dump.iter().map(|(_, s)| s.as_str()).collect();
    let pos = |needle: &str| {
        stmts
            .iter()
            .position(|s| s.contains(needle))
            .unwrap_or_else(|| panic!("{needle} must appear"))
    };
    assert!(pos("CREATE VIEW \"plain_v\"") < pos("CREATE FUNCTION"));
    assert!(pos("CREATE FUNCTION") < pos("CREATE MATERIALIZED VIEW \"mv_f\""));
}

/// 論理ダンプは、選択したテナント自身の実体がある matview だけを依存順に末尾で再計算する。
/// 往復後も、実体化前のままの matview は実体化前のまま（Issue #3097）。
#[test]
fn logical_dump_refreshes_only_materialized_views_with_the_tenants_own_entity() {
    let p1 = unique_db_path("dump-matview-refresh-src");
    let _g1 = CleanupGuard(p1.clone());
    let p2 = unique_db_path("dump-matview-refresh-dst");
    let _g2 = CleanupGuard(p2.clone());
    let src = open_core(&p1);
    for sql in [
        "CREATE TABLE base (a INTEGER PRIMARY KEY)",
        "INSERT INTO base (a) VALUES (1), (2)",
        "CREATE MATERIALIZED VIEW mv_z AS SELECT a FROM base",
        "CREATE MATERIALIZED VIEW mv_a AS SELECT a FROM mv_z",
        "CREATE MATERIALIZED VIEW mv_empty AS SELECT a FROM base WITH NO DATA",
    ] {
        ok(&src, "tenant-a", sql);
    }
    let scope = SchemaDdlScope::shared_and_tenant("tenant-a");
    let first = logical(&src, &scope);
    let refreshes: Vec<&str> = first
        .iter()
        .map(|(_, s)| s.as_str())
        .filter(|s| s.starts_with("REFRESH"))
        .collect();
    assert_eq!(
        refreshes,
        vec![
            "REFRESH MATERIALIZED VIEW \"mv_z\"",
            "REFRESH MATERIALIZED VIEW \"mv_a\""
        ]
    );
    // 再計算は最後の文（データの後）。
    assert!(first.last().is_some_and(
        |(sec, s)| *sec == DdlSection::PostData && s == "REFRESH MATERIALIZED VIEW \"mv_a\""
    ));
    // スキーマだけの書き出しには出ない。
    assert!(!dump(&src, &scope)
        .expect("schema dump")
        .iter()
        .any(|(_, s)| s.starts_with("REFRESH")));

    let dst = open_core(&p2);
    replay(&dst, "tenant-a", &first);
    assert_eq!(first, logical(&dst, &scope), "re-dump must match");
    let read = |core: &EngineCore, sql: &str| match run(core, "tenant-a", sql) {
        Ok(SqlOutcome::Query(r)) => Ok(r.rows.len()),
        Ok(other) => panic!("unexpected {other:?}"),
        Err(e) => Err(e.wire_code()),
    };
    // データは流していないので、再計算は空の基表を実体化する（未実体化の 55000 ではなく 0 行）。
    // 値の往復は logical_dump_roundtrip が確かめる。
    assert_eq!(read(&src, "SELECT a FROM mv_a"), Ok(2));
    assert_eq!(read(&dst, "SELECT a FROM mv_a"), Ok(0));
    assert_eq!(read(&dst, "SELECT a FROM mv_empty"), Err("55000"));
    assert_eq!(read(&src, "SELECT a FROM mv_empty"), Err("55000"));
}

/// SCHEMA 配下の matview（Issue #3287）は `CREATE MATERIALIZED VIEW s.mv` として往復し、実体を持つものは
/// 末尾で `REFRESH` される。復元先で内部キーが振り直されても再ダンプが一致し、public の同名とも混ざらない。
#[test]
fn schema_scoped_materialized_views_round_trip() {
    let p1 = unique_db_path("dump-scoped-matview-src");
    let _g1 = CleanupGuard(p1.clone());
    let p2 = unique_db_path("dump-scoped-matview-dst");
    let _g2 = CleanupGuard(p2.clone());
    let src = open_core(&p1);
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.base (a INTEGER PRIMARY KEY, b TEXT)",
        "INSERT INTO app.base (a, b) VALUES (1, 'x'), (2, 'y')",
        "CREATE MATERIALIZED VIEW app.mv_z (x, y) AS SELECT a, b FROM app.base",
        "CREATE MATERIALIZED VIEW app.mv_a AS SELECT x FROM app.mv_z",
        "CREATE MATERIALIZED VIEW app.mv_empty AS SELECT a FROM app.base WITH NO DATA",
        "CREATE UNIQUE INDEX mv_z_uq ON app.mv_z (x)",
        "CREATE TABLE pub_base (a INTEGER PRIMARY KEY)",
        "CREATE MATERIALIZED VIEW mv_z AS SELECT a FROM pub_base WITH NO DATA",
    ] {
        ok(&src, "tenant-a", sql);
    }
    let scope = SchemaDdlScope::shared_and_tenant("tenant-a");
    let first = logical(&src, &scope);
    let text: String = first
        .iter()
        .map(|(_, s)| s.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("CREATE MATERIALIZED VIEW app."), "{text}");
    assert!(!text.contains('#'), "{text}");
    assert!(text.contains("REFRESH MATERIALIZED VIEW app."), "{text}");
    let dst = open_core(&p2);
    replay(&dst, "tenant-a", &first);
    assert_eq!(first, logical(&dst, &scope), "re-dump must match");
    let read = |core: &EngineCore, sql: &str| match run(core, "tenant-a", sql) {
        Ok(SqlOutcome::Query(r)) => Ok(r.rows.len()),
        Ok(other) => panic!("unexpected {other:?}"),
        Err(e) => Err(e.wire_code()),
    };
    assert_eq!(read(&src, "SELECT x FROM app.mv_a LIMIT 10"), Ok(2));
    // データは流していないので、再計算は空の基表を実体化する。
    assert_eq!(read(&dst, "SELECT x FROM app.mv_a LIMIT 10"), Ok(0));
    assert_eq!(
        read(&dst, "SELECT a FROM app.mv_empty LIMIT 10"),
        Err("55000")
    );
    assert_eq!(read(&dst, "SELECT a FROM mv_z LIMIT 10"), Err("55000"));
}

/// 他テナントの REFRESH・実体は、自テナントのダンプの成否にも内容にも影響しない。
/// 共有の `populated` ではなく、自テナントの実体の有無で再計算を出すため（Issue #3097）。
#[test]
fn other_tenants_materialized_view_state_does_not_affect_the_dump() {
    let p1 = unique_db_path("dump-matview-tenants");
    let _g1 = CleanupGuard(p1.clone());
    let src = open_core(&p1);
    ok(
        &src,
        "tenant-a",
        "CREATE TABLE base (a INTEGER PRIMARY KEY)",
    );
    ok(&src, "tenant-a", "INSERT INTO base (a) VALUES (1)");
    ok(
        &src,
        "tenant-a",
        "CREATE MATERIALIZED VIEW mv AS SELECT a FROM base WITH NO DATA",
    );
    let scope_a = SchemaDdlScope::shared_and_tenant("tenant-a");
    let before = logical(&src, &scope_a);
    assert!(!before.iter().any(|(_, s)| s.starts_with("REFRESH")));
    // tenant-b が実体化する（共有の populated が変わる）。a のダンプは変わらない。
    ok(&src, "tenant-b", "REFRESH MATERIALIZED VIEW \"mv\"");
    assert_eq!(before, logical(&src, &scope_a));
    let b = logical(&src, &SchemaDdlScope::shared_and_tenant("tenant-b"));
    assert!(b
        .iter()
        .any(|(_, s)| s == "REFRESH MATERIALIZED VIEW \"mv\""));
    // 共有分だけの書き出し（テナント無し）は再計算を出さない。
    let shared = logical(&src, &SchemaDdlScope::shared_only());
    assert!(!shared.iter().any(|(_, s)| s.starts_with("REFRESH")));
    // a 自身が実体化すると出る。
    ok(&src, "tenant-a", "REFRESH MATERIALIZED VIEW \"mv\"");
    let after = logical(&src, &scope_a);
    assert!(after
        .iter()
        .any(|(_, s)| s == "REFRESH MATERIALIZED VIEW \"mv\""));
}

/// 実体を持つ matview が未実体化の matview に依存する状態は、復元先で `REFRESH` が
/// 55000 になる復元不能なダンプになるため、ダンプ全体を失敗させる（Issue #3097）。
#[test]
fn populated_materialized_view_over_unpopulated_one_fails_the_dump() {
    let p1 = unique_db_path("dump-matview-unpopulated-dep");
    let _g1 = CleanupGuard(p1.clone());
    let src = open_core(&p1);
    for sql in [
        "CREATE TABLE base (a INTEGER PRIMARY KEY)",
        "INSERT INTO base (a) VALUES (1)",
        "CREATE MATERIALIZED VIEW mv1 AS SELECT a FROM base",
        "CREATE MATERIALIZED VIEW mv2 AS SELECT a FROM mv1",
        "REFRESH MATERIALIZED VIEW mv1 WITH NO DATA",
    ] {
        ok(&src, "tenant-a", sql);
    }
    let err = src
        .export_logical_dump(
            &SchemaDdlScope::shared_and_tenant("tenant-a"),
            engine::catalog::ddl_export::TableDataFormat::Insert,
            |_| Ok::<(), std::convert::Infallible>(()),
        )
        .expect_err("unrestorable dump must fail");
    assert!(matches!(err, SchemaDdlError::Unsupported(_)), "{err:?}");
}

/// 基表への `ADD COLUMN` で `SELECT *` の出力列が保存済みの列とずれた matview は、復元すると列構成と
/// `REFRESH` のエラー契約が黙って変わるため、論理ダンプ全体を失敗させる（Issue #3097）。
#[test]
fn materialized_view_with_drifted_columns_fails_the_logical_dump() {
    let p1 = unique_db_path("dump-matview-drifted-columns");
    let _g1 = CleanupGuard(p1.clone());
    let src = open_core(&p1);
    for sql in [
        "CREATE TABLE base (a INTEGER PRIMARY KEY)",
        "INSERT INTO base (a) VALUES (1)",
        "CREATE MATERIALIZED VIEW mv AS SELECT * FROM base",
    ] {
        ok(&src, "tenant-a", sql);
    }
    let scope = SchemaDdlScope::shared_and_tenant("tenant-a");
    // ずれる前は出力できる。
    logical(&src, &scope);
    ok(&src, "tenant-a", "ALTER TABLE base ADD COLUMN b TEXT");
    let err = src
        .export_logical_dump(
            &scope,
            engine::catalog::ddl_export::TableDataFormat::Insert,
            |_| Ok::<(), std::convert::Infallible>(()),
        )
        .expect_err("drifted matview must fail the dump");
    assert!(
        matches!(&err, SchemaDdlError::Unsupported(u) if u.kind == "materialized view"),
        "{err:?}"
    );
}

/// 他テナントの SCHEMA 範囲のキーに壊れた matview 定義があっても、自テナントのダンプ（matview 上の
/// 索引を持つ場合を含む）は成功し、他テナントの値を読まない（Issue #3097）。
// 許可（clippy::disallowed_methods）: 外部から redb を直接開いて他テナントの壊れた定義を注入する
// 検査のため。変更ログの捕捉は engine 製品コードの書き込み点が対象で、この裏口は対象外。
#[allow(clippy::disallowed_methods)]
#[test]
fn corrupt_foreign_materialized_view_definition_does_not_fail_the_dump() {
    use redb::ReadableTable;
    const RAW_CATALOG_TABLE: redb::TableDefinition<&str, &[u8]> =
        redb::TableDefinition::new("catalog");
    const RAW_MATVIEWS_TABLE: redb::TableDefinition<&str, &[u8]> =
        redb::TableDefinition::new("materialized_views");
    let p1 = unique_db_path("dump-matview-foreign-corrupt");
    let _g1 = CleanupGuard(p1.clone());
    let foreign_key;
    {
        let src = open_core(&p1);
        for sql in [
            "CREATE TABLE base (a INTEGER PRIMARY KEY, b TEXT)",
            "CREATE MATERIALIZED VIEW mv AS SELECT a, b FROM base",
            "CREATE INDEX mv_b ON mv (b)",
        ] {
            ok(&src, "tenant-a", sql);
        }
        ok(&src, "tenant-b", "CREATE SCHEMA sb");
        ok(
            &src,
            "tenant-b",
            "CREATE TABLE sb.t (x INTEGER PRIMARY KEY)",
        );
        drop(src);
        let db = redb::Database::open(&p1).expect("reopen raw database");
        let txn = db.begin_write().expect("begin_write");
        {
            let cat = txn.open_table(RAW_CATALOG_TABLE).expect("catalog");
            // tenant-b の SCHEMA 配下の表のキー（`#<id>.t`）から、他テナントの SCHEMA 範囲のキーを作る。
            let table_key = cat
                .iter()
                .expect("iter")
                .map(|r| r.expect("row").0.value().to_string())
                .find(|k| k.starts_with('#'))
                .expect("schema-scoped key");
            foreign_key = format!("{}.broken_mv", table_key.split('.').next().expect("prefix"));
            drop(cat);
            let mut mv = txn.open_table(RAW_MATVIEWS_TABLE).expect("matviews");
            mv.insert(foreign_key.as_str(), [0xffu8, 0xfe, 0xfd].as_slice())
                .expect("insert corrupt");
        }
        txn.commit().expect("commit");
    }
    assert!(foreign_key.starts_with('#'));
    let src = open_core(&p1);
    let scope = SchemaDdlScope::shared_and_tenant("tenant-a");
    let stmts = logical(&src, &scope);
    assert!(stmts
        .iter()
        .any(|(_, s)| s.contains("CREATE INDEX \"mv_b\" ON \"mv\"")));
    assert!(!stmts.iter().any(|(_, s)| s.contains("broken_mv")));
    dump(&src, &scope).expect("schema-only dump");
}

/// 列構成のずれた matview は、スキーマだけの書き出し（dump CLI の `--schema-only`）も拒否する
/// （検査は論理ダンプだけの入口ではなく、書き出し経路に共通。Issue #3097）。
#[test]
fn materialized_view_with_drifted_columns_fails_the_schema_only_dump() {
    let p1 = unique_db_path("dump-matview-drifted-schema-only");
    let _g1 = CleanupGuard(p1.clone());
    let src = open_core(&p1);
    for sql in [
        "CREATE TABLE base (a INTEGER PRIMARY KEY)",
        "CREATE MATERIALIZED VIEW mv AS SELECT * FROM base",
    ] {
        ok(&src, "tenant-a", sql);
    }
    let scope = SchemaDdlScope::shared_and_tenant("tenant-a");
    dump(&src, &scope).expect("undrifted schema dump");
    ok(&src, "tenant-a", "ALTER TABLE base ADD COLUMN b TEXT");
    let err = dump(&src, &scope).expect_err("drifted matview must fail the schema dump");
    assert!(
        matches!(&err, SchemaDdlError::Unsupported(u) if u.kind == "materialized view"),
        "{err:?}"
    );
}

/// SQL 層を持たない `Storage` の公開入口は、列構成を確かめられないため、範囲内に matview が
/// あれば（ずれの有無に関わらず）書き出しを拒否する。検査つきの `EngineCore` を使う
/// （fail-closed。Issue #3097）。
#[test]
fn storage_level_exports_reject_materialized_views_they_cannot_verify() {
    let p1 = unique_db_path("dump-matview-storage-level");
    let _g1 = CleanupGuard(p1.clone());
    {
        let src = open_core(&p1);
        for sql in [
            "CREATE TABLE base (a INTEGER PRIMARY KEY)",
            "CREATE MATERIALIZED VIEW mv AS SELECT * FROM base",
            "ALTER TABLE base ADD COLUMN b TEXT",
        ] {
            ok(&src, "tenant-a", sql);
        }
    }
    let storage = Storage::open(&p1).expect("reopen storage");
    let scope = SchemaDdlScope::shared_and_tenant("tenant-a");
    let err = storage
        .export_schema_ddl(&scope, |_| Ok::<(), std::convert::Infallible>(()))
        .expect_err("storage-level schema export must refuse");
    assert!(
        matches!(&err, SchemaDdlError::Unsupported(u) if u.kind == "materialized view"),
        "{err:?}"
    );
    let err = storage
        .export_logical_dump(
            &scope,
            engine::catalog::ddl_export::TableDataFormat::Insert,
            |_| Ok::<(), std::convert::Infallible>(()),
        )
        .expect_err("storage-level logical dump must refuse");
    assert!(
        matches!(&err, SchemaDdlError::Unsupported(u) if u.kind == "materialized view"),
        "{err:?}"
    );
}

#[test]
fn output_order_does_not_depend_on_internal_schema_ids() {
    // SCHEMA を名前の逆順に作ると内部 ID が名前順と逆になる。復元先では名前順に ID が付き直されるため、
    // 出力順を内部キーの順で決めると 2 回目のダンプと食い違う。
    let dump = assert_round_trip(
        "order",
        "tenant-a",
        &[
            "CREATE SCHEMA zz",
            "CREATE SCHEMA aa",
            "CREATE TABLE zz.t (a INTEGER PRIMARY KEY, b TEXT)",
            "CREATE TABLE aa.t (a INTEGER PRIMARY KEY, b TEXT)",
            "CREATE TABLE plain_t (a INTEGER PRIMARY KEY, b TEXT)",
            "CREATE VIEW zz.v AS SELECT b FROM zz.t",
            "CREATE VIEW aa.v AS SELECT b FROM aa.t",
            "CREATE INDEX ix ON zz.t (b)",
            "CREATE INDEX ix ON aa.t (b)",
            "CREATE FUNCTION zz.f(x INTEGER) RETURNS INTEGER LANGUAGE sql AS $q$ SELECT x $q$",
            "CREATE FUNCTION aa.f(x INTEGER) RETURNS INTEGER LANGUAGE sql AS $q$ SELECT x $q$",
            "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $q$ BEGIN RETURN NEW; END $q$",
            "CREATE TRIGGER tg AFTER INSERT ON zz.t FOR EACH ROW EXECUTE FUNCTION trg()",
            "CREATE TRIGGER tg AFTER INSERT ON aa.t FOR EACH ROW EXECUTE FUNCTION trg()",
            "CREATE POLICY pp ON zz.t USING (a > 0)",
            "CREATE POLICY pp ON aa.t USING (a > 0)",
            "ALTER TABLE zz.t ENABLE ROW LEVEL SECURITY",
            "ALTER TABLE aa.t ENABLE ROW LEVEL SECURITY",
        ],
    );
    let tables: Vec<&str> = dump
        .iter()
        .filter(|(_, s)| s.starts_with("CREATE TABLE"))
        .map(|(_, s)| s.as_str())
        .collect();
    // 共有の表が先、SCHEMA 配下は SCHEMA 名の昇順。
    assert!(tables[0].starts_with("CREATE TABLE \"plain_t\""));
    assert!(tables[1].starts_with("CREATE TABLE aa.t"));
    assert!(tables[2].starts_with("CREATE TABLE zz.t"));
}

#[test]
fn instead_of_triggers_on_views_survive_the_round_trip() {
    // ビューへの INSTEAD OF トリガ（TABLE-45・Issue #3193）は、ビューの CREATE（PreData）の後に
    // PostData で書き出され、復元先でも同じ定義になる。
    let dump = assert_round_trip(
        "instead-of",
        "tenant-a",
        &[
            "CREATE SCHEMA zz",
            "CREATE TABLE zz.t (a INTEGER, b TEXT)",
            "CREATE VIEW zz.v AS SELECT a, b FROM zz.t LIMIT 10",
            "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $q$ BEGIN RETURN NEW; END $q$",
            "CREATE TRIGGER tg_i INSTEAD OF INSERT OR DELETE ON zz.v FOR EACH ROW EXECUTE FUNCTION trg('x')",
        ],
    );
    let (section, sql) = dump
        .iter()
        .find(|(_, s)| s.contains("INSTEAD OF"))
        .expect("INSTEAD OF trigger must be dumped");
    assert_eq!(*section, DdlSection::PostData);
    assert!(sql.contains("ON zz.v FOR EACH ROW"), "{sql}");
    let view_pos = dump
        .iter()
        .position(|(_, s)| s.starts_with("CREATE VIEW zz.v"))
        .expect("view dumped");
    let trigger_pos = dump
        .iter()
        .position(|(_, s)| s.contains("INSTEAD OF"))
        .expect("trigger dumped");
    assert!(view_pos < trigger_pos);
}

#[test]
fn role_password_verifier_survives_the_round_trip_unchanged() {
    // 復元側の CREATE ROLE ... PASSWORD は、事前ハッシュ済みの検証子をそのまま保存し、平文として
    // 再ハッシュしない（再ハッシュすると salt が変わり、元のパスワードで認証できなくなる）。
    let verifier = |core: &EngineCore| {
        let ident = EngineCore::login_identifier("tenant-a", "app").expect("identifier");
        core.resolve_login_role(&ident)
            .expect("lookup")
            .map(|c| c.scram_verifier.clone())
            .expect("role exists")
    };
    let p1 = unique_db_path("dump-verifier-src");
    let _g1 = CleanupGuard(p1.clone());
    let p2 = unique_db_path("dump-verifier-dst");
    let _g2 = CleanupGuard(p2.clone());
    let src = open_core(&p1);
    ok(
        &src,
        "tenant-a",
        "CREATE ROLE app LOGIN PASSWORD 'plain-secret'",
    );
    let stmts = dump(&src, &SchemaDdlScope::tenant_only("tenant-a")).expect("dump");
    let text: String = stmts.iter().map(|(_, s)| s.as_str()).collect();
    assert!(text.contains("SCRAM-SHA-256$") && !text.contains("plain-secret"));
    let dst = open_core(&p2);
    replay(&dst, "tenant-a", &stmts);
    assert_eq!(verifier(&src), verifier(&dst));
}

#[test]
fn views_are_ordered_by_every_relation_their_body_reads() {
    // 名前順と依存順が逆になるよう、依存先を後ろの名前にする。集合演算の後続の枝で別の VIEW を読む
    // VIEW は、`base_relation`（先頭の枝）だけを見る並べ方では依存先より先に出てしまう。
    // （この SQL 表層は JOIN・部分問い合わせ・CTE の本文で別の VIEW を読む VIEW を作らせない。
    // それらの参照も同じ `view_body_relations` が集めるため、並べ方は同じ導出に従う。）
    let dump = assert_round_trip(
        "view-order",
        "tenant-a",
        &[
            "CREATE TABLE docs (id BIGINT PRIMARY KEY, x TEXT)",
            "CREATE TABLE notes (id BIGINT PRIMARY KEY, y TEXT)",
            "CREATE VIEW z_base AS SELECT id FROM docs",
            "CREATE VIEW z_base2 AS SELECT id FROM notes",
            "CREATE VIEW a_union AS SELECT id FROM docs UNION ALL SELECT id FROM z_base",
            "CREATE VIEW b_inter AS SELECT id FROM docs INTERSECT SELECT id FROM z_base2",
            "CREATE VIEW c_except AS SELECT id FROM docs EXCEPT SELECT id FROM z_base2",
            "CREATE VIEW d_two AS SELECT id FROM docs UNION SELECT id FROM z_base \
             UNION SELECT id FROM z_base2",
        ],
    );
    let pos = |name: &str| {
        dump.iter()
            .position(|(_, s)| s.starts_with(&format!("CREATE VIEW \"{name}\"")))
            .unwrap_or_else(|| panic!("{name} missing"))
    };
    assert!(pos("z_base") < pos("a_union"));
    assert!(pos("z_base2") < pos("b_inter"));
    assert!(pos("z_base2") < pos("c_except"));
    assert!(pos("z_base") < pos("d_two") && pos("z_base2") < pos("d_two"));
}
