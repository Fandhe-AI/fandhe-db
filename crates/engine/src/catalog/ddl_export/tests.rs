//! 書き出しのクォート・分類・内部キー変換の単体テスト（RECOVER-16 (1)。親: [`super`]）。
//! カタログ全体の往復は `tests/table_rls/logical_dump_schema.rs` が検査する。

use super::quote::{bare_qualified, ident, literal, quote_legacy_bool_columns, Namer};
use super::table::matview_body_for_restore;
use super::*;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use std::convert::Infallible;

type Err0 = SchemaDdlError<Infallible>;

fn unsupported_kind<T: std::fmt::Debug>(r: Result<T, Err0>) -> &'static str {
    match r {
        Err(SchemaDdlError::Unsupported(u)) => u.kind,
        other => panic!("expected Unsupported, got {other:?}"),
    }
}

#[test]
fn identifiers_are_always_double_quoted() {
    assert_eq!(ident::<Infallible>("items").expect("plain"), "\"items\"");
    assert_eq!(
        ident::<Infallible>("Mixed_9").expect("mixed"),
        "\"Mixed_9\""
    );
}

#[test]
// intentional: docs/design/datetime-scalar-functions.md
fn identifiers_the_lexer_cannot_read_back_are_refused() {
    // 二重引用符・空白・記号・予約語は、連結せず拒否する。
    for bad in [
        "a\"b", "a b", "a-b", "", "a.b", "a;b", "select", "ORDER", "a\0b", "1abc", "名前",
    ] {
        assert_eq!(
            unsupported_kind(ident::<Infallible>(bad)),
            "identifier",
            "{bad:?}"
        );
        assert!(bare_qualified::<Infallible>(bad, "t").is_err(), "{bad:?}");
        assert!(bare_qualified::<Infallible>("app", bad).is_err(), "{bad:?}");
    }
}

/// 真偽の定数・`NULL` 等と同じ綴りの名前は、引用すれば名前として読み戻せる（Issue #4620）。SCHEMA の中では、
/// `CREATE` が拒否する語だけを、その語を示して拒否する。復元できないダンプを書かないための拒否で、fail-closed の弁。
#[test]
// intentional: docs/design/logical-dump.md
fn literal_words_are_exported_as_names() {
    for name in ["null", "Default", "true", "FALSE", "array"] {
        assert_eq!(
            ident::<Infallible>(name).expect("ident"),
            format!("\"{name}\"")
        );
        assert_eq!(
            bare_qualified::<Infallible>(name, "t").expect("schema"),
            format!("{name}.t")
        );
    }
    assert_eq!(
        bare_qualified::<Infallible>("app", "true").expect("name"),
        "app.true"
    );
    for (name, word) in [("null", "NULL"), ("Default", "DEFAULT"), ("copy", "COPY")] {
        match bare_qualified::<Infallible>("app", name) {
            Err(SchemaDdlError::Unsupported(u)) => {
                assert_eq!(u.kind, "schema-scoped name");
                assert!(
                    u.reason.contains(&format!("SQL word {word},")),
                    "{}",
                    u.reason
                );
            }
            other => panic!("expected Unsupported, got {other:?}"),
        }
    }
}

/// 日時の語と同じ綴りの名前は、引用すれば名前として読み戻せる（SQL-37 のポインタ）。
#[test]
fn time_words_are_exported_as_names() {
    for name in ["current_date", "localtime"] {
        assert_eq!(
            ident::<Infallible>(name).expect("ident"),
            format!("\"{name}\"")
        );
    }
}

#[test]
fn string_literals_double_single_quotes_and_refuse_nul() {
    assert_eq!(literal::<Infallible>("it's").expect("lit"), "'it''s'");
    assert_eq!(literal::<Infallible>("a\\b\"c").expect("lit"), "'a\\b\"c'");
    // 注入を試みる値は 1 個のリテラルに閉じ込められる。
    let evil = "x'); DROP TABLE t; --";
    let rendered = literal::<Infallible>(evil).expect("lit");
    assert_eq!(rendered, "'x''); DROP TABLE t; --'");
    assert!(unsupported_kind(literal::<Infallible>("a\0b")).starts_with("literal"));
}

