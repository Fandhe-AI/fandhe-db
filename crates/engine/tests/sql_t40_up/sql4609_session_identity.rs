//! 裸の `current_user`・`session_user`・`user`・`current_role`・`current_catalog`（SQL-39 のポインタ。
//! Issue #4609）。
//!
//! 検証する契約: 表を読む文と式の内側で実行中のセッションの値になる／裸の語は同名の列の値を返さない／
//! `SET ROLE`・改名・削除に追随する／定義の文脈と値を固定できない文は拒否して副作用を残さない。

use engine::core::EngineCore;
use engine::sql::exec::ColumnMeta;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;

use crate::legacy_table;
use crate::sql3748_common::{ctx, new_core, session_for, tx_as, tx_ok, verdict, wire_ext};
use legacy_table::LegacyExec as _;

fn run(core: &EngineCore, s: &mut SessionState, sql: &str) -> String {
    verdict(&core.execute_sql_in_session(&ctx("alice"), s, sql))
}

fn code(core: &EngineCore, s: &mut SessionState, sql: &str) -> String {
    match core.execute_sql_in_session(&ctx("alice"), s, sql) {
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

fn rows(values: &[&[&str]]) -> String {
    let rows: Vec<String> = values
        .iter()
        .map(|r| {
            let cells: Vec<String> = r.iter().map(|c| format!("Text({c:?})")).collect();
            format!("[{}]", cells.join(", "))
        })
        .collect();
    format!("rows [{}]", rows.join(", "))
}

const WORDS: [&str; 5] = [
    "current_user",
    "session_user",
    "user",
    "current_role",
    "current_catalog",
];

fn ids(v: &[i64]) -> String {
    let rows: Vec<String> = v.iter().map(|i| format!("[SignedInteger({i})]")).collect();
    format!("rows [{}]", rows.join(", "))
}

/// 列 `"user"` に目印の値を持つ表 `c` と、列名の重ならない表 `d`。
fn world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard, SessionState) {
    let (core, g) = new_core(label);
    let mut s = session_for("alice");
    s.set_session_user("login_u");
    for sql in [
        "CREATE TABLE c (id BIGINT PRIMARY KEY, \"user\" TEXT)",
        "INSERT INTO c (id, \"user\") VALUES (1, 'SENT_B'), (2, 'SENT_A') USING OPERATION_ID 'o1'",
        "CREATE TABLE d (k BIGINT PRIMARY KEY, x TEXT)",
        "INSERT INTO d (k, x) VALUES (1, 'login_u'), (2, 'other') USING OPERATION_ID 'o2'",
    ] {
        assert_eq!(code(&core, &mut s, sql), "ok", "{sql}");
    }
    (core, g, s)
}

#[test]
fn values_are_the_session_identity_in_reads() {
    let (core, _g, mut s) = world("sql4609-values");
    let me = "login_u";
    for word in [
        "current_user",
        "session_user",
        "user",
        "current_role",
        "USER",
        "Current_User",
    ] {
        let sql = format!("SELECT {word} FROM c WHERE id = 1");
        assert_eq!(run(&core, &mut s, &sql), rows(&[&[me]]), "{sql}");
    }
    assert_eq!(
        run(&core, &mut s, "SELECT current_catalog FROM c WHERE id = 1"),
        rows(&[&["fandhe_db"]])
    );
    for (sql, want) in [
        ("SELECT user", rows(&[&[me]])),
        (
            "SELECT upper(user), user || 'y' FROM c WHERE id = 1",
            rows(&[&["LOGIN_U", "login_uy"]]),
        ),
        (
            "SELECT CASE WHEN id = 1 THEN user ELSE current_catalog END FROM c",
            rows(&[&[me], &["fandhe_db"]]),
        ),
        (
            "SELECT coalesce(user, 'n') FROM c WHERE id = 1",
            rows(&[&[me]]),
        ),
        ("SELECT max(user) FROM c", rows(&[&[me]])),
        (
            "SELECT user FROM c UNION SELECT user FROM d",
            rows(&[&[me]]),
        ),
        ("SELECT k FROM d WHERE x = current_user", ids(&[1])),
        ("SELECT k FROM d WHERE current_user = x", ids(&[1])),
        ("SELECT id FROM c WHERE user LIKE 'login%'", ids(&[1, 2])),
        ("SELECT id FROM c WHERE user IS NULL", ids(&[])),
        (
            "SELECT id FROM c WHERE user IS DISTINCT FROM 'a'",
            ids(&[1, 2]),
        ),
        (
            "SELECT id FROM c WHERE EXISTS (SELECT 1 FROM d WHERE x = current_user) AND id = 1",
            ids(&[1]),
        ),
        ("SELECT id FROM c ORDER BY user, id", ids(&[1, 2])),
        ("SELECT k FROM d WHERE x IS DISTINCT FROM user", ids(&[2])),
        (
            "SELECT k FROM d WHERE x IS NOT DISTINCT FROM user",
            ids(&[1]),
        ),
        (
            "SELECT id FROM c WHERE 'login_u' IS DISTINCT FROM user",
            ids(&[]),
        ),
        (
            "SELECT substring(user FROM 1 FOR 5) FROM c WHERE id = 1",
            rows(&[&["login"]]),
        ),
        (
            "SELECT user::text, (user), CAST(user AS text) FROM c WHERE id = 1",
            rows(&[&[me, me, me]]),
        ),
        (
            "SELECT k FROM d WHERE x = ANY (ARRAY[user, 'zzz'])",
            ids(&[1]),
        ),
        ("SELECT k FROM d WHERE (x, k) = (user, 1)", ids(&[1])),
        ("SELECT k FROM d WHERE NOT (x = user)", ids(&[2])),
        (
            "SELECT x FROM d EXCEPT SELECT user FROM d",
            rows(&[&["other"]]),
        ),
        (
            "SELECT max(user) FROM c UNION ALL SELECT max(user) FROM d",
            rows(&[&[me], &[me]]),
        ),
        (
            "SELECT string_agg(DISTINCT user, ',') FROM c",
            rows(&[&[me]]),
        ),
        (
            "SELECT id FROM c WHERE user = 'login_u' AND \"user\" = 'SENT_A'",
            ids(&[2]),
        ),
    ] {
        assert_eq!(run(&core, &mut s, sql), want, "{sql}");
    }
    assert_eq!(run(&core, &mut s, "EXPLAIN SELECT user FROM c"), "Explain");
}

/// 裸の語は、同名の列があっても列の値を返さない（値になるか拒否になる）。
// tracked: #3534
#[test]
fn bare_words_never_read_the_column_of_the_same_name() {
    let (core, _g, mut s) = world("sql4609-sentinel");
    assert_eq!(
        run(&core, &mut s, "SELECT user AS z, id FROM c WHERE id = 1"),
        "rows [[Text(\"login_u\"), SignedInteger(1)]]"
    );
    // キーも値（全行が同じ値なので 1 行。列を読むなら 2 行になる）。
    assert_eq!(
        run(
            &core,
            &mut s,
            "SELECT DISTINCT ON (user) user, id FROM c ORDER BY user, id"
        ),
        "rows [[Text(\"login_u\"), SignedInteger(1)]]"
    );
    assert_eq!(
        run(
            &core,
            &mut s,
            "SELECT \"user\" FROM c a JOIN d ON a.id = d.k"
        ),
        rows(&[&["SENT_B"], &["SENT_A"]])
    );
    // 全行が同じ値のキーなので 1 グループになる（列を読むなら 2 グループ）。
    for (sql, want) in [
        (
            "SELECT count(*) FROM c GROUP BY user",
            "rows [[Integer(2)]]",
        ),
        (
            "SELECT user, count(*) FROM c GROUP BY user",
            "rows [[Text(\"login_u\"), Integer(2)]]",
        ),
        (
            "SELECT count(*) FROM c GROUP BY ROLLUP (user)",
            "rows [[Integer(2)], [Integer(2)]]",
        ),
    ] {
        assert_eq!(run(&core, &mut s, sql), want, "{sql}");
    }
    // 式を読まない位置は、列の値も順序も返さず拒否する。
    // tracked: #3534
    for (sql, want) in [
        ("SELECT DISTINCT user FROM c", "0A000"),
        ("SELECT DISTINCT id, user FROM c", "0A000"),
        (
            "SELECT row_number() OVER (ORDER BY user), id FROM c",
            "0A000",
        ),
        (
            "SELECT count(*) OVER (PARTITION BY user), id FROM c",
            "0A000",
        ),
        (
            "SELECT a.id FROM c a JOIN d ON a.id = d.k WHERE user = 'SENT_B'",
            "0A000",
        ),
        (
            "SELECT a.id FROM c a JOIN d ON a.id = d.k ORDER BY user",
            "0A000",
        ),
        (
            "SELECT user, count(*) FROM c a JOIN d ON a.id = d.k GROUP BY user",
            "0A000",
        ),
        ("SELECT id user FROM c", "42601"),
        ("SELECT CASE user WHEN 'login_u' THEN 1 END FROM c", "42601"),
        ("SELECT user FROM (SELECT user FROM c) q", "42601"),
    ] {
        assert_eq!(code(&core, &mut s, sql), want, "{sql}");
    }
    for (sql, want) in [
        ("SELECT id FROM c WHERE \"user\" IN (user, 'q')", ids(&[])),
        (
            "SELECT id FROM c WHERE \"user\" BETWEEN user AND user",
            ids(&[]),
        ),
        (
            "SELECT a.id, user FROM c a JOIN d ON a.id = d.k WHERE d.k = a.id",
            "rows [[SignedInteger(1), Text(\"login_u\")], [SignedInteger(2), Text(\"login_u\")]]"
                .to_string(),
        ),
        (
            "SELECT a.id FROM c a JOIN d ON a.id = d.k WHERE d.x = user",
            ids(&[1]),
        ),
        (
            "SELECT a.id FROM c a JOIN d ON d.x = user ORDER BY a.id",
            ids(&[1, 2]),
        ),
    ] {
        assert_eq!(run(&core, &mut s, sql), want, "{sql}");
    }
    assert!(!run(&core, &mut s, "SELECT string_agg(user, ',') FROM c").contains("SENT"));
    for sql in [
        "SELECT id FROM c WHERE user = 'SENT_A'",
        "SELECT id FROM c WHERE 'SENT_A' = user",
        "SELECT id FROM c WHERE user IN ('SENT_A', 'SENT_B')",
        "SELECT id FROM c WHERE user BETWEEN 'S' AND 'T'",
        "SELECT id FROM c WHERE user LIKE 'SENT%'",
        "SELECT id FROM c WHERE user = ANY (ARRAY['SENT_A'])",
    ] {
        assert_eq!(run(&core, &mut s, sql), ids(&[]), "{sql}");
    }
    assert_eq!(
        run(&core, &mut s, "SELECT count(DISTINCT user) FROM c"),
        "rows [[Integer(1)]]"
    );
    // 引用付きは列。
    assert_eq!(
        run(&core, &mut s, "SELECT \"user\" FROM c ORDER BY id"),
        rows(&[&["SENT_B"], &["SENT_A"]])
    );
}

/// ビュー・CTE・派生表・一時表の列 `"user"` に対しても、裸の語は値になる
/// （列の順で並べると `[2, 1]`、値の順なら `[1, 2]`）。
#[test]
fn bare_words_are_values_over_relations_exposing_the_column() {
    let (core, _g, mut s) = world("sql4609-relations");
    for sql in [
        "CREATE VIEW v AS SELECT id, \"user\" FROM c",
        "CREATE TEMP TABLE tt (id BIGINT PRIMARY KEY, \"user\" TEXT)",
        "INSERT INTO tt (id, \"user\") VALUES (1, 'SENT_B'), (2, 'SENT_A')",
    ] {
        assert_eq!(code(&core, &mut s, sql), "ok", "{sql}");
    }
    assert_eq!(
        run(&core, &mut s, "SELECT \"user\" FROM tt ORDER BY id"),
        rows(&[&["SENT_B"], &["SENT_A"]])
    );
    let cte = "WITH q AS (SELECT \"user\", id FROM c) ";
    let derived = "(SELECT \"user\", id FROM c) q";
    for (prefix, from) in [("", "v"), (cte, "q"), ("", derived), ("", "tt")] {
        let sql = format!("{prefix}SELECT user FROM {from}");
        assert_eq!(
            run(&core, &mut s, &sql),
            rows(&[&["login_u"], &["login_u"]]),
            "{sql}"
        );
        let sql = format!("{prefix}SELECT id FROM {from} WHERE user = 'SENT_A'");
        assert_eq!(run(&core, &mut s, &sql), ids(&[]), "{sql}");
        let sql = format!("{prefix}SELECT id FROM {from} ORDER BY user, id");
        assert_eq!(run(&core, &mut s, &sql), ids(&[1, 2]), "{sql}");
    }
    // `LATERAL` の本文でも、左の表の列 `"user"` へは束縛しない。
    // tracked: #3534
    assert_eq!(
        code(
            &core,
            &mut s,
            "SELECT c.id, l.x FROM c JOIN LATERAL \
             (SELECT x FROM d y WHERE y.x = user ORDER BY y.x LIMIT 1) l ON true ORDER BY c.id"
        ),
        "42601"
    );
}

#[test]
fn update_from_and_copy_distinguish_quoted_and_bare_words() {
    use engine::core::CopyPlan;
    let (core, _g, mut s) = world("sql4609-copy");
    for (sql, want) in [
        ("COPY c (\"user\") TO STDOUT", ["SENT_B", "SENT_A"]),
        (
            "COPY (SELECT \"user\" FROM c) TO STDOUT",
            ["SENT_B", "SENT_A"],
        ),
        (
            "COPY (SELECT user FROM c) TO STDOUT",
            ["login_u", "login_u"],
        ),
    ] {
        let Ok(CopyPlan::To(_, result, _)) = core.begin_copy(&ctx("alice"), &s, sql) else {
            panic!("{sql}");
        };
        let got: Vec<_> = result
            .rows
            .iter()
            .map(|r| format!("{:?}", r.cells))
            .collect();
        let want: Vec<_> = want.iter().map(|w| format!("[Text({w:?})]")).collect();
        assert_eq!(got, want, "{sql}");
    }
    let got = run(
        &core,
        &mut s,
        "UPDATE d SET x = upper(user) FROM c WHERE c.id = d.k RETURNING d.x \
         USING OPERATION_ID 'u1'",
    );
    assert!(got.contains("LOGIN_U") && !got.contains("SENT"), "{got}");
    assert_eq!(
        run(&core, &mut s, "SELECT x FROM d ORDER BY k"),
        rows(&[&["LOGIN_U"], &["LOGIN_U"]])
    );
}

#[test]
fn writes_use_the_executing_session_value() {
    let (core, _g, mut s) = world("sql4609-writes");
    for sql in [
        "DELETE FROM c WHERE user = 'SENT_A' USING OPERATION_ID 'w1'",
        "UPDATE c SET \"user\" = user WHERE id = 1 USING OPERATION_ID 'w2'",
    ] {
        run(&core, &mut s, sql);
    }
    assert_eq!(
        run(&core, &mut s, "SELECT \"user\" FROM c ORDER BY id"),
        rows(&[&["login_u"], &["SENT_A"]])
    );
    run(
        &core,
        &mut s,
        "INSERT INTO c (id, \"user\") SELECT k + 10, current_user FROM d WHERE k = 1 \
         USING OPERATION_ID 'w3'",
    );
    run(
        &core,
        &mut s,
        "INSERT INTO c (id, \"user\") VALUES (2, 'q') ON CONFLICT (id) DO UPDATE \
         SET \"user\" = current_role USING OPERATION_ID 'w4'",
    );
    run(
        &core,
        &mut s,
        "CREATE TABLE ct AS SELECT user FROM d USING OPERATION_ID 'w5'",
    );
    assert_eq!(
        run(&core, &mut s, "SELECT \"user\" FROM c ORDER BY id"),
        rows(&[&["login_u"], &["login_u"], &["login_u"]])
    );
    assert_eq!(
        run(&core, &mut s, "SELECT \"user\" FROM ct"),
        rows(&[&["login_u"], &["login_u"]])
    );
    let out = core
        .execute_sql_in_session(
            &ctx("alice"),
            &mut s,
            "DELETE FROM c WHERE user = current_user AND id = 11 RETURNING user \
             USING OPERATION_ID 'w6'",
        )
        .expect("returning");
    let SqlOutcome::Returning(out) = out else {
        panic!("expected RETURNING: {out:?}");
    };
    assert_eq!(out.rows_affected, 1);
}

/// 裸の語と引用付きの語は別の文なので、同じ `OPERATION_ID` の再送にならない。
#[test]
fn operation_ids_distinguish_the_value_from_the_column() {
    let (core, _g, mut s) = world("sql4609-operation-id");
    for (i, template) in [
        "UPDATE c SET \"user\" = {w} WHERE id = 1 USING OPERATION_ID '{op}'",
        "INSERT INTO c (id, \"user\") SELECT 9, {w} FROM c WHERE id = 1 USING OPERATION_ID '{op}'",
        "DELETE FROM c WHERE id = 9 AND {w} = 'none' USING OPERATION_ID '{op}'",
    ]
    .into_iter()
    .enumerate()
    {
        let sql = |w: &str| {
            template
                .replace("{w}", w)
                .replace("{op}", &format!("op-{i}"))
        };
        assert_eq!(code(&core, &mut s, &sql("\"user\"")), "ok");
        let replay = code(&core, &mut s, &sql("\"user\""));
        let other = code(&core, &mut s, &sql("user"));
        assert_eq!(
            (replay.as_str(), other.as_str()),
            ("23505", "22023"),
            "{template}"
        );
    }
}

/// `MERGE` の書き込みの値と条件の値は、実行中のセッションの値になる。
#[test]
fn merge_writes_and_matches_the_session_value() {
    let (core, _g, mut s) = world("sql4609-merge");
    for sql in [
        "MERGE INTO c USING d ON c.id = d.k WHEN MATCHED THEN UPDATE SET \"user\" = user \
         USING OPERATION_ID 'm1'",
        "INSERT INTO d (k, x) VALUES (3, 'new') USING OPERATION_ID 'm2'",
        "MERGE INTO c USING d ON c.id = d.k \
         WHEN NOT MATCHED THEN INSERT (id, \"user\") VALUES (d.k, current_role) \
         USING OPERATION_ID 'm3'",
    ] {
        assert_eq!(code(&core, &mut s, sql), "ok", "{sql}");
    }
    let want = rows(&[&["login_u"], &["login_u"], &["login_u"]]);
    let read = "SELECT \"user\" FROM c ORDER BY id";
    assert_eq!(run(&core, &mut s, read), want);
}

/// 結合 DML と `MERGE` の条件の裸の語は、値が一致する行だけを対象にする（`d.x` は k=1 が `login_u`）。
#[test]
fn join_dml_conditions_compare_with_the_session_value() {
    let read = "SELECT \"user\" FROM c ORDER BY id";
    for (sql, want) in [
        (
            "MERGE INTO c USING d ON c.id = d.k AND d.x = user WHEN MATCHED THEN DELETE \
             USING OPERATION_ID 'm'",
            rows(&[&["SENT_A"]]),
        ),
        (
            "MERGE INTO c USING d ON c.id = d.k WHEN MATCHED AND current_user = d.x THEN DELETE \
             USING OPERATION_ID 'm'",
            rows(&[&["SENT_A"]]),
        ),
        (
            "DELETE FROM c USING d WHERE c.id = d.k AND d.x = user USING OPERATION_ID 'm'",
            rows(&[&["SENT_A"]]),
        ),
        (
            "DELETE FROM c USING d WHERE c.id = d.k AND d.x <> session_user \
             USING OPERATION_ID 'm'",
            rows(&[&["SENT_B"]]),
        ),
        (
            "UPDATE c SET \"user\" = 'z' FROM d WHERE c.id = d.k AND d.x = current_role \
             USING OPERATION_ID 'm'",
            rows(&[&["z"], &["SENT_A"]]),
        ),
    ] {
        let (core, _g, mut s) = world("sql4609-dml-conditions");
        assert_eq!(code(&core, &mut s, sql), "ok", "{sql}");
        assert_eq!(run(&core, &mut s, read), want, "{sql}");
    }
    // 値と `$n` を混ぜても、`$n` は自分の葉へ束縛される。
    let (core, _g, mut s) = world("sql4609-dml-params");
    for (sql, value, want) in [
        (
            "UPDATE c SET \"user\" = 'p' FROM d WHERE c.id = d.k AND d.x = user AND d.k = $1 \
             USING OPERATION_ID 'p1'",
            "2",
            rows(&[&["SENT_B"], &["SENT_A"]]),
        ),
        (
            "UPDATE c SET \"user\" = 'p' FROM d WHERE c.id = d.k AND d.x = user AND d.k = $1 \
             USING OPERATION_ID 'p2'",
            "1",
            rows(&[&["p"], &["SENT_A"]]),
        ),
    ] {
        let got = core
            .parse_sql_prepared(sql)
            .and_then(|p| core.bind_prepared(&p, &[Some(value.as_bytes().to_vec())]))
            .and_then(|p| core.execute_parsed_in_session(&ctx("alice"), &mut s, &p));
        assert!(got.is_ok(), "{sql}: {}", verdict(&got));
        assert_eq!(run(&core, &mut s, read), want, "{sql}");
    }
}

fn column_name(meta: &ColumnMeta) -> &str {
    match meta {
        ColumnMeta::Id => "id",
        ColumnMeta::Scalar { name, .. }
        | ColumnMeta::Computed { name, .. }
        | ColumnMeta::AliasedId { name }
        | ColumnMeta::Record { name, .. } => name,
    }
}

/// JOIN の選択リストの語は値と列名になり、条件だけ・一覧だけに書いた値も同じ文で解決する。
// tracked: #3534
#[test]
fn join_select_list_returns_the_session_value() {
    let (core, _g, mut s) = world("sql4609-join-list");
    let from = "FROM c JOIN d ON c.id = d.k";
    for (sql, columns, want) in [
        (
            format!("SELECT USER, \"user\", current_catalog AS z {from} WHERE d.k = 1"),
            vec!["user", "user", "z"],
            rows(&[&["login_u", "SENT_B", "fandhe_db"]]),
        ),
        (
            format!("SELECT current_schema(), current_role {from} WHERE d.x = user"),
            vec!["current_schema", "current_role"],
            rows(&[&["public", "login_u"]]),
        ),
        // 一覧に `current_schema()`、条件に語。逆も同じ。
        (
            format!("SELECT current_schema() {from} WHERE d.x = session_user"),
            vec!["current_schema"],
            rows(&[&["public"]]),
        ),
        (
            "SELECT current_user FROM c JOIN d ON c.id = d.k AND d.x = current_schema()"
                .to_string(),
            vec!["current_user"],
            "rows []".to_string(),
        ),
    ] {
        let got = core.execute_sql_in_session(&ctx("alice"), &mut s, &sql);
        assert_eq!(verdict(&got), want, "{sql}");
        let Ok(SqlOutcome::Query(result)) = got else {
            panic!("{sql}");
        };
        let names: Vec<&str> = result.columns.iter().map(column_name).collect();
        assert_eq!(names, columns, "{sql}");
    }
    // 語を含む式・語を指すキーは受理しない。
    // tracked: #3534
    for tail in [
        format!("SELECT user::text {from}"),
        format!("SELECT c.id, user {from} ORDER BY user"),
        format!("SELECT c.id, user AS z {from} ORDER BY z"),
        format!("SELECT c.id, user {from} ORDER BY 2"),
    ] {
        assert_eq!(code(&core, &mut s, &tail), "0A000", "{tail}");
    }
}

/// JOIN の選択リストの語は、その JOIN が `CREATE TABLE AS`・`INSERT ... SELECT`・派生表の
/// 問い合わせになる形では受理せず、表も `OPERATION_ID` の記録も残さない。
// tracked: #3534
#[test]
fn join_select_list_word_is_rejected_inside_another_statement() {
    let (core, _g, mut s) = world("sql4609-join-list-nested");
    s.allow_ddl();
    let create = "CREATE TABLE e (k BIGINT PRIMARY KEY, x TEXT)";
    assert_eq!(code(&core, &mut s, create), "ok");
    let join = |item: &str| format!("SELECT c.id, {item} FROM c JOIN d ON c.id = d.k");
    let ctas = |item: &str| format!("CREATE TABLE c2 AS {}", join(item));
    let insert = |item: &str| format!("INSERT INTO e (k, x) {} USING OPERATION_ID 'x'", join(item));
    let derived = |item: &str| format!("SELECT q.id FROM ({}) q", join(item));
    for sql in [
        ctas("current_user"),
        insert("current_user"),
        derived("current_user"),
    ] {
        assert_eq!(code(&core, &mut s, &sql), "0A000", "{sql}");
    }
    assert_eq!(run(&core, &mut s, "SELECT k FROM e"), "rows []");
    // 対照: 語を普通の列に置き換えた同じ形は受理する（表 `c2` と `OPERATION_ID` は未使用のまま）。
    for sql in [ctas("d.x"), insert("d.x"), derived("d.x")] {
        assert_eq!(code(&core, &mut s, &sql), "ok", "{sql}");
    }
}

/// `FROM` 内の `JOIN ... ON`・ファイル形 `INSERT` の `VALUES`・文字列リテラルでない下限の後の上限は、
/// 語を受理せず副作用を残さない。
// tracked: #3534
#[test]
fn unsupported_shapes_reject_the_value_without_side_effects() {
    let (core, _g, mut s) = world("sql4609-unsupported");
    // 対照のファイル形 `INSERT` を実行できるように埋め込み器を付ける。
    let embedder = engine::embedding::HashingEmbedder::new(8).expect("valid dim");
    let core = core.with_embedder(Box::new(embedder));
    assert_eq!(
        code(&core, &mut s, "CREATE TABLE e (k BIGINT PRIMARY KEY)"),
        "ok"
    );
    // ファイル形の `INSERT` は疑似列 `id` を持つ従来方式の表だけが対象。
    let mut ddl = session_for("alice");
    ddl.allow_ddl();
    core.execute_sql_in_session_legacy(
        &ctx("alice"),
        &mut ddl,
        "CREATE TABLE files (embedding VECTOR(8), path TEXT, body TEXT)",
    )
    .expect("create table");
    for (sql, want) in [
        (
            "UPDATE c SET \"user\" = 'z' FROM d JOIN e ON e.k = d.k AND d.x = user \
             WHERE c.id = d.k USING OPERATION_ID 'x'",
            "0A000",
        ),
        (
            "DELETE FROM c USING d JOIN e ON e.k = d.k AND d.x = user WHERE c.id = d.k \
             USING OPERATION_ID 'x'",
            "0A000",
        ),
        (
            "INSERT INTO files (path, body) VALUES (user, 'a') USING OPERATION_ID 'x'",
            "0A000",
        ),
        (
            "INSERT INTO files (path, body) VALUES ('a.md', user) USING OPERATION_ID 'x'",
            "0A000",
        ),
        (
            "SELECT k FROM d WHERE x BETWEEN 'a'::text AND user",
            "42601",
        ),
    ] {
        assert_eq!(code(&core, &mut s, sql), want, "{sql}");
    }
    assert_eq!(
        run(&core, &mut s, "SELECT \"user\" FROM c ORDER BY id"),
        rows(&[&["SENT_B"], &["SENT_A"]])
    );
    assert_eq!(run(&core, &mut s, "SELECT path FROM files"), "rows []");
    // 対照: 語を文字列に置き換えた結合 DML は受理する（拒否は語が理由）。下限の形は語によらず拒否する。
    assert_eq!(
        code(
            &core,
            &mut s,
            "SELECT k FROM d WHERE x BETWEEN 'a'::text AND 'z'"
        ),
        "42601"
    );
    for sql in [
        "UPDATE c SET \"user\" = 'z' FROM d JOIN e ON e.k = d.k AND d.x = 'login_u' \
         WHERE c.id = d.k USING OPERATION_ID 'x'",
        "DELETE FROM c USING d JOIN e ON e.k = d.k AND d.x = 'login_u' WHERE c.id = d.k \
         USING OPERATION_ID 'y'",
        "INSERT INTO files (path, body) VALUES ('a.md', 'a') USING OPERATION_ID 'x'",
    ] {
        assert_eq!(code(&core, &mut s, sql), "ok", "{sql}");
    }
}

/// 単一表の `IN`・`BETWEEN` の要素と境界の語は値になる（`d.x` は k=1 が `login_u`、k=2 が `other`）。
#[test]
fn in_and_between_take_the_session_value() {
    let (core, _g, mut s) = world("sql4609-in-between");
    for (predicate, want) in [
        ("x IN (user)", ids(&[1])),
        ("x IN ('zzz', current_user)", ids(&[1])),
        ("x IN (session_user, 'other')", ids(&[1, 2])),
        ("x NOT IN (current_role, 'zzz')", ids(&[2])),
        ("NOT x IN (user)", ids(&[2])),
        ("x BETWEEN user AND user", ids(&[1])),
        ("x BETWEEN 'm' AND user", ids(&[])),
        ("x BETWEEN 'a' AND current_user", ids(&[1])),
        ("x BETWEEN current_user AND 'p'", ids(&[1, 2])),
        ("x NOT BETWEEN user AND user", ids(&[2])),
        ("x IN (user, 'q') AND k = 1", ids(&[1])),
    ] {
        let sql = format!("SELECT k FROM d WHERE {predicate} ORDER BY k");
        assert_eq!(run(&core, &mut s, &sql), want, "{sql}");
    }
    let over = format!("SELECT k FROM d WHERE x IN ({}user)", "'a', ".repeat(1000));
    assert_eq!(code(&core, &mut s, &over), "54000");
    // `$n` は葉の前後どちらでも自分の列へ束縛する。
    for sql in [
        "SELECT k FROM d WHERE x = $1 AND x IN (user, 'q')",
        "SELECT k FROM d WHERE x IN (user, 'q') AND x = $1",
        "SELECT k FROM d WHERE x BETWEEN user AND 'p' AND x = $1",
        "SELECT k FROM d WHERE x = $1 AND x BETWEEN 'a' AND user",
    ] {
        let got = core
            .parse_sql_prepared(sql)
            .and_then(|p| {
                core.describe_prepared_in_session(&s, &p)?;
                core.bind_prepared(&p, &[Some(b"login_u".to_vec())])
            })
            .and_then(|p| core.execute_parsed_in_session(&ctx("alice"), &mut s, &p));
        assert_eq!(verdict(&got), ids(&[1]), "{sql}");
    }
    // 削除も同じ条件で行う。
    let delete = "DELETE FROM d WHERE x IN (user, 'q') USING OPERATION_ID 'del'";
    assert_eq!(code(&core, &mut s, delete), "ok");
    assert_eq!(run(&core, &mut s, "SELECT k FROM d"), ids(&[2]));
}

/// `INSERT ... VALUES` の語 1 個の要素は、複数行・`RETURNING`・`ON CONFLICT`・ビュー・一時表・
/// データ変更 CTE・明示 Tx のいずれでもセッションの値を書く。
#[test]
fn insert_values_write_the_session_value() {
    let (core, _g, mut s) = world("sql4609-insert");
    for sql in [
        "CREATE VIEW v AS SELECT id, \"user\" FROM c",
        "CREATE TEMP TABLE tt (id BIGINT PRIMARY KEY, t TEXT)",
        "INSERT INTO c (id, \"user\") VALUES (10, user), (11, current_role) USING OPERATION_ID 'i1'",
        "INSERT INTO c (id, \"user\") VALUES (10, 'x') ON CONFLICT (id) DO NOTHING \
         USING OPERATION_ID 'i2'",
        "INSERT INTO c (id, \"user\") VALUES (12, current_user) ON CONFLICT (id) DO UPDATE \
         SET \"user\" = 'z' USING OPERATION_ID 'i3'",
        "INSERT INTO v (id, \"user\") VALUES (13, session_user) USING OPERATION_ID 'i4'",
        "INSERT INTO tt (id, t) VALUES (1, current_catalog)",
        "WITH w AS (INSERT INTO c (id, \"user\") VALUES (14, user) RETURNING id) \
         SELECT id FROM w USING OPERATION_ID 'i5'",
        "EXPLAIN INSERT INTO c (id, \"user\") VALUES (15, user) USING OPERATION_ID 'i6'",
    ] {
        assert_eq!(code(&core, &mut s, sql), "ok", "{sql}");
    }
    assert_eq!(
        run(
            &core,
            &mut s,
            "SELECT \"user\" FROM c WHERE id >= 10 ORDER BY id"
        ),
        rows(&[&["login_u"][..]; 5])
    );
    assert_eq!(
        run(&core, &mut s, "SELECT t FROM tt"),
        rows(&[&["fandhe_db"]])
    );
    let got = run(
        &core,
        &mut s,
        "INSERT INTO c (id, \"user\") VALUES (16, user) RETURNING \"user\" \
         USING OPERATION_ID 'i7'",
    );
    assert!(got.contains("login_u"), "{got}");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO c (id, \"user\") VALUES (17, user) USING OPERATION_ID 'i8'",
    );
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert_eq!(
        run(&core, &mut s, "SELECT \"user\" FROM c WHERE id = 17"),
        rows(&[&["login_u"]])
    );
}

/// 拒否した `INSERT` は行も台帳も残さず、同じ `OPERATION_ID` を使える。
// intentional: docs/design/role-privilege-model.md
#[test]
fn rejected_insert_values_leave_no_side_effects() {
    let (core, _g, mut s) = world("sql4609-insert-reject");
    let table = "CREATE TABLE n (id BIGINT PRIMARY KEY, v VARCHAR(3), big BIGINT, \
                 t TEXT CHECK (t <> 'login_u'))";
    assert_eq!(code(&core, &mut s, table), "ok");
    // tracked: #3534
    for (sql, want) in [
        (
            "INSERT INTO n (id, big) VALUES (1, user) USING OPERATION_ID 'x'",
            "42804",
        ),
        (
            "INSERT INTO n (id, v) VALUES (1, user) USING OPERATION_ID 'x'",
            "22001",
        ),
        (
            "INSERT INTO n (id, t) VALUES (1, user) USING OPERATION_ID 'x'",
            "23514",
        ),
        (
            "INSERT INTO n (id, t) VALUES (user, 'a') USING OPERATION_ID 'x'",
            "42804",
        ),
        (
            "INSERT INTO n (id, t) VALUES (1, upper(user)) USING OPERATION_ID 'x'",
            "42601",
        ),
        (
            "INSERT INTO n (id, t) VALUES (1, user || 'y') USING OPERATION_ID 'x'",
            "0A000",
        ),
    ] {
        assert_eq!(code(&core, &mut s, sql), want, "{sql}");
    }
    let mut anonymous = session_for("alice");
    let ok = "INSERT INTO n (id, t) VALUES (1, current_catalog) USING OPERATION_ID 'x'";
    assert_eq!(
        code(
            &core,
            &mut anonymous,
            "INSERT INTO n (id, t) VALUES (1, user) USING OPERATION_ID 'x'"
        ),
        "0A000"
    );
    let mut ghost = session_for("alice");
    ghost.bind_role_ids(99, 99);
    assert_eq!(
        code(
            &core,
            &mut ghost,
            "INSERT INTO n (id, t) VALUES (1, current_user) USING OPERATION_ID 'x'"
        ),
        "42501"
    );
    assert_eq!(
        run(&core, &mut s, "SELECT count(*) FROM n"),
        "rows [[Integer(0)]]"
    );
    assert_eq!(code(&core, &mut s, ok), "ok");
}

/// 再送の判定は構文形で行う。`SET ROLE` の後の同じ文は `23505` で最初の値を保ち、文字列リテラル・
/// 別の語の文は別の文（`22023`）。値は Bind ではなく Execute の時点のロールになる。
#[test]
fn insert_values_hash_the_word_not_the_resolved_name() {
    let (core, _g, mut s) = role_world("sql4609-insert-replay");
    let mut op = session_for("alice");
    op.bind_role_ids(1, 1);
    for sql in ["GRANT INSERT ON c TO member", "GRANT INSERT ON c TO r_two"] {
        assert_eq!(code(&core, &mut op, sql), "ok", "{sql}");
    }
    let insert = |value: &str| {
        format!("INSERT INTO c (id, \"user\") VALUES (70, {value}) USING OPERATION_ID 'h'")
    };
    let read = "SELECT \"user\" FROM c WHERE id = 70";
    assert_eq!(code(&core, &mut s, &insert("current_user")), "ok");
    assert_eq!(code(&core, &mut s, "SET ROLE r_two"), "ok");
    assert_eq!(code(&core, &mut s, &insert("current_user")), "23505");
    assert_eq!(code(&core, &mut s, &insert("'member'")), "22023");
    assert_eq!(code(&core, &mut s, &insert("user")), "22023");
    assert_eq!(run(&core, &mut s, read), rows(&[&["member"]]));

    assert_eq!(code(&core, &mut s, "RESET ROLE"), "ok");
    let prepared = core
        .parse_sql_prepared(
            "INSERT INTO c (id, \"user\") VALUES ($1, current_user) USING OPERATION_ID 'p'",
        )
        .expect("parse");
    core.describe_prepared_in_session(&s, &prepared)
        .expect("describe");
    let parsed = core
        .bind_prepared(&prepared, &[Some(b"71".to_vec())])
        .expect("bind");
    assert_eq!(code(&core, &mut s, "SET ROLE r_two"), "ok");
    let got = core.execute_parsed_in_session(&ctx("alice"), &mut s, &parsed);
    assert!(got.is_ok(), "{}", verdict(&got));
    assert_eq!(
        run(&core, &mut s, "SELECT \"user\" FROM c WHERE id = 71"),
        rows(&[&["r_two"]])
    );
}

/// `INSTEAD OF INSERT` トリガを持つビューへの `VALUES` の語は拒否し、行を残さない。
// tracked: #3534
#[test]
fn instead_of_view_insert_rejects_the_value() {
    let (core, _g, mut s) = world("sql4609-instead-of");
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE VIEW s.v AS SELECT id, body FROM s.t",
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$",
        "CREATE TRIGGER tg INSTEAD OF INSERT ON s.v FOR EACH ROW EXECUTE FUNCTION f()",
    ] {
        assert_eq!(code(&core, &mut s, sql), "ok", "{sql}");
    }
    let insert = "INSERT INTO s.v (id, body) VALUES (40, user)";
    assert_eq!(code(&core, &mut s, insert), "0A000");
    // 同じ文の定数は受理するため、拒否は語だけが理由。
    let literal = "INSERT INTO s.v (id, body) VALUES (40, 'x')";
    assert_eq!(code(&core, &mut s, literal), "ok");
}

