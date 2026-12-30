//! 保存される定義の計算の版が、束縛・評価・書き直し・署名の各経路へ届くことの単体テスト（Issue #4647。設計記録:
//! `docs/design/stored-definition-arithmetic.md`）。
//!
//! [`ExprArith::Typed`] の定義はまだ保存できない（`catalog::stored_arith_tests` が固定する）ため、ここでは
//! 定義の構造体を直接組み立てる。`a / 2 = 1` は、倍精度なら `a = 2` だけ、整数の算術なら `a = 2` と `a = 3` で
//! 真になる。どこかの経路が版を落とすと `a = 3` の結果が変わる。

use super::check_constraint::{rename_column_in_check, validate_and_build, CompiledChecks};
use super::expression_key_index::CompiledIndexExpressions;
use super::index_expr::{bind_index_expression, rebind_stored_index_expression};
use super::index_predicate::{
    bind_index_predicate, rebind_stored_index_predicate, CompiledPartialIndexes,
};
use super::policy_eval::{CompiledPolicyChecks, PolicyCheckKind};
use super::udf_call::{
    bind_expr_with_arith, commit_function_definition, eval_with_scalars,
    prepare_function_with_signature, ExprArith, ExprValue, UdfRegistry,
};
use crate::catalog::policy::{PolicyCommand, PolicyDef, PolicyRole};
use crate::catalog::{
    CheckConstraint, ColumnDef, ColumnType, DeclaredExpressionKey, IndexDef, IndexExpressionDef,
    IndexKind, IndexPredicateDef, TableSchema,
};
use crate::constraint::{UniqueIndexSnapshot, UniqueKeyPlan};
use crate::row_codec::Value;
use crate::tenant::TenantWriteError;

const BOTH: [ExprArith; 2] = [ExprArith::Float, ExprArith::Typed];

fn schema(column: &str) -> TableSchema {
    TableSchema::new(
        "t",
        vec![
            ColumnDef::new(column, ColumnType::Integer, true),
            ColumnDef::new("k", ColumnType::Integer, true),
        ],
    )
}

fn row(schema: &TableSchema, a: i32) -> Vec<u8> {
    crate::row_codec::encode_scalar_columns(schema, &[Value::Integer(a), Value::Integer(7)])
        .expect("encode")
}

/// `a = 3` で `a / 2 = 1` が真になるのは整数の算術だけ。
fn holds_for_three(arith: ExprArith) -> bool {
    arith == ExprArith::Typed
}

fn check_of(schema: &TableSchema, arith: ExprArith) -> CheckConstraint {
    let tokens =
        crate::sql::lexer::tokenize("CREATE TABLE t (a INTEGER, k INTEGER, CHECK (a / 2 = 1))")
            .expect("tokenize");
    let v = crate::sql::allowlist::validate_create_table_tokens(&tokens).expect("parse");
    validate_and_build(schema, &v.checks, arith)
        .expect("build")
        .remove(0)
}

fn check_accepts(schema: &TableSchema, check: CheckConstraint, a: i32) -> bool {
    let schema = schema.clone().with_checks(vec![check]);
    let compiled = CompiledChecks::compile(&schema)
        .expect("compile")
        .expect("has checks");
    match compiled.enforce(&schema, 1, &[], &row(&schema, a)) {
        Ok(()) => true,
        Err(TenantWriteError::CheckViolation { .. }) => false,
        Err(e) => panic!("unexpected error: {e:?}"),
    }
}

#[test]
fn check_is_evaluated_with_its_version_and_rename_keeps_it() {
    for arith in BOTH {
        let before = schema("a");
        let check = check_of(&before, arith);
        assert_eq!(check.arith, arith);
        assert!(check_accepts(&before, check.clone(), 2));
        assert_eq!(
            check_accepts(&before, check.clone(), 3),
            holds_for_three(arith)
        );

        let after = schema("a2");
        let renamed = rename_column_in_check(&after, &check, "a", "a2").expect("rename");
        assert_eq!(renamed.arith, arith);
        assert!(renamed.predicate_sql.contains("a2"));
        assert_eq!(check_accepts(&after, renamed, 3), holds_for_three(arith));
    }
}

