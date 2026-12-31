//! 保存される定義（`CHECK`・索引・行ポリシー・関数）の計算の版の記録の単体テスト（Issue #4647。設計記録:
//! `docs/design/stored-definition-arithmetic.md`）。
//!
//! 記録が無い定義は倍精度（[`ExprArith::Float`]）で計算し、`CHECK`・索引・行ポリシーは整数の算術
//! （[`ExprArith::Typed`]）の印も書ける（関数はまだ書けない）。ここでは次を固定する:
//! (1) `Typed` は往復し、`Float` のバイト列は印が無かった頃と同じ、(2) 版の混ざった索引と `Typed` の関数は書かずに
//! 拒否する、(3) 読む側が、知らない版と欄の過不足・重複を拒否する、(4) その拒否が SQL の水準でも検査の読み飛ばしに
//! ならず、クライアントへ定義の名前や内容を出さない。

use super::function::{
    decode_function_def, encode_function_def, FunctionAttributes, FunctionDef, FunctionLanguage,
    FunctionType, ReturnShape, FUNCTIONS_TABLE,
};
use super::policy::{
    decode_policy_def, encode_policy_def, PolicyCommand, PolicyDef, PolicyRole, POLICIES_TABLE,
};
use super::*;
use crate::core::EngineCore;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

/// 拒否の文言に現れてはいけない、定義の名前と式の中身。
const SECRETS: &[&str] = &["secret_name", "secret_col", "7365637265745f636f6c"];

fn check_schema(arith: ExprArith) -> TableSchema {
    TableSchema::new(
        "docs",
        vec![ColumnDef::new("secret_col", ColumnType::Integer, true)],
    )
    .with_checks(vec![CheckConstraint {
        name: "secret_name".to_string(),
        columns: vec!["secret_col".to_string()],
        predicate_sql: "secret_col / 2 = 1".to_string(),
        arith,
    }])
}

fn expression(arith: ExprArith) -> IndexExpressionDef {
    IndexExpressionDef {
        sql: "secret_col / 2".to_string(),
        referenced_columns: vec!["secret_col".to_string()],
        arith,
    }
}

fn predicate(arith: ExprArith) -> IndexPredicateDef {
    IndexPredicateDef {
        sql: "secret_col / 2 = 1".to_string(),
        referenced_columns: vec!["secret_col".to_string()],
        arith,
    }
}

fn index_def(
    expression: Option<IndexExpressionDef>,
    predicate: Option<IndexPredicateDef>,
) -> IndexDef {
    let mut def = IndexDef::new(
        "i".to_string(),
        "docs".to_string(),
        IndexKind::Scalar,
        vec![if expression.is_some() { "" } else { "k" }.to_string()],
    );
    def.expressions = vec![expression];
    def.with_predicate(predicate)
}

fn policy_def(arith: ExprArith) -> PolicyDef {
    PolicyDef {
        id: 1,
        name: "secret_name".to_string(),
        permissive: true,
        command: PolicyCommand::All,
        roles: vec![PolicyRole::Public],
        using_sql: Some("secret_col / 2 = 1".to_string()),
        check_sql: None,
        referenced_columns: vec!["secret_col".to_string()],
        arith,
    }
}

fn function_def(arith: ExprArith) -> FunctionDef {
    FunctionDef {
        id: 1,
        function_key: "secret_name".to_string(),
        params: Vec::new(),
        return_type: Some(FunctionType::from_column_type(&ColumnType::Integer).expect("type")),
        return_shape: ReturnShape::Scalar,
        language: FunctionLanguage::Declarative,
        body_source: "secret_col / 2".to_string(),
        attrs: FunctionAttributes::default(),
        standard_body: false,
        arith,
    }
}

/// 拒否が `CorruptSchema` で、文言に定義の名前も式も含まれないことを確かめる。
fn assert_rejected<T: std::fmt::Debug>(got: Result<T>, what: &str) {
    match got {
        Err(CatalogError::CorruptSchema(msg)) => {
            for s in SECRETS {
                assert!(!msg.contains(s), "{what}: message leaks {s:?}: {msg}");
            }
        }
        other => panic!("{what}: expected CorruptSchema, got {other:?}"),
    }
}