/// `SELECT` の JOIN の条件は `<>` を持たない（値でも定数でも同じ）。
// tracked: #3534
#[test]
fn select_join_conditions_have_no_not_equal() {
    let (core, _g, mut s) = world("sql4609-join-ne");
    for predicate in ["d.x <> user", "d.x <> 'a'"] {
        let sql = format!("SELECT d.k FROM d JOIN c ON d.k = c.id WHERE {predicate}");
        assert_eq!(code(&core, &mut s, &sql), "42601", "{sql}");
    }
}

/// JOIN の条件は、列 比較 語とその左右を逆にした形を受理する。列が NULL の行は一致しない。
// tracked: #3534
#[test]
fn join_conditions_compare_with_the_session_value() {
    let (core, _g, mut s) = world("sql4609-join");
    assert_eq!(
        code(
            &core,
            &mut s,
            "INSERT INTO d (k, x) VALUES (3, NULL) USING OPERATION_ID 'n'"
        ),
        "ok"
    );
    for (sql, want) in [
        (
            "SELECT d.k FROM d JOIN c ON d.k = c.id WHERE user = d.x",
            ids(&[1]),
        ),
        (
            "SELECT d.k FROM d JOIN c ON d.k = c.id WHERE d.x <= current_role",
            ids(&[1]),
        ),
        (
            "SELECT d.k FROM d JOIN c ON d.k = c.id WHERE current_user < d.x",
            ids(&[2]),
        ),
        (
            "SELECT d.k FROM d LEFT JOIN c ON d.k = c.id AND d.x = user \
             WHERE d.x = user OR d.x > session_user ORDER BY d.k",
            ids(&[1, 2]),
        ),
        (
            "SELECT d.k FROM d FULL JOIN c ON d.k = c.id WHERE d.x = current_user",
            ids(&[1]),
        ),
        (
            "SELECT d.k FROM d JOIN c ON d.k = c.id WHERE d.x = current_catalog",
            ids(&[]),
        ),
    ] {
        assert_eq!(run(&core, &mut s, sql), want, "{sql}");
    }
    // 列を伴わない比較・語を含む式は受理しない。
    // tracked: #3534
    for predicate in [
        "user = 'x'",
        "user = user",
        "d.x = user || 'y'",
        "d.x = user::text",
        "user IS NULL",
        "d.x IN (user, 'q')",
        "user <> d.x",
    ] {
        let sql = format!("SELECT d.k FROM d JOIN c ON d.k = c.id WHERE {predicate}");
        assert_eq!(code(&core, &mut s, &sql), "0A000", "{sql}");
    }
}

