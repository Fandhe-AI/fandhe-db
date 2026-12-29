//! JOIN の選択リストの `<列> = <定数>`（SQL-67・TABLE-35 のポインタ。親 #3562）。
//!
//! 検証する契約: pgjdbc の `TypeInfoCache` の形が通る／真になる行は `WHERE` の同じ等値と一致する／
//! 受理しない形は従来の応答のまま／読む表すべての権限が要り、他テナントの有無で応答が変わらない。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;

use crate::sql3748_common::{auto, base_world, ctx, session_for, tx_as, tx_ok, verdict, wire_ext};

fn run(core: &EngineCore, s: &mut SessionState, sql: &str) -> String {
    verdict(&core.execute_sql_in_session(&ctx("alice"), s, sql))
}

/// カタログの表の代わりに利用者の表を置いた世界。
fn world(label: &str, with_others: bool) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = base_world(label, with_others);
    for q in [
        "CREATE TABLE pns (id BIGINT PRIMARY KEY, oid BIGINT, nspname TEXT)",
        "INSERT INTO pns (id, oid, nspname) VALUES (1, 11, 'public'), (2, 12, 's0')",
        "CREATE TABLE pty (id BIGINT PRIMARY KEY, oid BIGINT, typname TEXT, typtype TEXT, \
         typinput TEXT, typnamespace BIGINT)",
        "INSERT INTO pty (id, oid, typname, typtype, typinput, typnamespace) VALUES \
         (1, 100, 'a', 'b', 'array_in', 11), (2, 101, 'a', 'b', NULL, 12), \
         (3, 102, 'c', 'b', 'x', 99)",
        "CREATE TABLE v (id BIGINT PRIMARY KEY, sm SMALLINT, n INTEGER, big BIGINT, c CHAR(3), \
         vc VARCHAR(10), s TEXT, f BOOLEAN, emb VECTOR(2), arr TEXT[])",
        "INSERT INTO v (id, sm, n, big, c, vc, s, f, emb, arr) VALUES \
         (1, 1, -5, 7, 'a', 'a', 'a', true, '[1,0]', ARRAY['a']), \
         (2, 2, 7, 8, 'ab', 'b', NULL, false, '[0,1]', ARRAY['b'])",
    ] {
        auto(&core, "alice", q);
    }
    (core, g)
}

const SP: &str = "(select ns.oid as nspoid, ns.nspname, r.r \
    from pns as ns \
    join ( select s.r, (ARRAY['public','s0'])[s.r] as nspname \
             from generate_series(1, array_upper(ARRAY['public','s0'], 1)) as s(r) ) as r \
   using ( nspname ) \
 ) as sp";

/// pgjdbc REL42.7.8 の `getSQLTypeQuery`・`getOidStatementSimple` の形（カタログの表と
/// `current_schemas(false)` を置き換え、`regproc` の比較は文字列の比較にする）。
fn pgjdbc(head: &str, tail: &str) -> String {
    format!("{head}  FROM pty  LEFT JOIN {SP}    ON sp.nspoid = typnamespace {tail}")
}

const SQL_TYPE_HEAD: &str =
    "SELECT typinput='array_in'::text as is_array, typtype, typname, pty.oid ";

#[test]
fn pgjdbc_type_info_shapes_return_pg_rows() {
    let (core, _g) = world("sql4532-eq-pgjdbc", false);
    let mut s = session_for("alice");
    let mut t = core.new_session_transaction();
    let row = |b: &str, name: &str, oid: i64| {
        format!("[{b}, Text(\"b\"), Text(\"{name}\"), SignedInteger({oid})]")
    };
    let all = format!(
        "rows [{}, {}, {}]",
        row("Bool(true)", "a", 100),
        row("Null", "a", 101),
        row("Bool(false)", "c", 102)
    );
    for (sql, expected) in [
        (
            pgjdbc(SQL_TYPE_HEAD, " ORDER BY sp.r, pty.oid DESC ;"),
            all.clone(),
        ),
        (
            pgjdbc(
                SQL_TYPE_HEAD,
                " WHERE typname = 'a'  ORDER BY sp.r, pty.oid DESC ;",
            ),
            format!(
                "rows [{}, {}]",
                row("Bool(true)", "a", 100),
                row("Null", "a", 101)
            ),
        ),
        (
            pgjdbc(
                "SELECT pty.oid, typname ",
                " WHERE typname = 'a'  ORDER BY sp.r, pty.oid DESC LIMIT 1;",
            ),
            "rows [[SignedInteger(100), Text(\"a\")]]".to_string(),
        ),
    ] {
        assert_eq!(run(&core, &mut s, &sql), expected, "{sql}");
        assert_eq!(
            verdict(&wire_ext(&core, "alice", &mut s, &mut t, &sql)),
            expected,
            "{sql}"
        );
    }
}