/// どちらの版の定義も往復する。版の混ざった索引と `Typed` の関数は、印を落として書かずに拒否する。
#[test]
fn both_arithmetics_round_trip_and_mixed_indexes_are_refused() {
    use ExprArith::{Float, Typed};
    let invalid = |r: Result<Vec<u8>>, what: &str| {
        assert!(matches!(r, Err(CatalogError::Invalid(_))), "{what}: {r:?}");
    };
    invalid(encode_function_def(&function_def(Typed)), "function");
    for unique in [false, true] {
        for (e, p) in [(Some(Float), Some(Typed)), (Some(Typed), Some(Float))] {
            let def = index_def(e.map(expression), p.map(predicate)).with_unique(unique);
            invalid(encode_index_def(&def), &format!("index {e:?} {p:?}"));
        }
    }
    for arith in [Float, Typed] {
        for unique in [false, true] {
            for (e, p) in [(true, false), (false, true), (true, true)] {
                let def = index_def(e.then(|| expression(arith)), p.then(|| predicate(arith)))
                    .with_unique(unique);
                let bytes = encode_index_def(&def).expect("encode index");
                assert_eq!(decode_index_def("i", &bytes).expect("decode index"), def);
            }
        }
        let schema = check_schema(arith);
        let bytes = encode_schema(&schema).expect("encode schema");
        assert_eq!(
            decode_schema("docs", &bytes).expect("decode schema"),
            schema
        );
        let policy = policy_def(arith);
        let bytes = encode_policy_def(&policy).expect("encode policy");
        assert_eq!(
            decode_policy_def("secret_name", &bytes).expect("decode policy"),
            policy
        );
    }
    let function = function_def(Float);
    let bytes = encode_function_def(&function).expect("encode function");
    assert_eq!(
        decode_function_def("secret_name", "", &bytes).expect("decode function"),
        function
    );
}

/// 永続化するバイト列の固定値。`Float` は印の無かった頃の形のまま、`Typed` は印の分だけが違う。
#[test]
fn persisted_bytes_of_both_arithmetics_are_golden() {
    use ExprArith::{Float, Typed};
    let hex = "7365637265745f636f6c202f2032203d2031";
    let check_line = |arith| {
        let text = String::from_utf8(encode_schema(&check_schema(arith)).expect("encode"));
        let text = text.expect("utf-8");
        let line = text.lines().find(|l| l.starts_with("check:"));
        line.expect("check line").to_string()
    };
    let float = format!("check:secret_name:secret_col:{hex}");
    assert_eq!(check_line(Float), float);
    assert_eq!(check_line(Typed), format!("{float}:typed"));

    for (e, p, unique, version) in [
        (true, false, false, "v4"),
        (true, false, true, "v5"),
        (false, true, false, "v6"),
        (true, true, true, "v7"),
    ] {
        let text = |arith| {
            let def = index_def(e.then(|| expression(arith)), p.then(|| predicate(arith)))
                .with_unique(unique);
            String::from_utf8(encode_index_def(&def).expect("encode")).expect("utf-8")
        };
        let float = text(Float);
        let rest = float
            .strip_prefix(&format!("{version}\ndocs\nscalar\n"))
            .unwrap_or_else(|| panic!("{version}: {float:?}"));
        assert_eq!(text(Typed), format!("v11\ndocs\n{version}\nscalar\n{rest}"));
    }

    let float = encode_policy_def(&policy_def(Float)).expect("encode");
    let typed = encode_policy_def(&policy_def(Typed)).expect("encode");
    assert_eq!(float.split_first().map(|(v, _)| *v), Some(1));
    assert_eq!(typed.split_first().map(|(v, _)| *v), Some(2));
    assert_eq!(float.get(1..), typed.get(1..));
}