/// 式索引のキー（一意キーの成分）は版で変わり、列の改名で組み直しても版を保つ。
#[test]
fn index_expression_key_uses_its_version_and_rebinding_keeps_it() {
    let key = |schema: &TableSchema, sql: &str, arith: ExprArith, a: i32| {
        let compiled = CompiledIndexExpressions::compile(
            schema,
            &[DeclaredExpressionKey {
                index_name: "i".to_string(),
                element: 0,
                sql: sql.to_string(),
                arith,
            }],
        )
        .expect("compile")
        .expect("has elements");
        let mut out = Vec::new();
        compiled
            .push_unique_key_component(0, schema, 1, &[], &row(schema, a), &mut out)
            .expect("key");
        out
    };
    for arith in BOTH {
        let before = schema("a");
        let expr = crate::sql::allowlist::parse_index_expression_text("a / 2").expect("parse");
        let bound = bind_index_expression(&expr, &before, arith).expect("bind");
        assert_eq!(bound.arith, arith);
        let same_key = key(&before, &bound.sql, arith, 2) == key(&before, &bound.sql, arith, 3);
        assert_eq!(same_key, holds_for_three(arith));

        let after = schema("a2");
        let rebound = rebind_stored_index_expression(&bound.sql, &after, Some(("a", "a2")), arith)
            .expect("rebind");
        assert_eq!(rebound.arith, arith);
        let same_key = key(&after, &rebound.sql, arith, 2) == key(&after, &rebound.sql, arith, 3);
        assert_eq!(same_key, holds_for_three(arith));
    }
}

fn index_def(arith: ExprArith, with_expression: bool, with_predicate: bool) -> IndexDef {
    let mut def = IndexDef::new(
        "i".to_string(),
        "t".to_string(),
        IndexKind::Scalar,
        vec![if with_expression { "" } else { "k" }.to_string()],
    )
    .with_unique(true);
    def.expressions = vec![with_expression.then(|| IndexExpressionDef {
        sql: "(a / 2)".to_string(),
        referenced_columns: vec!["a".to_string()],
        arith,
    })];
    def.with_predicate(with_predicate.then(|| IndexPredicateDef {
        sql: "(a / 2) = 1".to_string(),
        referenced_columns: vec!["a".to_string()],
        arith,
    }))
}

fn unique_decls(def: &IndexDef) -> crate::catalog::TableExpressionDecls {
    use crate::catalog::{DeclaredPartialIndex, DeclaredUniqueExpressionIndex, UniqueElementDecl};
    let mut decls = crate::catalog::TableExpressionDecls::default();
    if let Some(partial) = DeclaredPartialIndex::from_def(def) {
        decls.partials.push(partial);
    } else {
        for (element, e) in def.expressions.iter().enumerate() {
            if let Some(e) = e {
                decls.keys.push(DeclaredExpressionKey {
                    index_name: def.name.clone(),
                    element,
                    sql: e.sql.clone(),
                    arith: e.arith,
                });
            }
        }
        decls.uniques.push(DeclaredUniqueExpressionIndex {
            index_name: def.name.clone(),
            elements: vec![UniqueElementDecl::Expr(0)],
        });
    }
    decls
}

fn unique_snapshot(schema: &TableSchema, def: &IndexDef) -> UniqueIndexSnapshot {
    UniqueIndexSnapshot::from_decls(schema, &unique_decls(def)).expect("snapshot")
}

fn unique_plan(schema: &TableSchema, def: &IndexDef) -> (UniqueKeyPlan, Vec<u8>, Vec<bool>) {
    let decls = unique_decls(def);
    let plan = UniqueKeyPlan::build(schema, &decls).expect("plan");
    let compiled = CompiledIndexExpressions::compile(schema, &decls.keys).expect("compile");
    let mut signature = Vec::new();
    plan.push_expression_signature(schema, compiled.as_ref(), &mut signature)
        .expect("signature");
    let has_key = |a: i32| {
        plan.row_keys(schema, compiled.as_ref(), 1, &user_row(schema, a))
            .expect("row keys")
            .iter()
            .any(Option::is_some)
    };
    let keys = vec![has_key(2), has_key(3)];
    (plan, signature, keys)
}

/// 行の値（可視性・埋め込みの前置を含む保存形）。
fn user_row(schema: &TableSchema, a: i32) -> Vec<u8> {
    crate::storage::encode_row(&crate::storage::RowInput {
        tenant_id: "t",
        visibility: crate::storage::Visibility::Public,
        embedding: &[],
        metadata: &row(schema, a),
    })
    .expect("encode row")
}