/// `?` の位置（外側の `WHERE` の `<列> = $n`）は、型の宣言の有無によらずリテラル形と同じ応答になる。
#[test]
fn pgjdbc_shapes_bind_parameters_like_literals() {
    use engine::sql::params::DeclaredParamType;
    let (core, _g) = world("sql4532-eq-params", false);
    let mut s = session_for("alice");
    for (column, value, literal, declared) in [
        ("typname", "a", "'a'", None),
        ("typname", "a", "'a'", Some(DeclaredParamType::Text)),
        ("typname", "a", "'a'", Some(DeclaredParamType::Varchar)),
        ("pty.oid", "100", "100", None),
        ("pty.oid", "100", "100", Some(DeclaredParamType::Int8)),
    ] {
        let sql = pgjdbc(
            SQL_TYPE_HEAD,
            &format!(" WHERE {column} = $1  ORDER BY sp.r, pty.oid DESC ;"),
        );
        let literal_sql = sql.replace("$1", literal);
        let expected = run(&core, &mut s, &literal_sql);
        assert!(expected.starts_with("rows"), "{literal_sql}: {expected}");
        let mut t = core.new_session_transaction();
        let declared: Vec<Option<DeclaredParamType>> = declared.into_iter().map(Some).collect();
        let prepared = std::sync::Arc::new(
            core.parse_sql_prepared_with_declared_in_txn(&s, &t, &sql, &declared)
                .expect("parse"),
        );
        core.describe_prepared_in_txn(&s, &t, &prepared)
            .expect("describe");
        let refreshed = core
            .refresh_prepared_in_txn(&s, &t, &prepared)
            .expect("refresh");
        let parsed = core
            .bind_refreshed_in_txn(&s, &t, &refreshed, &[Some(value.as_bytes().to_vec())])
            .expect("bind");
        let out = core.execute_prepared_in_txn(&ctx("alice"), &mut s, &mut t, &refreshed, &parsed);
        assert_eq!(verdict(&out), expected, "{sql}");
    }
}

fn join_v(items: &str) -> String {
    format!("SELECT {items} FROM v a JOIN v b ON a.id = b.id")
}

/// 各定数の形の真偽は、行の順（`a.id`）で固定する。
#[test]
fn equality_values_follow_pg() {
    let (core, _g) = world("sql4532-eq-values", false);
    let mut s = session_for("alice");
    let mut t = core.new_session_transaction();
    for (item, first, second) in [
        ("a.s = 'a'", "Bool(true)", "Null"),
        ("a.s = 'a'::varchar", "Bool(true)", "Null"),
        ("a.vc = 'ax'::varchar(1)", "Bool(true)", "Bool(false)"),
        ("a.c = 'a'", "Bool(true)", "Bool(false)"),
        ("a.c = 'a  '", "Bool(true)", "Bool(false)"),
        ("a.c = 'a'::text", "Bool(true)", "Bool(false)"),
        ("a.c = 'a '::text", "Bool(false)", "Bool(false)"),
        ("a.sm = 1", "Bool(true)", "Bool(false)"),
        ("a.sm = 100000", "Bool(false)", "Bool(false)"),
        ("a.n = -5", "Bool(true)", "Bool(false)"),
        ("a.n = '-5'", "Bool(true)", "Bool(false)"),
        ("a.n = 7::smallint", "Bool(false)", "Bool(true)"),
        ("a.big = 7::bigint", "Bool(true)", "Bool(false)"),
        ("a.id = 2", "Bool(false)", "Bool(true)"),
    ] {
        let sql = format!("{} ORDER BY a.id", join_v(item));
        let expected = format!("rows [[{first}], [{second}]]");
        assert_eq!(run(&core, &mut s, &sql), expected, "{sql}");
        assert_eq!(
            verdict(&wire_ext(&core, "alice", &mut s, &mut t, &sql)),
            expected,
            "{sql}"
        );
    }
}