/// 定義の文脈・定数式は拒否し、定義も行も残さず、同じ `OPERATION_ID` を使える。
// tracked: #3534
#[test]
fn definitions_and_constant_positions_reject_without_side_effects() {
    let (core, _g, mut s) = world("sql4609-reject");
    let templates = [
        "CREATE VIEW v AS SELECT {w} FROM c",
        "CREATE VIEW v AS SELECT id FROM c WHERE {w} = 'a'",
        "CREATE VIEW v AS SELECT id FROM c WHERE 'a' IS DISTINCT FROM {w}",
        "CREATE VIEW v AS SELECT id {w} FROM c",
        "CREATE OR REPLACE VIEW v AS SELECT id FROM c ORDER BY {w}",
        "CREATE MATERIALIZED VIEW v AS SELECT {w} FROM c",
        "CREATE TABLE k (id BIGINT PRIMARY KEY, t TEXT CHECK (t <> {w}))",
        "CREATE TABLE k (id BIGINT PRIMARY KEY, {w} TEXT CHECK ({w} <> 'x'))",
        "CREATE TABLE k (id BIGINT PRIMARY KEY, t TEXT DEFAULT {w})",
        "ALTER TABLE c ADD CHECK ({w} <> 'x')",
        "ALTER TABLE c ADD COLUMN n TEXT DEFAULT {w}",
        "ALTER TABLE c ALTER COLUMN \"user\" SET DEFAULT {w}",
        "ALTER TABLE c ALTER COLUMN \"user\" TYPE TEXT USING {w}",
        "CREATE POLICY p ON c USING ({w} = 'x')",
        "CREATE POLICY p ON c USING (id > 0) WITH CHECK ({w} = 'x')",
        "CREATE FUNCTION e() RETURNS TEXT AS {w}",
        "CREATE FUNCTION e({w} TEXT) RETURNS TEXT AS {w}",
        "CREATE FUNCTION e() RETURNS TEXT LANGUAGE sql AS 'SELECT {w}'",
        "CREATE FUNCTION e() RETURNS TEXT LANGUAGE sql RETURN {w}",
        "CREATE FUNCTION e() RETURNS TEXT LANGUAGE sql BEGIN ATOMIC SELECT {w}; END",
        "CREATE FUNCTION e() RETURNS TEXT LANGUAGE plpgsql AS 'BEGIN RETURN {w}; END'",
        "CREATE FUNCTION e() RETURNS TEXT LANGUAGE plpgsql AS \
         'DECLARE a text := {w}; BEGIN RETURN a; END'",
        "CREATE FUNCTION e() RETURNS TEXT LANGUAGE plpgsql AS \
         'DECLARE a text; BEGIN SELECT \"user\" INTO a FROM c WHERE \"user\" = {w}; RETURN a; END'",
        "DO 'BEGIN UPDATE c SET \"user\" = {w}; END'",
        "DO $$ BEGIN EXECUTE 'UPDATE c SET \"user\" = {w}'; END $$",
        "CREATE SCHEMA k CREATE TABLE t (a TEXT) CREATE VIEW v AS SELECT {w} FROM t",
        "CREATE TRIGGER t2 BEFORE INSERT ON c FOR EACH ROW WHEN (NEW.id = 1 AND {w} = 'a') \
         EXECUTE FUNCTION e()",
        "INSERT INTO c (id, \"user\") VALUES (1, 'q') ON CONFLICT ({w}) DO NOTHING \
         USING OPERATION_ID 'r1'",
        "DELETE FROM d WHERE x = {w} USING OPERATION_ID 'r1' PARTITIONED",
    ];
    for template in templates {
        for word in WORDS {
            let sql = template.replace("{w}", word);
            assert_eq!(code(&core, &mut s, &sql), "0A000", "{sql}");
        }
    }
    assert_eq!(code(&core, &mut s, "SELECT * FROM v"), "42P01");
    assert_eq!(code(&core, &mut s, "SELECT * FROM k"), "42P01");
    assert_eq!(code(&core, &mut s, "SELECT e()"), "42883");
    assert_eq!(code(&core, &mut s, "CREATE SCHEMA k"), "ok");
    assert_eq!(
        run(&core, &mut s, "SELECT \"user\" FROM c ORDER BY id"),
        rows(&[&["SENT_B"], &["SENT_A"]])
    );
    assert_eq!(
        code(
            &core,
            &mut s,
            "INSERT INTO c (id, \"user\") VALUES (30, 'ok') USING OPERATION_ID 'r1'"
        ),
        "ok"
    );
}