/// `CHECK` の行の 4 個目の欄は `typed` との完全一致だけを読む。知らない値・余分な欄・重複・欠落はどれも拒否する。
#[test]
fn check_records_with_unknown_missing_or_extra_fields_are_rejected() {
    let bytes = encode_schema(&check_schema(ExprArith::Float)).expect("encode");
    let text = String::from_utf8(bytes).expect("utf-8");
    let line = text
        .lines()
        .find(|l| l.starts_with("check:"))
        .expect("check line")
        .to_string();
    let hex = line
        .rsplit(':')
        .next()
        .expect("predicate field")
        .to_string();
    for (what, bad) in [
        ("numeric field value", format!("{line}:1")),
        ("upper case field value", format!("{line}:Typed")),
        ("float field value", format!("{line}:float")),
        ("padded field value", format!("{line}:typed ")),
        ("repeated field", format!("{line}:typed:typed")),
        ("empty field after the mark", format!("{line}:typed:")),
        ("unknown field value", format!("{line}:9")),
        ("empty extra field", format!("{line}:")),
        ("two extra fields", format!("{line}:1:1")),
        ("duplicated predicate", format!("{line}:{hex}")),
        ("duplicated line", format!("{line}\n{line}")),
        (
            "missing predicate",
            "check:secret_name:secret_col".to_string(),
        ),
        ("missing columns", "check:secret_name".to_string()),
        (
            "invalid name",
            format!("check:secret_name!:secret_col:{hex}"),
        ),
        (
            "invalid column",
            format!("check:secret_name:secret_col!:{hex}"),
        ),
        ("not a check line", line.replacen("check:", "chk:", 1)),
    ] {
        assert_rejected(
            decode_schema("docs", text.replace(&line, &bad).as_bytes()),
            what,
        );
    }
}

/// 索引の記録は、知らない版・行の重複・欠落・余剰のどれも拒否する。
#[test]
fn index_records_with_unknown_version_or_wrong_rows_are_rejected() {
    use ExprArith::Float;
    for (e, p, unique) in [
        (true, false, false),
        (true, false, true),
        (false, true, false),
        (false, true, true),
        (true, true, false),
        (true, true, true),
    ] {
        let def = index_def(e.then(|| expression(Float)), p.then(|| predicate(Float)))
            .with_unique(unique);
        let good = String::from_utf8(encode_index_def(&def).expect("encode")).expect("utf-8");
        let lines: Vec<&str> = good.split('\n').collect();
        for version in ["v11", "v12", "v0", "v44", "4", ""] {
            let mut l = lines.clone();
            if let Some(first) = l.first_mut() {
                *first = version;
            }
            assert_rejected(decode_index_def("i", l.join("\n").as_bytes()), version);
        }
        assert_rejected(
            decode_index_def("i", format!("{good}\n1").as_bytes()),
            "extra row",
        );
        for i in 0..lines.len() {
            let mut missing = lines.clone();
            missing.remove(i);
            assert_rejected(
                decode_index_def("i", missing.join("\n").as_bytes()),
                &format!("missing row {i} of {good:?}"),
            );
            let mut doubled = lines.clone();
            doubled.insert(i, lines.get(i).copied().unwrap_or_default());
            assert_rejected(
                decode_index_def("i", doubled.join("\n").as_bytes()),
                &format!("duplicated row {i} of {good:?}"),
            );
        }
    }
}