/// 列名と型（Describe と Execute で同じ）。
#[test]
fn column_names_and_types_match_between_describe_and_execute() {
    let (core, _g) = world("sql4532-eq-meta", false);
    let mut s = session_for("alice");
    let sql = join_v("a.s, a.s = 'a', b.s = 'a' AS e, a.id AS i");
    let t = core.new_session_transaction();
    let prepared = core.parse_sql_prepared(&sql).expect("parse");
    let described = core
        .describe_prepared_in_txn(&s, &t, &prepared)
        .expect("describe")
        .expect("row description");
    let engine::sql::SqlOutcome::Query(result) = core
        .execute_sql_in_session(&ctx("alice"), &mut s, &sql)
        .expect("execute")
    else {
        panic!("rows expected");
    };
    assert_eq!(format!("{:?}", described), format!("{:?}", result.columns));
    let shown = format!("{:?}", result.columns);
    for part in ["\"s\"", "\"?column?\"", "\"e\"", "\"i\"", "Boolean"] {
        assert!(shown.contains(part), "{part}: {shown}");
    }
}

/// 型の合わない組と、`BIGINT` の正確に扱えない値は誤った真偽を返さず拒否する。
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn mismatched_types_and_inexact_integers_are_errors() {
    let (core, _g) = world("sql4532-eq-types", false);
    auto(
        &core,
        "alice",
        "CREATE TABLE w (id BIGINT PRIMARY KEY, big BIGINT)",
    );
    auto(
        &core,
        "alice",
        "INSERT INTO w (id, big) VALUES (1, 9007199254740993)",
    );
    let mut s = session_for("alice");
    let mut t = core.new_session_transaction();
    for (sql, code) in [
        (join_v("a.s = 1"), "42883"),
        (join_v("a.n = '1'::text"), "42883"),
        (join_v("a.n = 'abc'"), "22P02"),
        (
            "SELECT a.big = 9007199254740992 FROM w a JOIN w b ON a.id = b.id".to_string(),
            "22003",
        ),
        (join_v("a.big = 9007199254740993"), "22003"),
        (join_v("a.f = 'true'"), "0A000"),
        (join_v("a.c = 'a '::varchar"), "0A000"),
        (join_v("a.emb = 'x'"), "0A000"),
        (join_v("a.arr = 'x'"), "0A000"),
    ] {
        let out = run(&core, &mut s, &sql);
        assert!(out.starts_with(&format!("{code}|")), "{sql}: {out}");
        assert!(!out.contains('\u{1}'), "{sql}: {out}");
        assert_eq!(
            verdict(&wire_ext(&core, "alice", &mut s, &mut t, &sql)),
            out,
            "{sql}"
        );
    }
}

#[test]
fn outer_joins_ordering_and_slicing() {
    let (core, _g) = world("sql4532-eq-order", false);
    let mut s = session_for("alice");
    let mut q = |sql: &str| run(&core, &mut s, sql);
    // `LEFT JOIN` の NULL 補完は NULL。
    assert_eq!(
        q(
            "SELECT b.nspname = 'public', a.oid FROM pty a LEFT JOIN pns b \
           ON a.typnamespace = b.oid ORDER BY a.oid"
        ),
        "rows [[Bool(true), SignedInteger(100)], [Bool(false), SignedInteger(101)], \
         [Null, SignedInteger(102)]]"
    );
    assert_eq!(
        q(
            "SELECT a.oid, a.typname = 'a' AS e, a.oid FROM pty a JOIN pty b USING (id) \
           ORDER BY 3 DESC LIMIT 1 OFFSET 1"
        ),
        "rows [[SignedInteger(101), Bool(true), SignedInteger(101)]]"
    );
    // 選択していない列での並べ替えと、`USING` の統合列。
    assert_eq!(
        q("SELECT id = 1 FROM pty a JOIN pty b USING (id) ORDER BY a.typname, b.oid DESC"),
        "rows [[Bool(false)], [Bool(true)], [Bool(false)]]"
    );
    assert_eq!(
        q("SELECT a.typname = 'a' FROM pty a JOIN pty b ON a.id = b.id WHERE a.oid = 999"),
        "rows []"
    );
    // 同名の列を持つ 2 表の非修飾の列は曖昧。
    assert!(q("SELECT typname = 'a' FROM pty a JOIN pty b ON a.id = b.id").starts_with("42702|"));
}