/// 索引・生成列は値が変わる語を受理しない（PG17 も拒否する。SQLSTATE は異なる）。
// intentional: docs/design/role-privilege-model.md
#[test]
fn stored_keys_and_call_forms_are_rejected_like_postgres() {
    let (core, _g, mut s) = world("sql4609-stored-keys");
    for template in [
        "CREATE TABLE k (id BIGINT PRIMARY KEY, t TEXT GENERATED ALWAYS AS (upper({w})) STORED)",
        "CREATE INDEX i ON c ({w})",
        "CREATE UNIQUE INDEX i ON c ({w})",
        "CREATE INDEX i ON c (({w}))",
        "CREATE INDEX i ON c (lower({w}))",
        "CREATE INDEX i ON c (id) WHERE {w} = 'a'",
    ] {
        for word in WORDS {
            let sql = template.replace("{w}", word);
            assert_eq!(code(&core, &mut s, &sql), "0A000", "{sql}");
        }
    }
    for sql in ["SELECT current_user()", "SELECT current_user() FROM c"] {
        assert_eq!(code(&core, &mut s, sql), "42883", "{sql}");
    }
    assert_eq!(code(&core, &mut s, "SELECT * FROM k"), "42P01");
    assert_eq!(code(&core, &mut s, "CREATE INDEX i ON c (id)"), "ok");
}