fn namer() -> Namer {
    let mut n = Namer::default();
    n.schemas.insert(7, "app".to_string());
    n
}

#[test]
fn relation_keys_render_as_public_or_schema_qualified_names() {
    let n = namer();
    assert_eq!(
        n.qualified::<Infallible>("items").expect("ok"),
        Some("\"items\"".to_string())
    );
    assert_eq!(
        n.qualified::<Infallible>("#7.items").expect("ok"),
        Some("app.items".to_string())
    );
    // 選択したテナントの SCHEMA に無い内部 ID は他テナントのもの: 黙って対象外にする。
    assert_eq!(n.qualified::<Infallible>("#8.items").expect("ok"), None);
    assert!(unsupported_kind(n.qualified_required::<Infallible>("#8.items")) == "relation");
    assert!(n.qualified::<Infallible>("bad key").is_err());
}

#[test]
fn sequence_args_are_bare_names_and_other_tenants_are_skipped() {
    let n = namer();
    assert_eq!(
        n.sequence_arg::<Infallible>("q").expect("ok"),
        Some("q".to_string())
    );
    assert_eq!(
        n.sequence_arg::<Infallible>("#7.q").expect("ok"),
        Some("app.q".to_string())
    );
    assert_eq!(n.sequence_arg::<Infallible>("#8.q").expect("ok"), None);
}

#[test]
fn internal_keys_in_stored_bodies_become_qualified_names() {
    let n = namer();
    let out = n
        .externalize::<Infallible>("view", "SELECT a FROM \"#7.items\" WHERE b = '\"#7.x\"'")
        .expect("rewrite");
    // 文字列リテラルの中は書き換えない。
    assert_eq!(out, "SELECT a FROM app.items WHERE b = '\"#7.x\"'");
    assert_eq!(
        n.externalize::<Infallible>("view", "SELECT 1").expect("ok"),
        "SELECT 1"
    );
    // 他テナントの内部 ID・壊れたキーは戻せない。
    for bad in ["SELECT a FROM \"#9.items\"", "SELECT a FROM \"#7.items"] {
        assert!(n.externalize::<Infallible>("view", bad).is_err(), "{bad}");
    }
}

/// 以前の版は列 `"true"`・`"false"` を引用なしで保存した。裸のまま書くと復元先で真偽の定数になり、ポリシーや
/// ビューの条件が黙って変わるので、今の版が列と読む語だけを引用して書く（Issue #4620）。
#[test]
fn legacy_bool_columns_are_quoted_and_literals_are_kept() {
    use crate::sql::lexer::StoredText::{Check, Expression, ViewBody};
    let bool_mark = crate::sql::lexer::STORED_BODY_BOOL_LITERAL_MARKER;
    let row_mark = crate::sql::lexer::STORED_BODY_ROW_LITERAL_MARKER;
    let quoted = |sql: &str, kind| {
        quote_legacy_bool_columns::<Infallible>("policy", sql, kind).expect("quote")
    };
    for kind in [Expression, Check] {
        for (stored, written) in [
            ("(true, a) = (true, 1)", "(\"true\", a) = (\"true\", 1)"),
            ("(true, a) < (6, 9)", "(\"true\", a) < (6, 9)"),
            (
                "(a, FALSE) IN ((1, 5), (2, 6))",
                "(a, \"FALSE\") IN ((1, 5), (2, 6))",
            ),
            // 文字列・引用済みの列は数えず、同じ文の中の定数は裸のまま残す。
            (
                "s = 'true' AND \"true\" = 1 AND (b, a) = (true, 1) AND (true, a) = (5, 1)",
                "s = 'true' AND \"true\" = 1 AND (b, a) = (true, 1) AND (\"true\", a) = (5, 1)",
            ),
        ] {
            assert_eq!(quoted(stored, kind), written, "{stored}");
        }
        // いまの版の綴り（引用付きの列と、括弧で囲んだ定数）は変えない。
        for same in [
            "((true), a) = ((true), 1)",
            "(\"true\", a) = (\"true\", 1)",
            "(b, a) = (true, 1)",
            "a = 1 OR FALSE",
        ] {
            assert_eq!(quoted(same, kind), same);
        }
    }
    let view = "SELECT id FROM \"#7.true\" WHERE";
    for (stored, written) in [
        (format!("{view} true"), format!("{view} \"true\"")),
        (
            format!("{view} (true, a) = (true, 1)"),
            format!("{view} (\"true\", a) = (\"true\", 1)"),
        ),
        // 名前の位置の引用付きの語（別名・表名・修飾名）は、裸の語の番号に入れない。
        (
            format!(
                "{bool_mark}SELECT b AS \"true\", s AS \"false\" FROM \"true\" WHERE false OR (true, a) < (5, 1)"
            ),
            format!(
                "{bool_mark}SELECT b AS \"true\", s AS \"false\" FROM \"true\" WHERE false OR (\"true\", a) < (5, 1)"
            ),
        ),
        (
            format!("{view} t.true = 1 AND (t.true, a) = (1, 1) AND (true, a) = (5, 1)"),
            format!("{view} t.true = 1 AND (t.true, a) = (1, 1) AND (\"true\", a) = (5, 1)"),
        ),
        (
            format!("{bool_mark}{view} (true, a) < (5, 1) OR false"),
            format!("{bool_mark}{view} (\"true\", a) < (5, 1) OR false"),
        ),
    ] {
        assert_eq!(quoted(&stored, ViewBody), written, "{stored}");
    }
    for same in [
        format!("{bool_mark}{view} true"),
        format!("{row_mark}{view} (true, a) = (true, 1)"),
        format!("{view} \"true\""),
    ] {
        assert_eq!(quoted(&same, ViewBody), same);
    }
}