/// 型付きの計算の索引の記録（`v11`）は、式か述語を持つ版だけを包む。包む版の欠落・別の版・入れ子・行の過不足は拒否する。
#[test]
fn typed_index_records_with_a_wrong_base_version_or_rows_are_rejected() {
    use ExprArith::Typed;
    let def = index_def(Some(expression(Typed)), Some(predicate(Typed))).with_unique(true);
    let good = String::from_utf8(encode_index_def(&def).expect("encode")).expect("utf-8");
    let lines: Vec<&str> = good.split('\n').collect();
    assert_eq!(lines.get(..3), Some(&["v11", "docs", "v7"][..]));
    for base in [
        "v1", "v2", "v3", "v4", "v5", "v6", "v8", "v9", "v10", "v11", "v7 ", "7", "",
    ] {
        let mut l = lines.clone();
        if let Some(b) = l.get_mut(2) {
            *b = base;
        }
        assert_rejected(decode_index_def("i", l.join("\n").as_bytes()), base);
    }
    for i in 0..lines.len() {
        let mut missing = lines.clone();
        missing.remove(i);
        assert_rejected(
            decode_index_def("i", missing.join("\n").as_bytes()),
            &format!("missing row {i}"),
        );
        let mut doubled = lines.clone();
        doubled.insert(i, lines.get(i).copied().unwrap_or_default());
        assert_rejected(
            decode_index_def("i", doubled.join("\n").as_bytes()),
            &format!("duplicated row {i}"),
        );
    }
    // 計算の無い索引（列だけ）に印は付かない。
    let plain = index_def(None, None);
    let text = String::from_utf8(encode_index_def(&plain).expect("encode")).expect("utf-8");
    let (version, rest) = text.split_once('\n').expect("rows");
    let (table, rest) = rest.split_once('\n').expect("rows");
    let wrapped = format!("v11\n{table}\n{version}\n{rest}");
    assert_rejected(decode_index_def("i", wrapped.as_bytes()), "plain index");
}

/// ポリシーと関数の blob は、知らない版・知らないフラグ・余分なバイト・途中までのバイト列を拒否する。
#[test]
fn policy_and_function_blobs_with_unknown_marks_or_wrong_length_are_rejected() {
    let policy = encode_policy_def(&policy_def(ExprArith::Float)).expect("encode");
    let function = encode_function_def(&function_def(ExprArith::Float)).expect("encode");
    let decode_p = |b: &[u8]| decode_policy_def("secret_name", b);
    let decode_f = |b: &[u8]| decode_function_def("secret_name", "", b);
    for version in [0u8, 3, 4, 0xff] {
        for (is_policy, blob) in [(true, &policy), (false, &function)] {
            let mut bad = blob.clone();
            if let Some(b) = bad.first_mut() {
                *b = version;
            }
            if is_policy {
                assert_rejected(decode_p(&bad), "policy version");
                // 計算の版の 1 バイトを足した形も、版 1 の後ろに足した形も読まない。
                bad.insert(1, 1);
                assert_rejected(decode_p(&bad), "policy version with a mark");
            } else {
                assert_rejected(decode_f(&bad), "function version");
            }
        }
    }
    for tail in [&[0u8][..], &[1], &[1, 1]] {
        assert_rejected(decode_p(&[&policy, tail].concat()), "policy tail");
        assert_rejected(decode_f(&[&function, tail].concat()), "function tail");
    }
    for n in 0..policy.len() {
        assert_rejected(decode_p(policy.get(..n).unwrap_or_default()), "policy cut");
    }
    for n in 0..function.len() {
        assert_rejected(
            decode_f(function.get(..n).unwrap_or_default()),
            "function cut",
        );
    }
    // フラグは版（1）・内部 ID（8）・所有者（1）・言語（1）・揮発性（1）の後ろ。
    for bit in 3..8 {
        let mut bad = function.clone();
        if let Some(b) = bad.get_mut(12) {
            *b |= 1 << bit;
        }
        assert_rejected(decode_f(&bad), "function flag");
    }
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// 文を 1 つ実行し、成功なら `ok`、失敗なら `(wire_code, クライアントへの文言)` を返す。
fn run(core: &EngineCore, tenant: &str, sql: &str) -> std::result::Result<(), (String, String)> {
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx(tenant), &mut session, sql)
        .map(|_| ())
        .map_err(|e| (e.wire_code().to_string(), e.client_message()))
}