/// 明示 Tx の中と拡張クエリの経路でも、定義は拒否して何も残さない。
// tracked: #3534
#[test]
fn definitions_are_rejected_in_transactions_and_extended_queries() {
    let templates = [
        "CREATE VIEW v AS SELECT id FROM c WHERE \"user\" = {w}",
        "CREATE MATERIALIZED VIEW v AS SELECT {w} FROM c",
        "CREATE TABLE v (id BIGINT PRIMARY KEY, t TEXT CHECK (t <> {w}))",
        "CREATE TABLE v (id BIGINT PRIMARY KEY, t TEXT DEFAULT {w})",
        "CREATE INDEX v ON c (lower({w}))",
        "CREATE POLICY v ON c USING (\"user\" = {w})",
        "CREATE FUNCTION v() RETURNS TEXT LANGUAGE sql AS 'SELECT {w}'",
        "CREATE FUNCTION v() RETURNS TEXT LANGUAGE plpgsql AS 'BEGIN RETURN {w}; END'",
        "DO 'BEGIN UPDATE c SET \"user\" = {w}; END'",
    ];
    let (core, _g, mut s) = world("sql4609-reject-txn");
    for template in templates {
        let sql = template.replace("{w}", "user");
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        let got = verdict(&tx_as(&core, "alice", &mut s, &mut txn, &sql));
        assert!(got.starts_with("0A000"), "{sql}: {got}");
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
        let got = verdict(&wire_ext(&core, "alice", &mut s, &mut txn, &sql));
        assert!(got.starts_with("0A000"), "{sql}: {got}");
    }
    // 同じ名前の定義がどれも残っていない。
    for sql in [
        "CREATE VIEW v AS SELECT id FROM c",
        "CREATE POLICY v ON c USING (id > 0)",
        "CREATE FUNCTION v() RETURNS BIGINT LANGUAGE sql AS 'SELECT count(*) FROM c'",
    ] {
        assert_eq!(code(&core, &mut s, sql), "ok", "{sql}");
    }
    assert_eq!(
        run(&core, &mut s, "SELECT \"user\" FROM c ORDER BY id"),
        rows(&[&["SENT_B"], &["SENT_A"]])
    );
}