/// 列の改名の前後の照合は、名前だけの違いを同じキーとみなし、計算の版・列の位置の違いは別のキーとみなす。
#[test]
fn same_keys_ignores_names_but_not_the_version_or_the_position() {
    let renamed = |def: &IndexDef| {
        let mut def = def.clone();
        for e in def.expressions.iter_mut().flatten() {
            e.sql = e.sql.replace("a /", "a2 /");
        }
        if let Some(p) = def.predicate.as_mut() {
            p.sql = p.sql.replace("a /", "a2 /");
        }
        def
    };
    // `a` と `k` の位置だけを入れ替えたスキーマ。式の文字列は変わらない。
    let swapped = TableSchema::new("t", schema("a").columns.iter().rev().cloned().collect());
    for (e, p) in [(true, false), (false, true), (true, true)] {
        let plans = BOTH.map(|arith| {
            let def = index_def(arith, e, p);
            let before = unique_snapshot(&schema("a"), &def);
            let after = unique_snapshot(&schema("a2"), &renamed(&def));
            assert!(before.same_keys(&after), "{arith:?} {e} {p}");
            assert!(!before.same_keys(&unique_snapshot(&swapped, &def)));
            (before, after)
        });
        let [(float, float_after), (typed, typed_after)] = plans;
        assert!(!float.same_keys(&typed_after), "{e} {p}");
        assert!(!typed.same_keys(&float_after), "{e} {p}");
    }
}

/// 一意キー索引の署名は計算の版で変わる。式の文字列が同じでも、別の版で作ったキーを信用しない。
#[test]
fn unique_index_signature_and_membership_depend_on_the_version() {
    let schema = schema("a");
    let mut all = std::collections::HashSet::new();
    for (e, p) in [(true, false), (false, true), (true, true)] {
        let (_, float, float_keys) = unique_plan(&schema, &index_def(ExprArith::Float, e, p));
        let (_, typed, typed_keys) = unique_plan(&schema, &index_def(ExprArith::Typed, e, p));
        // 違いは要素の種別（1 と 2）と、述語の長さの最上位ビットだけ。どちらも `Float` では現れない値なので、
        // 別の式の `Float` のシグネチャとも一致しない。
        assert_eq!(float.len(), typed.len());
        let diff: Vec<(u8, u8)> = float
            .iter()
            .zip(&typed)
            .filter(|(f, t)| f != t)
            .map(|(f, t)| (*f, *t))
            .collect();
        let want: Vec<(u8, u8)> = [e.then_some((1, 2)), p.then_some((0, 0x80))]
            .into_iter()
            .flatten()
            .collect();
        assert_eq!(diff, want, "expression={e} predicate={p}");
        assert!(all.insert(float) && all.insert(typed));
        // 述語付きの索引では、版によって `a = 3` の行が索引に入るかが変わる。
        assert_eq!(float_keys, vec![true, !p]);
        assert_eq!(typed_keys, vec![true, true]);
    }
}

/// 部分索引の述語は版で評価し、組み直しても版を保つ。DML の検査（`CompiledPartialIndexes`）にも届く。
#[test]
fn index_predicate_is_evaluated_with_its_version() {
    for arith in BOTH {
        let before = schema("a");
        let preds = crate::sql::allowlist::parse_index_predicate_text("a / 2 = 1").expect("parse");
        let bound = bind_index_predicate(&preds, &before, arith).expect("bind");
        assert_eq!(bound.arith, arith);
        let after = schema("a2");
        let rebound = rebind_stored_index_predicate(&bound.sql, &after, Some(("a", "a2")), arith)
            .expect("rebind");
        assert_eq!(rebound.arith, arith);
        for (s, p) in [(&before, &bound), (&after, &rebound)] {
            let eval = |a: i32| p.eval(s, 1, &[], &row(s, a), &mut Vec::new());
            assert!(matches!(eval(2), Ok(true)));
            assert!(matches!(eval(3), Ok(v) if v == holds_for_three(arith)));
        }

        // 要素 `1 / (a - 3)` は `a = 3` で 0 除算。述語が真の行だけで評価される。
        let mut def = index_def(arith, true, true).with_unique(false);
        def.expressions = vec![Some(IndexExpressionDef {
            sql: bind_index_expression(
                &crate::sql::allowlist::parse_index_expression_text("1 / (a - 3)").expect("parse"),
                &before,
                arith,
            )
            .expect("bind")
            .sql,
            referenced_columns: vec!["a".to_string()],
            arith,
        })];
        let decl = crate::catalog::DeclaredPartialIndex::from_def(&def).expect("partial");
        let compiled = CompiledPartialIndexes::compile(&before, &[decl])
            .expect("compile")
            .expect("has partials");
        assert!(compiled.enforce(&before, 1, &[], &row(&before, 2)).is_ok());
        assert_eq!(
            compiled.enforce(&before, 1, &[], &row(&before, 3)).is_err(),
            holds_for_three(arith)
        );
    }
}

