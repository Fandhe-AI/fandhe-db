//! `ALTER COLUMN TYPE` で `$n` の推論型や結果列の型が変わる文を、DDL 済みの Tx の拡張クエリで流したときの現状を
//! 位置 × 型 × 宣言の有無の表で固定する結合テスト（Issue #3745。SQL-80 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md` の「#3745 の実装記録」）。
//!
//! 固定するのは、Parse 済みの文を同じ Tx の `ALTER COLUMN TYPE` の後に流したとき、(1) 拒否の段（Describe(S)・Bind の
//! 入口の再 Parse の照合）・SQLSTATE・文言、(2) Execute へ進まず行を書かないこと、(3) engine の Tx の状態（Parse・
//! Bind・Describe の拒否では `InTransaction` のまま。`Failed` にするのは Execute の失敗だけで、wire-server が
//! ReadyForQuery の `E` へ運ぶ）、(4) 同じ文を簡易クエリで流した結果、(5) 新しい型を前提に再 Parse・再 Bind した対照。
//! Issue #3823 以降、PostgreSQL と同じく Parse 時の型で再解析して受理する形は、基準の世界（同じ Tx の ALTER の後に
//! Parse 時の型を宣言して Parse し直した文）と Describe(S)・Bind・Execute の結果が一致することを固定する。

use engine::sql::params::DeclaredParamType as D;

use crate::sql3737_common::brief;
use crate::sql3745_common::{
    auto_ok, new_core, observe, operator, parse, probe_auto, texts, tx, tx_ok,
};

const CT: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, ni INTEGER, st TEXT, bt BIGINT)";

/// 列ごとの変更前後。`(列, ALTER の型句, 変更前の宣言型, 変更後の宣言型, 変更後のリテラル)`。
const COLS: [(&str, &str, D, D, &str); 3] = [
    ("ni", "BIGINT", D::Int4, D::Int8, "5"),
    ("st", "BIGINT USING st::BIGINT", D::Text, D::Int8, "5"),
    ("bt", "TEXT", D::Int8, D::Text, "'5'"),
];

/// 位置。`(名前, 拡張クエリの文, 簡易クエリの文（`{lit}` を置換）, 値, 宣言型の並び（`old` は変更前の型、`new` は変更後の型）)`。
const POSITIONS: [(&str, &str, &str, &[&str]); 5] = [
    (
        "insert_values",
        "INSERT INTO t (id, {c}) VALUES ($1, $2) USING OPERATION_ID 'o1'",
        "INSERT INTO t (id, {c}) VALUES (2, {lit}) USING OPERATION_ID 'o1'",
        &["2", "5"],
    ),
    (
        "update_set",
        "UPDATE t SET {c} = $1 WHERE id = $2 USING OPERATION_ID 'o1'",
        "UPDATE t SET {c} = {lit} WHERE id = 1 USING OPERATION_ID 'o1'",
        &["5", "1"],
    ),
    (
        "where",
        "SELECT id FROM t WHERE {c} = $1",
        "SELECT id FROM t WHERE {c} = {lit}",
        &["5"],
    ),
    (
        "on_conflict",
        "INSERT INTO t (id, {c}) VALUES ($1, NULL) ON CONFLICT (id) DO UPDATE SET {c} = {c} + $2 USING OPERATION_ID 'o1'",
        "INSERT INTO t (id, {c}) VALUES (1, NULL) ON CONFLICT (id) DO UPDATE SET {c} = {c} + 5 USING OPERATION_ID 'o1'",
        &["1", "5"],
    ),
    (
        "returning_param",
        "INSERT INTO t (id) VALUES ($1) RETURNING ({c} = $2) USING OPERATION_ID 'o1'",
        "INSERT INTO t (id) VALUES (2) RETURNING ({c} = {lit}) USING OPERATION_ID 'o1'",
        &["2", "5"],
    ),
];

fn declared_for(pos: &str, old: &D) -> Vec<Option<D>> {
    match pos {
        "insert_values" => vec![Some(D::Int8), Some(*old)],
        "update_set" => vec![Some(*old), Some(D::Int8)],
        "where" => vec![Some(*old)],
        "on_conflict" => vec![Some(D::Int8), Some(*old)],
        _ => vec![Some(D::Int8), Some(*old)],
    }
}

fn world() -> (engine::core::EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core("sql3745-matrix");
    auto_ok(&core, "alice", CT);
    auto_ok(
        &core,
        "alice",
        "INSERT INTO t (id) VALUES (1) USING OPERATION_ID 'seed'",
    );
    (core, g)
}