/// マテリアライズド VIEW の保存本文の裸の `user`・`current_date` 等は列名。内部の印を外して書くとき、作り直しで
/// 値になる語だけを引用する（Issue #4620）。日時の語が裸で残る本文は、引用を落として保存した以前の版のもの。
#[test]
fn marked_matview_bodies_quote_names_that_would_become_values() {
    let mark = crate::sql::lexer::STORED_BODY_BOOL_LITERAL_MARKER;
    for (stored, written) in [
        (
            "SELECT user FROM \"#7.t\" WHERE (a = 1 OR FALSE)",
            "SELECT \"user\" FROM \"#7.t\" WHERE (a = 1 OR FALSE)",
        ),
        (
            "SELECT current_date FROM t WHERE (a = 1 OR FALSE)",
            "SELECT \"current_date\" FROM t WHERE (a = 1 OR FALSE)",
        ),
        (
            "SELECT user, current_date FROM t WHERE (localtime = 'user' OR FALSE)",
            "SELECT \"user\", \"current_date\" FROM t WHERE (\"localtime\" = 'user' OR FALSE)",
        ),
    ] {
        let body = matview_body_for_restore(&format!("{mark}{stored}"));
        assert_eq!(body.as_deref(), Some(written), "{stored}");
    }
}

#[test]
fn storage_tables_are_classified_and_unknown_ones_fail_closed() {
    for known in [
        "catalog",
        "sequences",
        "user_rows/t",
        "user_uniq/t",
        "key_index/t/i",
        "key_index_rev/t/i",
        "matview_rows/m",
        "matview_rows/m/1",
        "matview_generation_entities",
        "matview_legacy_attributions",
        "matview_unique_validity",
        "matview_materialization_marks",
        "matview_cleanup_requests",
        "op_ledger",
        "oid_ledger_forward",
        "oid_ledger_reverse",
        "oid_ledger_scope",
        "restore_generation",
        "oid_floor_state",
        "oid_floor_carried",
    ] {
        assert!(classify_redb_table(known).is_some(), "{known}");
    }
    assert_eq!(
        classify_redb_table("catalog"),
        Some(RedbTableClass::SchemaCatalog)
    );
    assert_eq!(classify_redb_table("rows"), Some(RedbTableClass::NotSchema));
    assert_eq!(classify_redb_table("mystery_catalog"), None);
    // 先頭一致の接頭辞は区切り `/` まで含めて一致させる（`user_rowsX` は未知）。
    assert_eq!(classify_redb_table("user_rowsX"), None);
}