/// 索引・制約・ポリシーを持つ DB を作り、閉じたあと `corrupt` で記録を書き換えて開き直す。
fn reopen_with(
    label: &str,
    setup: &[(&str, &str)],
    corrupt: impl FnOnce(&redb::WriteTransaction),
) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    {
        let core = EngineCore::open(&path).expect("create");
        for (tenant, sql) in setup {
            run(&core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
    }
    {
        let db = redb::Database::create(&path).expect("open raw");
        let txn = db.begin_write().expect("begin");
        corrupt(&txn);
        txn.commit().expect("commit");
    }
    (EngineCore::open(&path).expect("reopen"), guard)
}

/// 失敗し、文言が固定で、定義の名前・式を含まないこと。
fn assert_sql_rejected(core: &EngineCore, tenant: &str, sql: &str) {
    let (code, msg) = match run(core, tenant, sql) {
        Err(e) => e,
        Ok(()) => panic!("{tenant}: {sql} must be rejected"),
    };
    assert_eq!(
        (code.as_str(), msg.as_str()),
        ("XX000", "internal error"),
        "{sql}"
    );
}

/// 知らない計算の版を持つ `CHECK` の記録がある表は、書き込みも読み取りも拒否する。親の表の `DELETE` は、読めない子表の
/// 参照を読み飛ばして通さない。
#[test]
fn check_record_with_a_version_field_blocks_the_table_and_its_parent() {
    let (core, _g) = reopen_with(
        "stored-arith-check",
        &[
            ("t1", "CREATE TABLE parent (id INT PRIMARY KEY, v TEXT)"),
            (
                "t1",
                "CREATE TABLE child (id INT PRIMARY KEY, pid INT REFERENCES parent (id), \
                 secret_col INT, CONSTRAINT secret_name CHECK (secret_col / 2 = 1))",
            ),
            ("t1", "INSERT INTO parent (id, v) VALUES (1, 'x')"),
            ("t2", "INSERT INTO parent (id, v) VALUES (1, 'x')"),
            (
                "t1",
                "INSERT INTO child (id, pid, secret_col) VALUES (1, 1, 2)",
            ),
        ],
        |txn| {
            let mut t = txn.open_table(CATALOG_TABLE).expect("catalog");
            let text = t
                .get("child")
                .expect("get")
                .map(|v| String::from_utf8(v.value().to_vec()).expect("utf-8"))
                .expect("child entry");
            let line = text
                .lines()
                .find(|l| l.starts_with("check:"))
                .expect("check line");
            let bad = text.replace(line, &format!("{line}:1"));
            t.insert("child", bad.as_bytes()).expect("insert");
        },
    );
    for sql in [
        "INSERT INTO child (id, pid, secret_col) VALUES (2, 1, 3)",
        "SELECT id FROM child",
        "DELETE FROM parent WHERE id = 1",
    ] {
        for tenant in ["t1", "t2"] {
            assert_sql_rejected(&core, tenant, sql);
        }
    }
}

/// 読めない索引の記録（包む版の無い `v11`）がある表への書き込みは、一意性の検査を飛ばさずに拒否する。
#[test]
fn index_record_with_an_unknown_version_blocks_writes() {
    let (core, _g) = reopen_with(
        "stored-arith-index",
        &[
            ("t1", "CREATE TABLE ux (id INT PRIMARY KEY, secret_col INT)"),
            (
                "t1",
                "CREATE UNIQUE INDEX secret_name ON ux ((secret_col / 2))",
            ),
            ("t1", "INSERT INTO ux (id, secret_col) VALUES (1, 2)"),
            ("t2", "INSERT INTO ux (id, secret_col) VALUES (1, 2)"),
        ],
        |txn| {
            let mut t = txn.open_table(INDEX_CATALOG_TABLE).expect("index catalog");
            let text = t
                .get("secret_name")
                .expect("get")
                .map(|v| String::from_utf8(v.value().to_vec()).expect("utf-8"))
                .expect("index entry");
            // 2 行目（表名）は変えない。DML の検査は 2 行目が別の表の記録だけを読み飛ばす。
            let bad = text.replacen("v5\n", "v11\n", 1);
            assert_ne!(bad, text);
            t.insert("secret_name", bad.as_bytes()).expect("insert");
        },
    );
    for tenant in ["t1", "t2"] {
        assert_sql_rejected(
            &core,
            tenant,
            "INSERT INTO ux (id, secret_col) VALUES (2, 2)",
        );
        assert_sql_rejected(&core, tenant, "UPDATE ux SET secret_col = 5 WHERE id = 1")
    }
}

/// 知らない版のポリシーの記録がある表は、そのテナントの読み書きを拒否し、別のテナントには影響しない。
#[test]
fn policy_record_with_an_unknown_version_blocks_only_its_tenant() {
    let (core, _g) = reopen_with(
        "stored-arith-policy",
        &[
            (
                "t1",
                "CREATE TABLE pol (id INT PRIMARY KEY, secret_col INT)",
            ),
            ("t1", "INSERT INTO pol (id, secret_col) VALUES (1, 2)"),
            ("t2", "INSERT INTO pol (id, secret_col) VALUES (1, 2)"),
            (
                "t1",
                "CREATE POLICY secret_name ON pol USING (secret_col / 2 = 1)",
            ),
            ("t1", "ALTER TABLE pol ENABLE ROW LEVEL SECURITY"),
            ("t1", "ALTER TABLE pol FORCE ROW LEVEL SECURITY"),
        ],
        |txn| {
            let mut t = txn.open_table(POLICIES_TABLE).expect("policies");
            let key = ("pol", "t1", "secret_name");
            let mut blob = t
                .get(key)
                .expect("get")
                .map(|v| v.value().to_vec())
                .expect("policy entry");
            if let Some(b) = blob.first_mut() {
                *b = 3;
            }
            t.insert(key, blob.as_slice()).expect("insert");
        },
    );
    assert_sql_rejected(&core, "t1", "SELECT id FROM pol");
    assert_sql_rejected(
        &core,
        "t1",
        "INSERT INTO pol (id, secret_col) VALUES (2, 2)",
    );
    assert_sql_rejected(&core, "t1", "UPDATE pol SET secret_col = 9 WHERE id = 1");
    run(&core, "t2", "SELECT id FROM pol").expect("the other tenant can read");
}

/// 計算の版を持つ関数の記録（フラグ `0b1000`）があるテナントは、関数カタログの読み込みを固定の文言で拒否する
/// （接続時の読み込みが失敗すると接続を拒否する）。別のテナントは読み込める。
#[test]
fn function_record_with_an_unknown_flag_blocks_loading_only_its_tenant() {
    let (core, _g) = reopen_with(
        "stored-arith-function",
        &[
            ("t1", "CREATE FUNCTION secret_name(x) AS x / 2"),
            ("t2", "CREATE FUNCTION other(x) AS x / 2"),
        ],
        |txn| {
            let mut t = txn.open_table(FUNCTIONS_TABLE).expect("functions");
            let mut target = None;
            for entry in t.iter().expect("iter") {
                let (k, v) = entry.expect("entry");
                let (scope, name, sig) = k.value();
                if name == "secret_name" {
                    target = Some((
                        scope.to_string(),
                        name.to_string(),
                        sig.to_string(),
                        v.value().to_vec(),
                    ));
                }
            }
            let (scope, name, sig, mut blob) = target.expect("function entry");
            if let Some(b) = blob.get_mut(12) {
                *b |= 0b1000;
            }
            t.insert(
                (scope.as_str(), name.as_str(), sig.as_str()),
                blob.as_slice(),
            )
            .expect("insert");
        },
    );
    let mut session = SessionState::default();
    let err = core
        .load_session_udfs(&ctx("t1"), &mut session)
        .expect_err("the function catalog must not load");
    assert_eq!(err.client_message(), "internal error");
    for s in SECRETS {
        assert!(!err.to_string().contains(s), "{err}");
    }
    let mut session = SessionState::default();
    core.load_session_udfs(&ctx("t2"), &mut session)
        .expect("the other tenant can load");
}