/// `s.t` とトリガ関数を作り、`WHEN` の条件ごとに `CREATE TRIGGER` の結果を返す。
fn trigger_when_codes(label: &str, conditions: &[&str]) -> Vec<String> {
    let (core, _g, mut s) = world(label);
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, \"user\" TEXT, plain_w TEXT)",
        "CREATE FUNCTION tg() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'",
    ] {
        assert_eq!(code(&core, &mut s, sql), "ok", "{sql}");
    }
    conditions
        .iter()
        .enumerate()
        .map(|(i, when)| {
            let sql = format!(
                "CREATE TRIGGER t{i} BEFORE INSERT ON s.t FOR EACH ROW WHEN ({when}) \
                 EXECUTE FUNCTION tg()"
            );
            code(&core, &mut s, &sql)
        })
        .collect()
}

/// 自テナントの SCHEMA の表のトリガでも、`WHEN` の値は拒否する。
// tracked: #3534
#[test]
fn trigger_when_rejects_the_value() {
    let conditions = [
        "NEW.user = 'x'",
        "NEW.user = current_user",
        "NEW.user IS DISTINCT FROM user",
        "user = 'x'",
    ];
    assert_eq!(
        trigger_when_codes("sql4609-when", &conditions),
        ["ok", "0A000", "0A000", "0A000"]
    );
}

/// `WHEN` の修飾なしの列は、引用付きの語でも普通の名前と同じに拒否する。
// intentional: docs/design/trigger-execution-model.md
#[test]
fn trigger_when_rejects_unqualified_columns() {
    let conditions = ["\"user\" = 'x'", "plain_w = 'x'"];
    assert_eq!(
        trigger_when_codes("sql4609-when-columns", &conditions),
        ["0A000", "0A000"]
    );
}

/// 名前の位置の裸の語は、普通の名前と同じに受理する（以前から動いていた文を変えない）。
// tracked: #3534
#[test]
fn bare_words_in_name_positions_behave_like_ordinary_names() {
    let statements = [
        "CREATE TABLE c ({w} TEXT, id BIGINT PRIMARY KEY, b TEXT, UNIQUE (b, {w}))",
        "INSERT INTO c (id, {w}, b) VALUES (1, 'x', 'p') USING OPERATION_ID 'n1'",
        "SELECT c.{w} FROM c",
        "SELECT {w}.id FROM c {w}",
        "SELECT {w}.id FROM c AS {w} WHERE {w}.id = 1",
        "SELECT id AS {w} FROM c",
        "UPDATE c SET {w} = 'z' WHERE id = 1 USING OPERATION_ID 'n2'",
        "INSERT INTO c (id, {w}) VALUES (1, 'y') ON CONFLICT (id) DO UPDATE \
         SET {w} = EXCLUDED.{w} USING OPERATION_ID 'n3'",
        "WITH {w} AS (SELECT id FROM c) SELECT id FROM {w}",
        "WITH q ({w}) AS (SELECT id FROM c) SELECT q.{w} FROM q",
        "SELECT q.{w} FROM (SELECT id FROM c) AS q({w})",
        "SELECT id, row_number() OVER {w} FROM c WINDOW {w} AS (ORDER BY id) LIMIT 5",
        "ALTER TABLE c RENAME COLUMN {w} TO other",
        "ALTER TABLE c RENAME COLUMN other TO {w}",
        "ALTER TABLE c ALTER COLUMN {w} SET DEFAULT 'q'",
        "CREATE VIEW v ({w}) AS SELECT id FROM c",
        "SELECT v.{w} FROM v",
        "CREATE VIEW v2 AS SELECT upper(b) AS {w} FROM c",
        "SELECT v2.{w} FROM v2",
        "CREATE VIEW v3 AS SELECT count(*) AS {w} FROM c",
        "SELECT v3.{w} FROM v3",
        "CREATE VIEW v4 AS SELECT id, b FROM c {w} ORDER BY id LIMIT 3",
        "SELECT id FROM v4",
        "CREATE TABLE {w} (id BIGINT PRIMARY KEY, x TEXT)",
        "INSERT INTO {w} (id, x) VALUES (1, 'a') USING OPERATION_ID 'n4'",
        "SELECT x FROM {w}",
        "SELECT id FROM public.{w}",
        "SELECT {w}.x FROM {w} JOIN c ON {w}.id = c.id",
        "UPDATE {w} SET x = 'b' WHERE id = 1 USING OPERATION_ID 'n5'",
        "CREATE INDEX i ON {w} (x)",
        "DELETE FROM {w} WHERE id = 1 USING OPERATION_ID 'n6'",
        "TRUNCATE {w}",
        "DROP TABLE {w}",
        "CREATE INDEX {w} ON c (id)",
        "DROP INDEX {w}",
        "CREATE POLICY {w} ON c USING (id > 0)",
        "CREATE SEQUENCE {w}",
        "DROP SEQUENCE {w}",
        "CREATE TYPE {w} AS ENUM ('a')",
        "CREATE SCHEMA {w}",
        "CREATE TABLE ct ({w}) AS SELECT id FROM c USING OPERATION_ID 'n7'",
        "SELECT ct.{w} FROM ct",
        "CREATE TABLE r ({w} BIGINT PRIMARY KEY)",
        "CREATE TABLE fk (id BIGINT PRIMARY KEY, a BIGINT DEFAULT 1 REFERENCES r ({w}))",
        "CREATE TABLE fc (id BIGINT PRIMARY KEY, a BIGINT DEFAULT 1 CONSTRAINT {w} REFERENCES r ({w}))",
        "CREATE FUNCTION {w}(a INTEGER) RETURNS INTEGER AS a",
        "SELECT {w}(1)",
        "SELECT {w}(1) FROM c",
    ];
    let observe = |word: &str| -> Vec<String> {
        let (core, _g) = new_core(&format!("sql4609-names-{word}"));
        let mut s = session_for("alice");
        s.set_session_user("login_u");
        statements
            .iter()
            .map(|t| run(&core, &mut s, &t.replace("{w}", word)).replace(word, "?"))
            .collect()
    };
    let plain = observe("plain_w");
    for (sql, got) in statements.iter().zip(&plain) {
        assert!(got.get(5..6) != Some("|"), "control: {sql}: {got}");
    }
    for word in WORDS {
        for ((sql, got), want) in statements.iter().zip(&observe(word)).zip(&plain) {
            assert_eq!(got, want, "{word}: {sql}");
        }
    }
}

/// 既定の列名は語そのもの。式の中では PG17 と同じ規則（CAST は中の式、CASE は ELSE から決める）。
#[test]
fn default_column_names_follow_the_word() {
    use engine::sql::exec::ColumnMeta;
    let (core, _g, mut s) = world("sql4609-names-default");
    for word in WORDS {
        for (item, want) in [
            ("{w}", word),
            ("({w})", word),
            ("{w}::text", word),
            ("CAST({w} AS text)", word),
            ("CASE WHEN id = 1 THEN 'a' ELSE {w} END", word),
            ("CASE WHEN id = 1 THEN 'a' ELSE upper({w}) END", "upper"),
            ("CASE WHEN id = 1 THEN {w} END", "case"),
            ("coalesce({w}, 'n')", "coalesce"),
            ("{w} || 'x'", "?column?"),
        ] {
            let sql = format!("SELECT {} FROM c", item.replace("{w}", word));
            let Ok(SqlOutcome::Query(q)) = core.execute_sql_in_session(&ctx("alice"), &mut s, &sql)
            else {
                panic!("{sql}");
            };
            let name = match q.columns.first() {
                Some(ColumnMeta::Computed { name, .. } | ColumnMeta::Scalar { name, .. }) => name,
                other => panic!("{sql}: {other:?}"),
            };
            assert_eq!(name, want, "{sql}");
        }
    }
}