/// 1 セルの観測（`dump` と検証で共有する）。
struct Cell {
    /// Parse が拒否した場合の `<SQLSTATE>: <文言>`。
    parse_error: Option<String>,
    /// ALTER を流す前の観測（基準）。
    base: Option<crate::sql3745_common::Ext>,
    /// ALTER の後の観測。
    after: Option<crate::sql3745_common::Ext>,
    /// 同じ文を ALTER の後に簡易クエリで流した結果の簡約表示。
    simple: Option<String>,
    /// 新しい型を前提に再 Parse・再 Bind して流した結果の簡約表示（対照）。
    control: Option<String>,
    /// 基準の世界（ALTER の後に Parse 時の型を全スロット宣言して Parse し直した文）の `describe|bind|execute`
    /// （Parse が拒否したら `PARSE <エラー>`。Issue #3823）。
    oracle: Option<String>,
    /// ROLLBACK の後の確定済みの行（書き込みが無いこと）。
    committed: String,
}

fn run_cell(col: usize, pos: usize, declared: bool) -> Cell {
    let (c, alter, old, new, lit) = &COLS[col];
    let (_, tmpl, simple_tmpl, vals) = &POSITIONS[pos];
    let sql = tmpl.replace("{c}", c);
    let name = POSITIONS[pos].0;
    let decl = if declared {
        declared_for(name, old)
    } else {
        vec![]
    };
    let mut cell = Cell {
        parse_error: None,
        base: None,
        after: None,
        simple: None,
        control: None,
        oracle: None,
        committed: String::new(),
    };
    // 基準と ALTER 後の観測（同じ Tx の中。基準の文は別の世界で流す）。
    {
        let (core, _g) = world();
        let mut s = operator("alice");
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        match parse(&core, &s, &t, &sql, &decl) {
            Err(e) => {
                cell.parse_error = Some(e);
                return cell;
            }
            Ok(p) => cell.base = Some(observe(&core, "alice", &mut s, &mut t, &p, &texts(vals))),
        }
    }
    {
        let (core, _g) = world();
        let mut s = operator("alice");
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        let p = parse(&core, &s, &t, &sql, &decl).expect("parse");
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            &format!("ALTER TABLE t ALTER COLUMN {c} TYPE {alter}"),
        );
        cell.after = Some(observe(&core, "alice", &mut s, &mut t, &p, &texts(vals)));
        tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
        cell.committed = probe_auto(&core, "alice", "SELECT id, ni, st, bt FROM t ORDER BY id");
    }
    // 簡易クエリ
    {
        let (core, _g) = world();
        let mut s = operator("alice");
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            &format!("ALTER TABLE t ALTER COLUMN {c} TYPE {alter}"),
        );
        let q = simple_tmpl.replace("{c}", c).replace("{lit}", lit);
        cell.simple = Some(brief(&tx(&core, "alice", &mut s, &mut t, &q)));
    }
    // 対照: ALTER の後に新しい型で再 Parse・再 Bind
    {
        let (core, _g) = world();
        let mut s = operator("alice");
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            &format!("ALTER TABLE t ALTER COLUMN {c} TYPE {alter}"),
        );
        let ndecl = if declared {
            declared_for(name, new)
        } else {
            vec![]
        };
        cell.control = Some(match parse(&core, &s, &t, &sql, &ndecl) {
            Err(e) => format!("PARSE {e}"),
            Ok(p) => {
                let o = observe(&core, "alice", &mut s, &mut t, &p, &texts(vals));
                format!("{}|{}|{}", o.describe_s, o.bind, o.execute)
            }
        });
    }
    // 基準の世界: ALTER の後に、Parse 時の型を全スロット宣言して Parse し直した文（Issue #3823）。
    {
        let (core, _g) = world();
        let mut s = operator("alice");
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            &format!("ALTER TABLE t ALTER COLUMN {c} TYPE {alter}"),
        );
        cell.oracle = Some(match parse(&core, &s, &t, &sql, &declared_for(name, old)) {
            Err(e) => format!("PARSE {e}"),
            Ok(p) => {
                let o = observe(&core, "alice", &mut s, &mut t, &p, &texts(vals));
                format!("{}|{}|{}", o.describe_s, o.bind, o.execute)
            }
        });
    }
    cell
}

const PARAM_MISSING: &str =
    "42601: unsupported SQL syntax: parameter placeholder $2 is not supported at this position";
const PLUS_ON_TEXT: &str =
    "42883: undefined function: operator does not exist: + for the column type";

/// ALTER の後に Describe(S)・Bind が返す拒否（両段で同じ）。`None` は Parse 時の型で再解析して受理する形（Issue #3823）。
/// Parse 時の型を宣言として再解析した結果が型の食い違い（`42804`・`42883`）になる形は、宣言の有無を問わず PG17 と
/// 同じ SQLSTATE で返す（Issue #3824）。
fn expected_after(col: &str, pos: &str) -> Option<&'static str> {
    match (col, pos) {
        ("st", "insert_values") => Some(
            "42804: datatype mismatch: parameter $2 of type text cannot be assigned to a column of type bigint",
        ),
        ("st", "update_set") => Some(
            "42804: datatype mismatch: parameter $1 of type text cannot be assigned to a column of type bigint",
        ),
        ("st", "where") => Some(
            "42883: undefined function: operator does not exist: bigint and text (parameter $1)",
        ),
        ("bt", "where") => Some(
            "42883: undefined function: operator does not exist: text and bigint (parameter $1)",
        ),
        ("bt", "on_conflict") => Some(PLUS_ON_TEXT),
        _ => None,
    }
}