/// 受理しない形は従来の応答のまま。
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn other_select_list_forms_stay_rejected() {
    let (core, _g) = world("sql4532-eq-rejected", false);
    let mut s = session_for("alice");
    let j = "FROM v a JOIN v b ON a.id = b.id";
    for (sql, code) in [
        (join_v("a.s <> 'a'"), "42601"),
        (join_v("a.n < 1"), "42601"),
        (join_v("'a' = a.s"), "42601"),
        (join_v("a.s = b.s"), "42601"),
        (join_v("a.n = 1 + 1"), "42601"),
        (join_v("a.n = abs(1)"), "42601"),
        (join_v("a.n = 1 AND a.sm = 1"), "42601"),
        (join_v("a.n = 1.5"), "42601"),
        (join_v("a.s = 'a'::char(2)"), "42601"),
        (join_v("a.s = 'a'::oid"), "42601"),
        (join_v("*, a.s = 'a'"), "42601"),
        (join_v("DISTINCT a.s = 'a'"), "42601"),
        (join_v("count(*), a.s = 'a'"), "42601"),
        (join_v("current_schema(), a.s = 'a'"), "42601"),
        (join_v("a.s = 'a', row_number() OVER ()"), "42601"),
        (format!("SELECT a.s = 'a' {j} GROUP BY a.s"), "42601"),
        (format!("SELECT a.s = 'a' {j} HAVING count(*) > 0"), "42601"),
        (format!("SELECT a.s = 'a' {j} HAVING a.s = 'a'"), "42601"),
        (format!("SELECT a.s = 'a' {j} HAVING s = 'a'"), "42601"),
        (format!("SELECT a.s = 'a' {j} HAVING 1 = 1"), "42601"),
        (format!("SELECT a.s = 'a' AS e {j} ORDER BY e"), "42601"),
        (format!("SELECT a.s = 'a' {j} ORDER BY 1"), "42601"),
        // 別名が実在の列名でも、入力の列での並べ替えにはしない。
        (format!("SELECT a.s = 'a' AS s {j} ORDER BY s"), "42601"),
        (format!("SELECT a.s = 'a' AS s {j} ORDER BY \"s\""), "42601"),
        (
            format!("SELECT a.s = 'a' {j} UNION SELECT a.s = 'a' {j}"),
            "42601",
        ),
        (format!("SELECT a.s = 'a' {j} FOR UPDATE"), "0A000"),
        (
            "SELECT a.s = 'a' FROM v a JOIN LATERAL (SELECT x.id FROM v x) AS l ON true"
                .to_string(),
            "42601",
        ),
        ("SELECT s = 'a' FROM v".to_string(), "42601"),
        (format!("EXPLAIN SELECT a.s = 'a' {j}"), "42601"),
        (format!("CREATE VIEW vw AS SELECT a.s = 'a' {j}"), "42601"),
        (format!("CREATE TABLE ct AS SELECT a.s = 'a' {j}"), "42601"),
        (
            format!("DECLARE c CURSOR FOR SELECT a.s = 'a' {j}"),
            "42601",
        ),
        (format!("INSERT INTO t SELECT a.id, a.s = 'a' {j}"), "42601"),
        (
            format!("WITH w AS (SELECT id FROM t) SELECT a.s = 'a' {j}"),
            "42601",
        ),
        (
            format!("SELECT * FROM (SELECT a.s = 'a' {j}) AS d"),
            "42601",
        ),
    ] {
        let out = run(&core, &mut s, &sql);
        assert!(out.starts_with(&format!("{code}|")), "{sql}: {out}");
    }
}