/// 引用付きの列名は定義の文脈で列参照のまま保存され、再読込後も同じ列を読む。
#[test]
fn quoted_columns_stay_usable_in_definitions() {
    let (core, _g, mut s) = world("sql4609-definitions");
    for sql in [
        "ALTER TABLE c ADD CHECK (\"user\" <> 'x')",
        "CREATE POLICY p ON c USING (\"user\" <> 'x')",
        "CREATE INDEX i ON c (lower(\"user\"))",
        "CREATE INDEX ip ON c (id) WHERE \"user\" = 'SENT_A'",
        "CREATE VIEW v1 AS SELECT id FROM c WHERE \"user\" = 'SENT_A'",
        "CREATE TABLE g (id BIGINT PRIMARY KEY, \"user\" TEXT, \
         t TEXT GENERATED ALWAYS AS (upper(\"user\")) STORED)",
        "INSERT INTO g (id, \"user\") VALUES (1, 'ab') USING OPERATION_ID 'g1'",
    ] {
        assert_eq!(code(&core, &mut s, sql), "ok", "{sql}");
    }
    assert_eq!(run(&core, &mut s, "SELECT t FROM g"), rows(&[&["AB"]]));
    assert_eq!(run(&core, &mut s, "SELECT id FROM v1"), ids(&[2]));
    assert_eq!(
        code(
            &core,
            &mut s,
            "INSERT INTO c (id, \"user\") VALUES (3, 'x') USING OPERATION_ID 'g2'"
        ),
        "23514"
    );
}

/// 値は `$n` と併用できる。
#[test]
fn values_combine_with_parameters() {
    let (core, _g, mut s) = world("sql4609-params");
    for (sql, want) in [
        (
            "SELECT k FROM d WHERE current_user = 'login_u' AND k = $1",
            ids(&[1]),
        ),
        (
            "SELECT k FROM d WHERE x = current_user AND k = $1",
            ids(&[1]),
        ),
        (
            "SELECT k FROM d WHERE x = current_user OR x = $1",
            ids(&[1]),
        ),
        (
            "SELECT current_user FROM d WHERE k = $1",
            rows(&[&["login_u"]]),
        ),
    ] {
        let got = core
            .parse_sql_prepared(sql)
            .and_then(|p| core.bind_prepared(&p, &[Some(b"1".to_vec())]))
            .and_then(|p| core.execute_parsed_in_session(&ctx("alice"), &mut s, &p));
        assert_eq!(verdict(&got), want, "{sql}");
    }
    // `$n` の型は列から決めるため、値と直接比べる形は `current_schema() = $1` と同じく受理しない。
    // tracked: #3534
    for sql in [
        "SELECT k FROM d WHERE current_user = $1",
        "SELECT k FROM d WHERE current_schema() = $1",
        "SELECT k FROM d WHERE current_user IS DISTINCT FROM $1",
    ] {
        let got = core
            .parse_sql_prepared(sql)
            .map(|_| ())
            .map_err(|e| e.wire_code());
        assert_eq!(got, Err("42601"), "{sql}");
    }
}

/// 列権限: 引用付きの列名を書き込み先にする文は、その列の読み取り権限を要求しない。
#[test]
fn quoted_write_targets_do_not_demand_column_reads() {
    let (core, _g, _s) = world("sql4609-privilege");
    let mut op = session_for("alice");
    assert_eq!(code(&core, &mut op, "CREATE ROLE adm"), "ok");
    assert_eq!(code(&core, &mut op, "CREATE ROLE writer"), "ok");
    let mut adm = session_for("alice");
    assert!(adm.bind_resolution_tenant("alice"));
    adm.bind_role_ids(1, 1);
    for sql in [
        "GRANT SELECT (id), UPDATE ON c TO writer",
        "GRANT INSERT ON c TO writer",
    ] {
        assert_eq!(code(&core, &mut adm, sql), "ok", "{sql}");
    }
    let mut writer = engine::sql::mode::SessionState::default();
    assert!(writer.bind_resolution_tenant("alice"));
    writer.bind_role_ids(2, 2);
    assert_eq!(code(&core, &mut writer, "SELECT \"user\" FROM c"), "42501");
    for sql in [
        "UPDATE c SET \"user\" = 'z' WHERE id = 1 USING OPERATION_ID 'p1'",
        "INSERT INTO c (id, \"user\") VALUES (9, 'z') USING OPERATION_ID 'p2'",
    ] {
        assert_eq!(code(&core, &mut writer, sql), "ok", "{sql}");
    }
}

/// 名前を持たないセッションは値を返さない。
// intentional: docs/design/role-privilege-model.md
#[test]
fn sessions_without_a_name_are_rejected() {
    let (core, _g, _s) = world("sql4609-anonymous");
    let mut anonymous = session_for("alice");
    for sql in ["SELECT current_user", "SELECT user FROM c"] {
        assert_eq!(code(&core, &mut anonymous, sql), "0A000", "{sql}");
    }
    assert_eq!(
        code(&core, &mut anonymous, "SELECT current_catalog FROM c"),
        "ok"
    );
}

/// ロール ID は空の DB では 1 始まりで採番される（`adm`=1・`member`=2・`r_two`=3）。`s` は `member` に束縛する。
fn role_world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard, SessionState) {
    let (core, g, _s) = world(label);
    let mut op = session_for("alice");
    for sql in ["CREATE ROLE adm", "CREATE ROLE member", "CREATE ROLE r_two"] {
        assert_eq!(code(&core, &mut op, sql), "ok", "{sql}");
    }
    let mut adm = session_for("alice");
    adm.bind_role_ids(1, 1);
    for sql in [
        "GRANT r_two TO member",
        "GRANT SELECT ON c TO member",
        "GRANT SELECT ON c TO r_two",
    ] {
        assert_eq!(code(&core, &mut adm, sql), "ok", "{sql}");
    }
    let mut s = session_for("alice");
    s.set_session_user("login_u");
    s.bind_role_ids(2, 2);
    (core, g, s)
}

// intentional: docs/design/role-privilege-model.md
#[test]
fn values_follow_set_role_rename_and_drop() {
    let (core, _g, mut s) = role_world("sql4609-roles");
    let sql = "SELECT current_user, session_user FROM c WHERE id = 1";
    assert_eq!(run(&core, &mut s, sql), rows(&[&["member", "member"]]));
    assert_eq!(code(&core, &mut s, "SET ROLE r_two"), "ok");
    assert_eq!(run(&core, &mut s, sql), rows(&[&["r_two", "member"]]));
    let mut admin = session_for("alice");
    assert_eq!(
        code(&core, &mut admin, "ALTER ROLE r_two RENAME TO r_new"),
        "ok"
    );
    assert_eq!(run(&core, &mut s, sql), rows(&[&["r_new", "member"]]));
    assert_eq!(code(&core, &mut s, "RESET ROLE"), "ok");
    assert_eq!(run(&core, &mut s, sql), rows(&[&["member", "member"]]));
    // 実在しないロールの文は入口で拒否する。値の解決がユーザー名へ代替しないことは
    // `core/schema_fn_scope.rs` の `a_missing_role_is_not_replaced_by_the_user_name` が確かめる。
    let mut ghost = session_for("alice");
    ghost.set_session_user("login_u");
    ghost.bind_role_ids(99, 99);
    for sql in ["SELECT current_user", "SELECT session_user"] {
        assert_eq!(code(&core, &mut ghost, sql), "42501", "{sql}");
    }
    // 語を名前に解かない文も、束縛ロールが実在する間だけ通る（ID 4 は次に作るロール）。
    assert_eq!(code(&core, &mut ghost, "SELECT current_catalog"), "42501");
    assert_eq!(code(&core, &mut admin, "CREATE ROLE leaving"), "ok");
    let mut leaving = session_for("alice");
    leaving.bind_role_ids(4, 4);
    assert_eq!(code(&core, &mut leaving, "SELECT current_catalog"), "ok");
    assert_eq!(code(&core, &mut admin, "DROP ROLE leaving"), "ok");
    assert_eq!(code(&core, &mut leaving, "SELECT current_catalog"), "42501");
}

/// 同じ準備済み文は実行のたびに現在のロールの値を返す。`DECLARE` は拒否してカーソルを残さない。
// tracked: #3534
#[test]
fn prepared_statements_follow_the_role_and_cursors_are_rejected() {
    let (core, _g, mut s) = role_world("sql4609-prepared");
    let mut txn = core.new_session_transaction();
    let sql = "SELECT current_user FROM c WHERE id = 1";
    let prepared = core.parse_sql_prepared(sql).expect("parse");
    for (role, want) in [("member", "member"), ("r_two", "r_two")] {
        assert_eq!(code(&core, &mut s, &format!("SET ROLE {role}")), "ok");
        let parsed = core.bind_prepared(&prepared, &[]).expect("bind");
        let got = core.execute_parsed_in_session(&ctx("alice"), &mut s, &parsed);
        assert_eq!(verdict(&got), rows(&[&[want]]), "{role}");
        let extended = wire_ext(&core, "alice", &mut s, &mut txn, sql);
        assert_eq!(verdict(&extended), rows(&[&[want]]), "{role}");
    }
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    for declare in [
        "DECLARE cur CURSOR FOR SELECT current_user FROM c",
        "DECLARE cur CURSOR WITH HOLD FOR SELECT id FROM c WHERE \"user\" <> user",
    ] {
        let got = tx_as(&core, "alice", &mut s, &mut txn, declare);
        assert!(
            verdict(&got).starts_with("0A000"),
            "{declare}: {}",
            verdict(&got)
        );
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        let fetch = tx_as(&core, "alice", &mut s, &mut txn, "FETCH 1 FROM cur");
        assert!(verdict(&fetch).starts_with("34000"), "{declare}");
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
    }
}