#[test]
fn an_unclassified_storage_table_fails_the_dump_without_emitting_anything() {
    let path = unique_db_path("ddl-export-unknown-table");
    let _guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open");
    {
        let w = storage.db().begin_write().expect("begin");
        {
            #[allow(clippy::disallowed_methods)]
            let mut t = w
                .open_table(redb::TableDefinition::<&str, u64>::new(
                    "future_catalog_kind",
                ))
                .expect("open");
            t.insert("k", 1).expect("insert");
        }
        w.commit().expect("commit");
    }
    let mut emitted = 0;
    let r = storage.export_schema_ddl(&SchemaDdlScope::shared_only(), |_| {
        emitted += 1;
        Ok::<(), Infallible>(())
    });
    assert_eq!(unsupported_kind(r), "catalog");
    assert_eq!(emitted, 0, "classification runs before the first statement");
}

#[test]
fn every_catalog_and_non_schema_table_name_is_unique() {
    for n in SCHEMA_CATALOG_TABLES {
        assert!(!NOT_SCHEMA_TABLES.contains(n), "{n} is in both lists");
    }
}

#[test]
fn scope_constructors_describe_the_selection() {
    let s = SchemaDdlScope::shared_and_tenant("t1");
    assert!(s.includes_shared());
    assert_eq!(s.tenant(), Some("t1"));
    let s = SchemaDdlScope::shared_only();
    assert!(s.includes_shared() && s.tenant().is_none());
    let s = SchemaDdlScope::tenant_only("t2");
    assert!(!s.includes_shared() && s.tenant() == Some("t2"));
}

#[test]
fn an_invalid_tenant_is_rejected_before_reading_the_catalog() {
    let path = unique_db_path("ddl-export-bad-tenant");
    let _guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open");
    let r = storage.export_schema_ddl(&SchemaDdlScope::shared_and_tenant(""), |_| {
        Ok::<(), Infallible>(())
    });
    assert!(matches!(r, Err(SchemaDdlError::Catalog(_))));
}

#[test]
// intentional: docs/design/foreign-key.md
fn foreign_key_statement_lists_every_option_and_never_concatenates_raw_names() {
    use crate::catalog::{
        ForeignKeyDef, ForeignKeyDeferrability, ForeignKeyMatch, ReferentialAction,
    };
    let path = unique_db_path("ddl-export-fk-render");
    let _guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open");
    let rt = storage.db().begin_read().expect("read");
    let scope = SchemaDdlScope::shared_only();
    let ctx = Ctx {
        rt: &rt,
        scope: &scope,
        namer: namer(),
    };
    let fk = ForeignKeyDef::new(
        vec!["pid".to_string()],
        "parents".to_string(),
        vec!["pk".to_string()],
        ReferentialAction::Cascade,
        ReferentialAction::SetNull,
    )
    .with_name("fk_child_parent".to_string())
    .with_options(
        ForeignKeyMatch::Full,
        ForeignKeyDeferrability::DeferrableInitiallyDeferred,
    );
    let sql =
        table::render_foreign_key::<Infallible>(&ctx, "#7.child", &fk, false).expect("render");
    assert_eq!(
        sql,
        "ALTER TABLE app.child ADD CONSTRAINT \"fk_child_parent\" FOREIGN KEY (\"pid\") \
         REFERENCES \"parents\" (\"pk\") MATCH FULL ON DELETE CASCADE ON UPDATE SET NULL \
         DEFERRABLE INITIALLY DEFERRED"
    );
    // `RESTRICT` は必ず描画する（落とすと復元後に遅延できる `NO ACTION` へ化ける）。
    let restrict = ForeignKeyDef::new(
        vec!["pid".to_string()],
        "parents".to_string(),
        vec!["pk".to_string()],
        ReferentialAction::Restrict,
        ReferentialAction::Restrict,
    )
    .with_name("fk_r".to_string())
    .with_options(
        ForeignKeyMatch::Simple,
        ForeignKeyDeferrability::DeferrableInitiallyImmediate,
    );
    let sql =
        table::render_foreign_key::<Infallible>(&ctx, "child", &restrict, false).expect("render");
    assert!(
        sql.ends_with("ON DELETE RESTRICT ON UPDATE RESTRICT DEFERRABLE INITIALLY IMMEDIATE"),
        "{sql}"
    );
    // 参照先が暗黙 id（旧方式の表）の外部キーは戻せない。
    let to_id = ForeignKeyDef::new(
        vec!["pid".to_string()],
        "parents".to_string(),
        vec!["id".to_string()],
        ReferentialAction::NoAction,
        ReferentialAction::NoAction,
    )
    .with_name("fk2".to_string());
    assert!(to_id.references_parent_id());
    assert_eq!(
        unsupported_kind(table::render_foreign_key::<Infallible>(
            &ctx, "child", &to_id, true
        )),
        "foreign key"
    );
    // 採番方式の親（疑似列なし）の宣言済み `id` 列への参照は通常の列参照として戻せる（Issue #3178）。
    let sql =
        table::render_foreign_key::<Infallible>(&ctx, "child", &to_id, false).expect("render");
    assert!(sql.contains("REFERENCES \"parents\" (\"id\")"), "{sql}");
}