/// `::regproc` との比較と `$n` は受理していない。
// tracked: #4532
#[test]
fn regproc_and_select_list_parameters_stay_unsupported() {
    let (core, _g) = world("sql4532-eq-regproc", false);
    for sql in [
        join_v("a.s = 'pg_catalog.array_in'::regproc"),
        join_v("a.s = $1"),
    ] {
        let err = core
            .parse_sql_prepared(&sql)
            .map(|_| ())
            .expect_err("rejected");
        assert_eq!(err.wire_code(), "42601", "{sql}");
    }
}

/// 照合順序が非バイト列順の列を持つ表は、比較を持つ射影でも固定の `0A000`（派生表の内側も同じ）。
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn collated_tables_are_rejected() {
    let (core, _g) = world("sql4532-eq-collate", false);
    auto(
        &core,
        "alice",
        "CREATE TABLE col (id BIGINT PRIMARY KEY, v TEXT COLLATE \"und-x-icu\")",
    );
    let mut s = session_for("alice");
    for sql in [
        "SELECT a.v = 'x' FROM col a JOIN col b ON a.id = b.id",
        "SELECT a.s = 'x' FROM v a JOIN col b ON a.id = b.id",
        "SELECT a.s = 'x' FROM v a JOIN (SELECT x.id FROM col x JOIN v y ON x.id = y.id) AS d \
         ON a.id = d.id",
    ] {
        let out = run(&core, &mut s, sql);
        assert!(out.starts_with("0A000|"), "{sql}: {out}");
    }
}

/// 結果行数と項目数の上限は、式の無い同じ JOIN と同じ。
#[test]
fn limits_apply_like_the_plain_join() {
    let (core, _g) = world("sql4532-eq-limits", false);
    let mut s = session_for("alice");
    let many = vec!["a.s = 'a'"; 4097].join(", ");
    assert!(run(&core, &mut s, &join_v(&many)).starts_with("54000|"));
    let core = core.with_result_limits(engine::result_limits::ResultLimits::new(1));
    for items in ["a.s", "a.s = 'a'"] {
        let out = run(&core, &mut s, &join_v(items));
        assert!(out.starts_with("54000|"), "{items}: {out}");
    }
}

/// DDL を積んだ Tx での可否は、式の無い同じ JOIN と同じ。
#[test]
fn transaction_with_ddl_follows_the_plain_join() {
    let (core, _g) = world("sql4532-eq-txn", false);
    let mut s = session_for("alice");
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "CREATE SCHEMA s1");
    for sql in [
        join_v("a.s = 'a'"),
        pgjdbc(SQL_TYPE_HEAD, " ORDER BY sp.r, pty.oid DESC "),
    ] {
        let out = verdict(&tx_as(&core, "alice", &mut s, &mut t, &sql));
        assert!(out.starts_with("rows"), "{sql}: {out}");
        let ext = verdict(&wire_ext(&core, "alice", &mut s, &mut t, &sql));
        assert_eq!(ext, out, "{sql}");
    }
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
}

/// 式だけが読む表と、派生表の内側の表の `SELECT` 権限も要る。
#[test]
fn every_table_read_needs_select_privilege() {
    let (core, _g) = world("sql4532-eq-acl", false);
    let mut operator = session_for("alice");
    operator.allow_ddl();
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        let out = run(&core, &mut operator, sql);
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    let mut owner = SessionState::default();
    assert!(owner.bind_resolution_tenant("alice"));
    owner.bind_role_ids(1, 1);
    owner.allow_ddl();
    let out = run(&core, &mut owner, "GRANT SELECT ON v TO rb");
    assert!(!out.contains('|'), "{out}");
    let mut acl = SessionState::default();
    assert!(acl.bind_resolution_tenant("alice"));
    acl.bind_role_ids(2, 2);
    assert!(run(&core, &mut acl, &join_v("a.s = 'a'")).starts_with("rows"));
    for sql in [
        "SELECT b.s = 'a' FROM v a JOIN pty b ON a.id = b.id".to_string(),
        "SELECT a.s = 'a' FROM v a JOIN (SELECT x.id FROM v x JOIN pty y ON x.id = y.id) AS d \
         ON a.id = d.id"
            .to_string(),
    ] {
        let mut t = core.new_session_transaction();
        let out = run(&core, &mut acl, &sql);
        assert!(out.starts_with("42501|"), "{sql}: {out}");
        let ext = verdict(&wire_ext(&core, "alice", &mut acl, &mut t, &sql));
        assert!(ext.starts_with("42501|"), "{sql}: {ext}");
    }
}