fn policy(name: &str, arith: ExprArith) -> PolicyDef {
    PolicyDef {
        id: 1,
        name: name.to_string(),
        permissive: true,
        command: PolicyCommand::All,
        roles: vec![PolicyRole::Public],
        using_sql: Some("(a / 2) = 1".to_string()),
        check_sql: None,
        referenced_columns: vec!["a".to_string()],
        arith,
    }
}

/// 書き込みのポリシーは 1 件ごとの版で評価する。版の違うポリシーが並んでも混ざらない。
#[test]
fn policy_check_is_evaluated_with_each_policy_version() {
    let schema = schema("a");
    let accepts = |policies: &[PolicyDef], a: i32| {
        let compiled =
            CompiledPolicyChecks::compile("t", &schema, policies, PolicyCheckKind::InsertCheck)
                .expect("compile");
        match compiled.enforce(&schema, 1, &[], &row(&schema, a)) {
            Ok(()) => true,
            Err(TenantWriteError::RowSecurityPolicyViolation { .. }) => false,
            Err(e) => panic!("unexpected error: {e:?}"),
        }
    };
    let restrictive = |arith| PolicyDef {
        permissive: false,
        ..policy("r", arith)
    };
    use ExprArith::{Float, Typed};
    for arith in BOTH {
        assert!(accepts(&[policy("p", arith)], 2));
        assert_eq!(accepts(&[policy("p", arith)], 3), holds_for_three(arith));
    }
    // PERMISSIVE どうしは OR、RESTRICTIVE は AND。
    assert!(accepts(&[policy("p", Float), policy("q", Typed)], 3));
    assert!(!accepts(&[policy("p", Typed), restrictive(Float)], 3));
    assert!(!accepts(&[policy("p", Float), restrictive(Typed)], 3));
    assert!(accepts(&[policy("p", Typed), restrictive(Typed)], 3));
}

/// 関数の本体は、呼び出す側の計算の仕方ではなく、その関数の版で計算する。
#[test]
fn function_body_is_evaluated_with_its_version_regardless_of_the_caller() {
    let schema = schema("a");
    let parse = |text: &str| {
        let tokens =
            crate::sql::lexer::tokenize_rendered(text, crate::sql::session_word::Input::Expression)
                .expect("tokenize");
        crate::sql::allowlist::parse_stored_function_body(&tokens).expect("parse")
    };
    let mut registry = UdfRegistry::default();
    for (name, arith) in [("add_f", ExprArith::Float), ("add_t", ExprArith::Typed)] {
        let prepared = prepare_function_with_signature(
            &registry,
            name,
            &["x".to_string()],
            &[None],
            None,
            // 本体の束縛は列の型を知らないので、版の違いはリテラルどうしの除算で見る。
            &parse("x + 3 / 2"),
            arith,
        )
        .expect("prepare");
        assert_eq!(prepared.arith, arith);
        commit_function_definition(&mut registry, prepared);
    }
    // 版の違う関数を入れ子で呼んでも、それぞれの版のまま。
    for (text, want) in [
        ("add_f(a)", 4.5),
        ("add_t(a)", 4.0),
        ("add_f(add_t(a))", 5.5),
        ("add_t(add_f(a))", 5.5),
    ] {
        for caller in BOTH {
            let mut budget = crate::sql::udf_call::MAX_EXPR_NODES;
            let (bound, _) =
                bind_expr_with_arith(&parse(text), &schema, &registry, &mut budget, caller)
                    .unwrap_or_else(|e| panic!("{text}: {e:?}"));
            let bytes = row(&schema, 3);
            let scanned =
                crate::row_codec::scan_scalar_columns_masked(&schema, &bytes, None).expect("scan");
            match eval_with_scalars(&bound, 1, &[], &scanned).expect("eval") {
                ExprValue::Scalar(v) => assert_eq!(v, want, "{text} from {caller:?}"),
                other => panic!("{text}: unexpected value {other:?}"),
            }
        }
    }
}