/// ダンプのうち `CREATE TYPE` の文だけ（出力順のまま）。
fn enum_statements(dump: &[String]) -> Vec<String> {
    dump.iter()
        .filter(|s| s.starts_with("CREATE TYPE "))
        .cloned()
        .collect()
}

fn dump_sql(s: &Storage, scope: &SchemaDdlScope) -> Result<Vec<String>, Err0> {
    let mut v = Vec::new();
    s.export_schema_ddl(scope, |st| {
        v.push(st.sql.to_string());
        Ok::<(), Infallible>(())
    })?;
    Ok(v)
}

/// 1 つの文の定義は、倍精度の指示、型付きの計算の印の順に、それぞれ元の並びで出る（Issue #4647）。
#[test]
fn directives_precede_typed_marks() {
    let mut seen = Vec::new();
    let mut sink = |st: &DdlStatement<'_>| {
        seen.push((st.section, st.kind, st.sql.to_string()));
        Ok::<(), Infallible>(())
    };
    let mut out = Emitter {
        sink: &mut sink,
        count: 0,
    };
    let index = |name: &str| ArithTarget::Index { name: name.into() };
    let post = DdlSection::PostData;
    let definitions = [
        (ExprArith::Typed, index("a")),
        (ExprArith::Float, index("b")),
        (ExprArith::Typed, index("c")),
        (ExprArith::Float, index("d")),
    ];
    emit_arithmetic(&mut out, post, &definitions).expect("emit");
    assert_eq!(out.count, 4);
    let float = |n: &str| {
        let sql = format!("RESTORE ARITHMETIC FLOAT FOR INDEX \"{n}\"");
        (post, DdlObjectKind::Arithmetic, sql)
    };
    let typed = |n: &str| {
        let sql = format!("-- @typed INDEX \"{n}\"");
        (post, DdlObjectKind::TypedMark, sql)
    };
    assert_eq!(seen, [float("b"), float("d"), typed("a"), typed("c")]);
}

/// カタログ表へ直接 1 行書く（SQL では SCHEMA 配下に作れない種別の行を再現する試験専用）。
fn inject(storage: &Storage, table: &str, key: &str, value: &[u8]) {
    let w = storage.db().begin_write().expect("begin");
    {
        #[allow(clippy::disallowed_methods)]
        let mut t = w
            .open_table(redb::TableDefinition::<&str, &[u8]>::new(table))
            .expect("open");
        t.insert(key, value).expect("insert");
    }
    w.commit().expect("commit");
}