/// 位置 × 型 × 宣言の全セル。受理する形（`ni` の 4 位置・`bt` の INSERT・UPDATE）は Describe(S)・Bind・Execute が基準の世界と
/// 一致し、Tx の中で行を書き、ROLLBACK の後に残らない。拒否する形は Describe(S)・Bind の入口で、Execute へ進まず、
/// Tx は `InTransaction` のまま（`Failed` は Execute の失敗だけ）で行を書かない。拒否は PG17 と Bind が一致し、
/// Describe(S) だけが意図的な差（PG17 は引数 OID を返した後に拒否する。理由は設計記録の #3823 の節）。
// intentional: docs/design/explicit-transaction.md
#[test]
#[allow(clippy::needless_range_loop)] // 添字は `run_cell` へそのまま渡す
fn every_position_and_type_follows_the_parse_time_types_after_alter() {
    let mut parse_rejected = 0;
    let mut accepted = 0;
    let mut rejected = 0;
    for col in 0..COLS.len() {
        for pos in 0..POSITIONS.len() {
            for declared in [false, true] {
                let (c, _, _, _, _) = &COLS[col];
                let name = POSITIONS[pos].0;
                let label = format!("{c}/{name}/declared={declared}");
                let cell = run_cell(col, pos, declared);
                if let Some(e) = &cell.parse_error {
                    // Parse の段で固定の拒否（`$n` を置けない位置・列型に使えない演算子）。ALTER の前に決まる。
                    let want = match (*c, name) {
                        (_, "returning_param") => PARAM_MISSING,
                        ("st", "on_conflict") => PLUS_ON_TEXT,
                        other => panic!("unexpected parse rejection {other:?}: {e}"),
                    };
                    assert_eq!(e, want, "{label}");
                    parse_rejected += 1;
                    continue;
                }
                let base = cell.base.expect("base");
                assert_eq!(base.describe_s, "ok", "{label}");
                assert_eq!(base.bind, "ok", "{label}");
                assert_eq!(base.status, "InTransaction", "{label}");
                let after = cell.after.expect("after");
                assert_eq!(cell.committed, "1,NULL,NULL,NULL", "{label}");
                match expected_after(c, name) {
                    Some(want) => {
                        assert_eq!(after.describe_s, want, "{label}");
                        assert_eq!(after.bind, want, "{label}");
                        assert_eq!(after.execute, "skipped", "{label}");
                        assert_eq!(after.status, "InTransaction", "{label}");
                        rejected += 1;
                    }
                    None => {
                        let oracle = cell.oracle.expect("oracle");
                        assert_eq!(
                            format!("{}|{}|{}", after.describe_s, after.bind, after.execute),
                            oracle,
                            "{label}"
                        );
                        assert_eq!(after.describe_s, "ok", "{label}");
                        assert_eq!(after.bind, "ok", "{label}");
                        assert_eq!(after.execute, base.execute, "{label}");
                        accepted += 1;
                    }
                }
                // 簡易クエリ・再 Parse の対照は、列型を変えた後の新しい型で通る（`+` が使えない列型だけは同じ拒否）。
                let (want_simple, want_control) = if (*c, name) == ("bt", "on_conflict") {
                    (PLUS_ON_TEXT.to_string(), format!("PARSE {PLUS_ON_TEXT}"))
                } else {
                    (base.execute.clone(), format!("ok|ok|{}", base.execute))
                };
                assert_eq!(cell.simple.expect("simple"), want_simple, "{label}");
                assert_eq!(cell.control.expect("control"), want_control, "{label}");
            }
        }
    }
    // 3 型 × 5 位置 × 宣言 2 通り = 30 セル。Parse の段で拒否される 8 セルを除く 22 セルのうち、12 セルが受理、10 セルが拒否。
    assert_eq!(parse_rejected, 8);
    assert_eq!(accepted, 12);
    assert_eq!(rejected, 10);
}
/// 受理される基準（ALTER 前）の文の絶対値。拒否が「元から通らない文」ではないことの根拠。
#[test]
fn baselines_before_alter_are_accepted_with_exact_outcomes() {
    let insert = run_cell(0, 0, false).base.expect("base");
    assert_eq!(
        insert.execute,
        "Insert(InsertOutcome { rows_affected: 1, incremental: None })"
    );
    let update = run_cell(0, 1, true).base.expect("base");
    assert_eq!(update.execute, "UPDATE 1");
    let select = run_cell(2, 2, false).base.expect("base");
    assert_eq!(select.execute, "ROWS []");
}
