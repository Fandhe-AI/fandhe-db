//! DDL を積んだ Tx の `UPDATE ... FROM`・`DELETE ... USING` で、`WHERE`・`SET`・`RETURNING` の副問い合わせ経由でビューが
//! 展開される形の受理と拒否の行列（SQL-53・SQL-80・TABLE-45 のポインタ、Issue #4231。設計記録:
//! `docs/design/explicit-transaction.md` の「#4231 の実装記録」）。
//!
//! 各形を、内側の読み取り先（実表・確定済みのビュー・同じ Tx で作ったビュー）× 簡易・拡張 × 基準（DDL を autocommit で先に
//! 確定させた世界）・DDL 済みの Tx で流し、観測を絶対値の表で固定する。DDL 済みの Tx が基準より広く通る形は無く、
//! 受理する形は結果が基準と一致する。

use crate::sql3743_common::{auto, code, ext, ok, operator, run, shown, world};
use crate::sql4231_common::*;

/// 副問い合わせの形。`{S}` が内側の読み取り先。`(名前, 文)`。
const SHAPES: [(&str, &str); 10] = [
    (
        "upd-where-in",
        "UPDATE t SET extra = 'x' FROM u WHERE t.id = u.id AND t.id IN (SELECT s.id FROM {S} AS s)",
    ),
    (
        "upd-where-exists",
        "UPDATE t SET extra = 'x' FROM u WHERE t.id = u.id AND EXISTS (SELECT 1 FROM {S} AS s WHERE s.id = t.id)",
    ),
    (
        "upd-where-scalar",
        "UPDATE t SET extra = 'x' FROM u WHERE t.id = u.id AND t.id = (SELECT max(s.id) FROM {S} AS s)",
    ),
    (
        "upd-set-scalar",
        "UPDATE t SET extra = (SELECT s.body FROM {S} AS s WHERE s.id = u.id) FROM u WHERE t.id = u.id",
    ),
    (
        "upd-set-row",
        "UPDATE t SET (extra, body) = (SELECT s.body, s.body FROM {S} AS s WHERE s.id = u.id) FROM u WHERE t.id = u.id",
    ),
    (
        "upd-returning",
        "UPDATE t SET extra = u.body FROM u WHERE t.id = u.id RETURNING (SELECT count(*) FROM {S} AS s)",
    ),
    (
        "del-where-in",
        "DELETE FROM t USING u WHERE t.id = u.id AND t.id IN (SELECT s.id FROM {S} AS s)",
    ),
    (
        "del-where-exists",
        "DELETE FROM t USING u WHERE t.id = u.id AND EXISTS (SELECT 1 FROM {S} AS s WHERE s.id = t.id)",
    ),
    (
        "del-where-scalar",
        "DELETE FROM t USING u WHERE t.id = u.id AND t.id = (SELECT max(s.id) FROM {S} AS s)",
    ),
    (
        "del-returning",
        "DELETE FROM t USING u WHERE t.id = u.id RETURNING (SELECT count(*) FROM {S} AS s)",
    ),
];

/// 内側の読み取り先: 実表 `u`・確定済みのビュー `v`・同じ Tx で作ったビュー `vn`。
const SOURCES: [&str; 3] = ["u", "v", "vn"];

const VIEW_V: &str = "CREATE VIEW v AS SELECT id, body FROM u";
const VIEW_VN: &str = "CREATE VIEW vn AS SELECT id, body FROM u";