/// SCHEMA 配下の matview（Issue #3287）・ENUM は持ち主のスコープにだけ現れ、他テナントの
/// ダンプには影響しない。持ち主のダンプは、読めない定義を黙って落とさず失敗する。
#[test]
fn matviews_and_enums_are_scoped_by_owner_and_never_leak_across_tenants() {
    let path = unique_db_path("ddl-export-scoped-kinds");
    let _guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open");
    storage.create_schema("tenant-a", "a_s", false).expect("a");
    storage.create_schema("tenant-b", "b_s", false).expect("b");
    let id_a = storage
        .schema_id("tenant-a", "a_s")
        .expect("id")
        .expect("some");
    let id_b = storage
        .schema_id("tenant-b", "b_s")
        .expect("id")
        .expect("some");
    let scopes = [
        SchemaDdlScope::shared_only(),
        SchemaDdlScope::shared_and_tenant("tenant-a"),
        SchemaDdlScope::tenant_only("tenant-a"),
    ];
    let before: Vec<_> = scopes
        .iter()
        .map(|s| dump_sql(&storage, s).expect("baseline"))
        .collect();
    // テナント B にだけ、SCHEMA 配下の matview と ENUM（中身は他テナントには読まれない）を置く。
    inject(&storage, "materialized_views", &format!("#{id_b}.mv"), b"x");
    inject(&storage, "enum_types", &format!("#{id_b}.en"), b"x");
    for (s, b) in scopes.iter().zip(&before) {
        assert_eq!(&dump_sql(&storage, s).expect("unchanged by tenant-b"), b);
    }
    // 持ち主の B のダンプは、読めない定義を黙って落とさず失敗する（SCHEMA 配下の matview は
    // 定義を decode して書き出す対象のため、壊れた blob は破損として全体失敗になる）。
    assert!(dump_sql(&storage, &SchemaDdlScope::tenant_only("tenant-b")).is_err());
    // A 自身の SCHEMA 配下の matview も黙って落とさない。
    inject(&storage, "materialized_views", &format!("#{id_a}.mv"), b"x");
    assert!(dump_sql(&storage, &SchemaDdlScope::tenant_only("tenant-a")).is_err());
    // 共有分だけの書き出しは、テナント固有の行に影響されない。
    dump_sql(&storage, &SchemaDdlScope::shared_only()).expect("shared only");
}

/// SCHEMA 配下の ENUM 型は `CREATE TYPE <schema>.<name>` として出る（Issue #3288）。共有の型と並べて、
/// 共有が先・SCHEMA 配下は描画名順に出し、他テナントの型は別テナントのダンプに現れない。
#[test]
fn schema_scoped_enum_types_are_exported_as_qualified_names_without_leaking() {
    let path = unique_db_path("ddl-export-schema-enum");
    let _guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open");
    storage.create_schema("tenant-a", "a_s", false).expect("a");
    storage.create_schema("tenant-b", "b_s", false).expect("b");
    let id_a = storage
        .schema_id("tenant-a", "a_s")
        .expect("id")
        .expect("some");
    let id_b = storage
        .schema_id("tenant-b", "b_s")
        .expect("id")
        .expect("some");
    let labels = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    storage
        .create_enum_type("shared_mood", labels(&["x"]))
        .expect("shared");
    storage
        .create_enum_type(&format!("#{id_a}.zeta"), labels(&["a", "b"]))
        .expect("a zeta");
    storage
        .create_enum_type(&format!("#{id_a}.alpha"), labels(&["it's"]))
        .expect("a alpha");
    storage
        .create_enum_type(&format!("#{id_b}.secret"), labels(&["s"]))
        .expect("b");
    let a = dump_sql(&storage, &SchemaDdlScope::shared_and_tenant("tenant-a")).expect("dump a");
    assert_eq!(
        enum_statements(&a),
        vec![
            "CREATE TYPE \"shared_mood\" AS ENUM ('x')".to_string(),
            "CREATE TYPE a_s.alpha AS ENUM ('it''s')".to_string(),
            "CREATE TYPE a_s.zeta AS ENUM ('a', 'b')".to_string(),
        ]
    );
    let shared = dump_sql(&storage, &SchemaDdlScope::shared_only()).expect("shared");
    assert_eq!(
        enum_statements(&shared),
        vec!["CREATE TYPE \"shared_mood\" AS ENUM ('x')".to_string()]
    );
    let b = dump_sql(&storage, &SchemaDdlScope::tenant_only("tenant-b")).expect("dump b");
    assert_eq!(
        enum_statements(&b),
        vec!["CREATE TYPE b_s.secret AS ENUM ('s')".to_string()]
    );
}

#[test]
fn dollar_quoting_never_closes_early() {
    for body in [
        "SELECT 1",
        "x$fandhe",
        "x$f",
        "a$fandhe$b",
        "$fandhe$",
        "SELECT '$fandhe1$'",
        "ends with dollar$",
        "$starts",
    ] {
        match access::dollar_quote::<Infallible>(body) {
            Ok(q) => {
                let tag_end = q[1..].find('$').expect("tag") + 2;
                let tag = &q[..tag_end];
                assert!(q.ends_with(tag) && q.starts_with(tag));
                // 開きタグの後で最初に現れるタグが、末尾の閉じタグそのものである。
                assert_eq!(
                    q[tag.len()..].find(tag),
                    Some(q.len() - 2 * tag.len()),
                    "{body:?}"
                );
                assert_eq!(&q[tag.len()..q.len() - tag.len()], body);
            }
            Err(e) => panic!("{e:?}"),
        }
    }
}