/// JOIN の一覧と条件・`IN`・`BETWEEN`・結合 DML の同じ準備済み文も、実行のたびに現在のロールの値を使う。
#[test]
fn prepared_joins_and_conditions_follow_the_role() {
    let (core, _g, mut s) = role_world("sql4609-prepared-shapes");
    let mut op = session_for("alice");
    for sql in [
        "INSERT INTO c (id, \"user\") VALUES (3, 'm'), (4, 'r') USING OPERATION_ID 'p1'",
        "INSERT INTO d (k, x) VALUES (3, 'member'), (4, 'r_two') USING OPERATION_ID 'p2'",
    ] {
        assert_eq!(code(&core, &mut op, sql), "ok", "{sql}");
    }
    let mut adm = session_for("alice");
    adm.bind_role_ids(1, 1);
    for sql in [
        "GRANT SELECT ON d TO member",
        "GRANT SELECT ON d TO r_two",
        "GRANT DELETE ON c TO r_two",
    ] {
        assert_eq!(code(&core, &mut adm, sql), "ok", "{sql}");
    }
    let prepare = |sql: &str| {
        core.parse_sql_prepared(sql)
            .and_then(|p| core.bind_prepared(&p, &[]))
            .expect("prepare")
    };
    let reads = [
        "SELECT current_user FROM c JOIN d ON c.id = d.k WHERE d.k = 3",
        "SELECT d.x FROM c JOIN d ON c.id = d.k WHERE d.x = current_user",
        "SELECT x FROM d WHERE x IN (current_user, 'zzz')",
        "SELECT x FROM d WHERE x BETWEEN current_user AND current_user",
    ]
    .map(|sql| (sql, prepare(sql)));
    let delete = prepare(
        "DELETE FROM c USING d WHERE c.id = d.k AND d.x = current_user USING OPERATION_ID 'p3'",
    );
    for role in ["member", "r_two"] {
        assert_eq!(code(&core, &mut s, &format!("SET ROLE {role}")), "ok");
        for (sql, parsed) in &reads {
            let got = core.execute_parsed_in_session(&ctx("alice"), &mut s, parsed);
            assert_eq!(verdict(&got), rows(&[&[role]]), "{role}: {sql}");
        }
    }
    // `member` の間に束縛した削除は、実行時の `r_two` の行だけを消す。
    let got = core.execute_parsed_in_session(&ctx("alice"), &mut s, &delete);
    assert!(got.is_ok(), "{}", verdict(&got));
    assert_eq!(
        run(&core, &mut op, "SELECT id FROM c ORDER BY id"),
        ids(&[1, 2, 3])
    );
}

/// 値は Bind ではなく Execute の時点で決まる。
#[test]
fn the_value_is_resolved_at_execute() {
    let (core, _g, mut s) = role_world("sql4609-execute-time");
    let sql = "SELECT current_user FROM c WHERE id = $1";
    let prepared = core.parse_sql_prepared(sql).expect("parse");
    let parsed = core
        .bind_prepared(&prepared, &[Some(b"1".to_vec())])
        .expect("bind");
    for (statement, want) in [("SET ROLE r_two", "r_two"), ("RESET ROLE", "member")] {
        assert_eq!(code(&core, &mut s, statement), "ok");
        let got = core.execute_parsed_in_session(&ctx("alice"), &mut s, &parsed);
        assert_eq!(verdict(&got), rows(&[&[want]]), "{statement}");
    }
}

/// 関数だけの文（`current_schema()` 等）も、束縛ロールが実在する間だけ通る。
#[test]
fn statements_without_the_words_still_need_the_role_to_exist() {
    let (core, _g, _s) = world("sql4609-lazy");
    let mut admin = session_for("alice");
    assert_eq!(code(&core, &mut admin, "CREATE ROLE leaving"), "ok");
    let mut s = session_for("alice");
    s.bind_role_ids(1, 1);
    let statements = [
        "SELECT current_schema()",
        "SELECT current_schema(), current_catalog",
    ];
    for sql in statements {
        assert_eq!(code(&core, &mut s, sql), "ok", "{sql}");
    }
    assert_eq!(code(&core, &mut admin, "DROP ROLE leaving"), "ok");
    for sql in statements
        .into_iter()
        .chain(["SELECT current_schema(), current_user"])
    {
        assert_eq!(code(&core, &mut s, sql), "42501", "{sql}");
    }
}

/// 文の先頭になれる語。PL/pgSQL の式の先頭では変数の名前になる。
const STATEMENT_HEADS: [&str; 49] = [
    "grant",
    "revoke",
    "drop",
    "set",
    "reset",
    "show",
    "begin",
    "start",
    "commit",
    "rollback",
    "abort",
    "end",
    "savepoint",
    "release",
    "fetch",
    "move",
    "close",
    "truncate",
    "analyze",
    "vacuum",
    "reindex",
    "refresh",
    "lock",
    "comment",
    "discard",
    "listen",
    "unlisten",
    "notify",
    "deallocate",
    "checkpoint",
    "cluster",
    "reassign",
    "security",
    "do",
    "call",
    "execute",
    "copy",
    "declare",
    "prepare",
    "create",
    "alter",
    "explain",
    "insert",
    "update",
    "delete",
    "merge",
    "table",
    "values",
    "with",
];

/// 文の先頭になれる語で始まる式でも、値の位置の裸の語は拒否し、同名の変数を読まない。
// tracked: #3534
#[test]
fn expressions_starting_with_a_statement_word_reject_the_value() {
    let (core, _g, mut s) = world("sql4609-heads");
    for head in STATEMENT_HEADS {
        for body in [
            "IF {h} = {v} THEN RETURN 'hit'; END IF; RETURN 'miss';",
            "RETURN {h} || {v};",
            "RETURN ({h} || {v});",
            "t := {h} || {v}; RETURN t;",
            "WHILE {h} = {v} LOOP RETURN 'x'; END LOOP; RETURN 'y';",
            "RAISE NOTICE '%', {h} || {v}; RETURN 'y';",
        ] {
            let create = |value: &str| {
                let body = body.replace("{h}", head).replace("{v}", value);
                format!(
                    "CREATE OR REPLACE FUNCTION f() RETURNS TEXT LANGUAGE plpgsql AS \
                     $f$ DECLARE \"{head}\" text := 'a'; \"user\" text := 'VAR'; t text; \
                     BEGIN {body} END $f$"
                )
            };
            for (value, want) in [("'x'", "ok"), ("\"user\"", "ok"), ("user", "0A000")] {
                let sql = create(value);
                assert_eq!(code(&core, &mut s, &sql), want, "{sql}");
            }
        }
    }
}

/// `PERFORM` の `FROM` の後は表の名前で、式の裸の語は値として拒否する。
// tracked: #3534
#[test]
fn perform_reads_the_table_and_rejects_the_value() {
    for name in ["plain_w"].into_iter().chain(WORDS) {
        let (core, _g) = new_core(&format!("sql4609-perform-{name}"));
        let mut s = session_for("alice");
        for sql in [
            "CREATE TABLE \"{n}\" (id BIGINT PRIMARY KEY, x TEXT)",
            "DO $$ BEGIN PERFORM id FROM {n}; END $$",
            "DO $$ BEGIN PERFORM id FROM {n} WHERE x = 'q'; END $$",
            "DO $$ BEGIN PERFORM {n}.id FROM {n}; END $$",
            "DO $$ BEGIN PERFORM count(*) FROM {n} a JOIN {n} b ON a.id = b.id; END $$",
        ] {
            let sql = sql.replace("{n}", name);
            assert_eq!(code(&core, &mut s, &sql), "ok", "{sql}");
        }
    }
    let (core, _g, mut s) = world("sql4609-perform-value");
    for word in WORDS {
        for sql in [
            "DO $$ BEGIN PERFORM {w} FROM c; END $$",
            "DO $$ BEGIN PERFORM {w}; END $$",
            "DO $$ BEGIN PERFORM id FROM c WHERE \"user\" = {w}; END $$",
            "DO $$ BEGIN PERFORM id FROM c WHERE \"user\" IS DISTINCT FROM {w}; END $$",
        ] {
            let sql = sql.replace("{w}", word);
            assert_eq!(code(&core, &mut s, &sql), "0A000", "{sql}");
        }
    }
}

/// 再送の判定は送られた文で行うため、`SET ROLE` の後の同じ文も再送になり、最初の値を保つ。
#[test]
fn a_replay_after_set_role_keeps_the_first_value() {
    let (core, _g, mut s) = role_world("sql4609-replay-role");
    let mut op = session_for("alice");
    op.bind_role_ids(1, 1);
    for sql in ["GRANT INSERT ON c TO member", "GRANT INSERT ON c TO r_two"] {
        assert_eq!(code(&core, &mut op, sql), "ok", "{sql}");
    }
    let insert = |op: &str| {
        format!(
            "INSERT INTO c (id, \"user\") SELECT 70, current_user FROM c WHERE id = 1 \
             USING OPERATION_ID '{op}'"
        )
    };
    let read = "SELECT \"user\" FROM c WHERE id = 70";
    assert_eq!(code(&core, &mut s, &insert("role-1")), "ok");
    assert_eq!(run(&core, &mut s, read), rows(&[&["member"]]));
    assert_eq!(code(&core, &mut s, "SET ROLE r_two"), "ok");
    assert_eq!(code(&core, &mut s, "SELECT current_user FROM c"), "ok");
    assert_eq!(code(&core, &mut s, &insert("role-1")), "23505");
    assert_eq!(run(&core, &mut s, read), rows(&[&["member"]]));
}