/// 1 セルの観測。`base` が真なら DDL（と同じ Tx で作るビュー）を先に確定させた世界。
fn cell(label: &str, stmt: &str, src: &str, extended: bool, base: bool) -> String {
    let w = world(&format!("sql4231vs-{label}-{src}-{extended}-{base}"));
    seed(&w, false, true, 0);
    let mut op = operator("alice");
    auto(&w, "alice", &mut op, VIEW_V);
    if base {
        auto(&w, "alice", &mut op, DDL);
        auto(&w, "alice", &mut op, VIEW_VN);
    }
    let mut s = operator("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    if !base {
        ok(&w.core, "alice", &mut s, &mut t, VIEW_VN);
        ok(&w.core, "alice", &mut s, &mut t, DDL);
    }
    let q = stmt.replace("{S}", src);
    let r = if extended {
        ext(&w.core, "alice", &mut s, &mut t, &q)
    } else {
        run(&w.core, "alice", &mut s, &mut t, &q)
    };
    let mut out = format!("{} [{:?}]", brief(&r), t.status());
    if r.is_ok() {
        out.push_str(&format!(
            " {}",
            shown(&run(&w.core, "alice", &mut s, &mut t, READ_T))
        ));
    }
    let _ = run(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
    out
}

fn brief(r: &Result<engine::sql::SqlOutcome, engine::sql::allowlist::SqlSurfaceError>) -> String {
    match r {
        Ok(engine::sql::SqlOutcome::Returning(q)) => format!("DML {}", q.rows_affected),
        Ok(engine::sql::SqlOutcome::Update(u)) => format!("DML {}", u.rows_affected),
        Ok(engine::sql::SqlOutcome::Delete(d)) => format!("DML {}", d.rows_affected),
        Ok(other) => format!("{other:?}"),
        Err(e) => format!("{}: {}", code(r), e),
    }
}

/// DDL 済みの Tx は基準より広く通らない: 受理するなら結果が基準と一致し、基準が拒否ならどちらも拒否で SQLSTATE が一致する
/// （基準が受理して DDL 済みの Tx だけ拒否する形は固定文言の `0A000`）。
// tracked: #3534, #4333
#[test]
fn view_subqueries_in_joined_dml_never_pass_wider_than_the_oracle() {
    let mut bad = Vec::new();
    for (label, stmt) in SHAPES {
        for src in SOURCES {
            for extended in [false, true] {
                let base = cell(label, stmt, src, extended, true);
                let ddl = cell(label, stmt, src, extended, false);
                let base_ok = base.starts_with("DML");
                let ddl_ok = ddl.starts_with("DML");
                let fine = if ddl_ok {
                    base == ddl
                } else if base_ok {
                    ddl.starts_with("0A000")
                } else {
                    base.split(':').next() == ddl.split(':').next()
                };
                if !fine {
                    bad.push(format!("{label} / {src} / ext={extended}: {base} => {ddl}"));
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// 形ごとの拒否の SQLSTATE・文言（autocommit・DDL 済みの Tx・簡易・拡張・内側の読み取り先によらず同一）。構文段の拒否は
/// ビューの展開に到達する前で、内側の読み取り先が実表でも同じため、ビュー経由で受理される形は存在しない。
fn expected(label: &str) -> &'static str {
    match label {
        "upd-where-in" | "del-where-in" => {
            "42601: unsupported SQL syntax: expected string literal, got Some(Keyword(Select))"
        }
        "upd-where-exists" | "del-where-exists" => {
            "42601: unsupported SQL syntax: unsupported JOIN WHERE predicate shape"
        }
        "upd-where-scalar" | "del-where-scalar" => {
            "42601: unsupported SQL syntax: unsupported JOIN WHERE literal, got Some(Punct('('))"
        }
        "upd-set-scalar" | "upd-returning" | "del-returning" => {
            "42601: unsupported SQL syntax: unsupported expression term near Some(Keyword(Select))"
        }
        "upd-set-row" => {
            "0A000: feature not supported: multiple-column UPDATE with a subquery source is not supported"
        }
        _ => "unknown",
    }
}

/// 全セルの絶対値: 基準・DDL 済みの Tx とも同じ拒否で、簡易クエリは Tx を `Failed` にし、拡張クエリは Parse の段で止まって
/// `InTransaction` のまま。副問い合わせ経由でビューが展開される形は受理されない。
// tracked: #3534
#[test]
fn view_subquery_matrix_is_pinned() {
    for (label, stmt) in SHAPES {
        for src in SOURCES {
            for extended in [false, true] {
                let state = if extended { "InTransaction" } else { "Failed" };
                let want = format!("{} [{state}]", expected(label));
                for base in [true, false] {
                    assert_eq!(
                        cell(label, stmt, src, extended, base),
                        want,
                        "{label} / {src} / ext={extended} base={base}"
                    );
                }
            }
        }
    }
}