#[test]
fn numeric_defaults_must_parse_as_numbers() {
    for ok in ["5", "-5", "1.5", "1e3", "-2.5E-3", "+7"] {
        assert!(table::safe_number::<Infallible>(ok).is_ok(), "{ok}");
    }
    for bad in ["--1", "1-2", "e", "", "1;", "1e", "--", "5 -- x", "inf"] {
        assert!(table::safe_number::<Infallible>(bad).is_err(), "{bad}");
    }
}

#[test]
fn statement_debug_hides_the_sql_text() {
    let st = DdlStatement {
        section: DdlSection::PreData,
        kind: DdlObjectKind::Role,
        sql: "CREATE ROLE r PASSWORD 'SCRAM-SHA-256$secret'",
    };
    let shown = format!("{st:?}");
    assert!(
        !shown.contains("SCRAM") && !shown.contains("secret"),
        "{shown}"
    );
}

/// 他テナントの表が上限を超えても、自テナントの定義と行の書き出しは変わらない（Issue #4550）。
#[test]
fn other_tenants_table_count_does_not_change_the_dump() {
    let path = unique_db_path("ddl-export-table-count");
    let _guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open");
    storage
        .create_schema("tenant-z", "zzbig", false)
        .expect("other schema");
    let core =
        crate::core::EngineCore::from_storage(storage, Box::new(crate::kernel::CpuScalarProvider));
    let ctx = crate::policy::PolicyContext::with_visibilities(
        "tenant-a",
        [crate::storage::Visibility::Private],
    )
    .expect("ctx");
    let mut session = crate::sql::mode::SessionState::default();
    session.allow_ddl();
    for sql in [
        "CREATE TABLE docs (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO docs (id, body) VALUES (1, 'a') USING OPERATION_ID 'op-1'",
    ] {
        core.execute_sql_in_session(&ctx, &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let storage = core.storage_for_test();
    let dump = |s: &Storage| {
        let scope = SchemaDdlScope::shared_and_tenant("tenant-a");
        let ddl = dump_sql(s, &scope).expect("ddl");
        let mut data = Vec::new();
        s.export_table_data(&scope, TableDataFormat::Copy, |item| {
            data.push((item.part, item.text.to_string()));
            Ok::<(), Infallible>(())
        })
        .expect("data");
        (ddl, data)
    };
    let before = dump(storage);
    let value = crate::catalog::encode_schema(&crate::catalog::TableSchema::new(
        "seed",
        vec![crate::catalog::ColumnDef::new(
            "body",
            crate::catalog::ColumnType::Text,
            false,
        )],
    ))
    .expect("encode");
    crate::catalog::table_count_tests::seed_other_tenant_tables(storage, &value);
    assert!(!before.1.is_empty(), "the dump carries the row");
    assert_eq!(dump(storage), before);
}

impl Storage {
    /// 以前の版が保存した `CHECK` 本文（現在の DDL 経路では作れない形）を再現する試験専用の書き込み。
    /// `core::time_word_stored_body_tests` が使う。
    pub(crate) fn overwrite_check_predicates_for_test(
        &self,
        table_name: &str,
        predicates: &[&str],
    ) -> super::super::Result<()> {
        let schema = self.get_table_schema(table_name)?;
        assert_eq!(schema.checks().len(), predicates.len(), "check count");
        let checks = schema
            .checks()
            .iter()
            .zip(predicates)
            .map(|(c, p)| super::super::CheckConstraint {
                predicate_sql: (*p).to_string(),
                ..c.clone()
            })
            .collect();
        let encoded = super::super::encode_schema(&schema.clone().with_checks(checks))?;
        let w = self.db().begin_write()?;
        {
            #[allow(clippy::disallowed_methods)]
            let mut t = w.open_table(super::super::CATALOG_TABLE)?;
            t.insert(table_name, encoded.as_slice())?;
        }
        w.commit()?;
        Ok(())
    }

    /// 以前の版が保存した索引の本文（列 `word` の引用が無い形）を再現する試験専用の書き込み。
    /// `core::bool_word_stored_body_tests` が使う。書き換えた索引の数を返す。
    pub(crate) fn replace_index_texts_for_test(
        &self,
        from: &str,
        to: &str,
    ) -> super::super::Result<usize> {
        let w = self.db().begin_write()?;
        let mut changed = Vec::new();
        {
            #[allow(clippy::disallowed_methods)]
            let mut t = w.open_table(super::super::INDEX_CATALOG_TABLE)?;
            for entry in redb::ReadableTable::iter(&t)? {
                let (key, value) = entry?;
                let mut def = super::super::decode_index_def(key.value(), value.value())?;
                let texts = def.expressions.iter_mut().flatten().map(|e| &mut e.sql);
                for sql in texts.chain(def.predicate.iter_mut().map(|p| &mut p.sql)) {
                    *sql = sql.replace(from, to);
                }
                changed.push((
                    key.value().to_string(),
                    super::super::encode_index_def(&def)?,
                ));
            }
            for (key, bytes) in &changed {
                t.insert(key.as_str(), bytes.as_slice())?;
            }
        }
        w.commit()?;
        Ok(changed.len())
    }

    /// 以前の版が保存したビュー・マテリアライズドビュー・ポリシーの本文（列 `word` の引用が無い形）を再現する
    /// 試験専用の書き込み。`core::bool_word_stored_body_tests` が使う。書き換えた定義の数を返す。
    pub(crate) fn replace_definition_texts_for_test(
        &self,
        from: &str,
        to: &str,
    ) -> super::super::Result<usize> {
        use super::super::{materialized, policy};
        let w = self.db().begin_write()?;
        let mut changed = 0usize;
        {
            #[allow(clippy::disallowed_methods)]
            let mut t = w.open_table(super::super::VIEWS_TABLE)?;
            let mut out = Vec::new();
            for entry in redb::ReadableTable::iter(&t)? {
                let (key, value) = entry?;
                let mut def = super::super::decode_view_def(value.value())?;
                def.body_sql = def.body_sql.replace(from, to);
                out.push((
                    key.value().to_string(),
                    super::super::encode_view_def(&def)?,
                ));
            }
            for (key, bytes) in &out {
                t.insert(key.as_str(), bytes.as_slice())?;
            }
            changed += out.len();
        }
        {
            #[allow(clippy::disallowed_methods)]
            let mut t = w.open_table(materialized::MATERIALIZED_VIEWS_TABLE)?;
            let mut out = Vec::new();
            for entry in redb::ReadableTable::iter(&t)? {
                let (key, value) = entry?;
                let name = key.value().to_string();
                let lineage = materialized::lineage::lineage_of_bytes(value.value())?;
                let mut def = materialized::decode_materialized_view_def(&name, value.value())?;
                def.body_sql = def.body_sql.replace(from, to);
                let bytes = materialized::encode_materialized_view_def(&def, lineage)?;
                out.push((name, bytes));
            }
            for (key, bytes) in &out {
                t.insert(key.as_str(), bytes.as_slice())?;
            }
            changed += out.len();
        }
        {
            #[allow(clippy::disallowed_methods)]
            let mut t = w.open_table(policy::POLICIES_TABLE)?;
            let mut out = Vec::new();
            for entry in redb::ReadableTable::iter(&t)? {
                let (key, value) = entry?;
                let (table, scope, name) = key.value();
                let mut def = policy::decode_policy_def(name, value.value())?;
                for sql in [&mut def.using_sql, &mut def.check_sql]
                    .into_iter()
                    .flatten()
                {
                    *sql = sql.replace(from, to);
                }
                let key = (table.to_string(), scope.to_string(), name.to_string());
                out.push((key, policy::encode_policy_def(&def)?));
            }
            for ((table, scope, name), bytes) in &out {
                let key = (table.as_str(), scope.as_str(), name.as_str());
                t.insert(key, bytes.as_slice())?;
            }
            changed += out.len();
        }
        w.commit()?;
        Ok(changed)
    }
}