/// 他テナントの行の有無で応答が変わらない。
#[test]
fn other_tenants_do_not_change_the_answer() {
    let observe = |core: &EngineCore| {
        let mut s = session_for("alice");
        [
            "SELECT a.body = 'a' FROM t a JOIN t b ON a.id = b.id".to_string(),
            "SELECT a.body = 'bob' FROM t a LEFT JOIN t b USING (id)".to_string(),
        ]
        .iter()
        .map(|q| run(core, &mut s, q))
        .collect::<Vec<_>>()
    };
    let (alone, _g1) = base_world("sql4532-eq-alone", false);
    let (shared, _g2) = base_world("sql4532-eq-shared", true);
    let seen = observe(&shared);
    assert!(seen.iter().all(|r| r.starts_with("rows")), "{seen:?}");
    assert_eq!(seen, observe(&alone));
}

/// 一時表の JOIN の式の項目は受理していない。
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn temporary_tables_stay_unsupported() {
    let (core, _g) = world("sql4532-eq-temp", false);
    let mut s = session_for("alice");
    for q in [
        "CREATE TEMP TABLE ta (id BIGINT PRIMARY KEY, s TEXT)",
        "CREATE TEMP TABLE tb (id BIGINT PRIMARY KEY, s TEXT)",
    ] {
        let out = run(&core, &mut s, q);
        assert!(!out.contains('|'), "{q}: {out}");
    }
    let out = run(
        &core,
        &mut s,
        "SELECT a.s = 'a' FROM ta a JOIN tb b ON a.id = b.id",
    );
    assert!(out.starts_with("0A000|"), "{out}");
}

// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn signed_and_oversized_constants_never_match_wrongly() {
    let (core, _g) = world("sql4532-eq-signed", false);
    auto(
        &core,
        "alice",
        "CREATE TABLE w (id BIGINT PRIMARY KEY, big BIGINT)",
    );
    auto(
        &core,
        "alice",
        "INSERT INTO w (id, big) VALUES (1, 9007199254740992)",
    );
    let mut s = session_for("alice");
    let j = "FROM w a JOIN w b ON a.id = b.id";
    for item in [
        "a.big = 9007199254740993::bigint",
        "a.big = '9007199254740993'::bigint",
        "a.big = '9007199254740993'",
        "a.big = 9007199254740993",
    ] {
        let out = run(&core, &mut s, &format!("SELECT {item} {j}"));
        assert!(out.starts_with("22003|"), "{item}: {out}");
    }
    // PostgreSQL は符号より先に `::` を結合するため、符号付きの定数の型変換は受理しない。
    for item in [
        "a.s = -5::text",
        "a.sm = -32768::smallint",
        "a.n = -5::integer",
    ] {
        let out = run(&core, &mut s, &join_v(item));
        assert!(out.starts_with("42601|"), "{item}: {out}");
    }
}

/// 派生表を先頭にした FROM、`current_schema()` の条件との併用。`a.*` との併用は受理しない。
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn derived_first_and_schema_function_where() {
    let (core, _g) = world("sql4532-eq-first", false);
    let mut s = session_for("alice");
    assert_eq!(
        run(
            &core,
            &mut s,
            "SELECT d.x = 'a' FROM (SELECT p.typname AS x, p.id AS i FROM pty p \
             JOIN pns n ON p.typnamespace = n.oid) AS d JOIN v ON v.id = d.i ORDER BY v.id"
        ),
        "rows [[Bool(true)], [Bool(true)]]"
    );
    assert_eq!(
        run(
            &core,
            &mut s,
            "SELECT a.typname = 'a' FROM pty a JOIN pns n ON a.typnamespace = n.oid \
             WHERE n.nspname = current_schema()"
        ),
        "rows [[Bool(true)]]"
    );
    assert!(run(&core, &mut s, &join_v("a.*, a.s = 'a'")).starts_with("42601|"));
}
