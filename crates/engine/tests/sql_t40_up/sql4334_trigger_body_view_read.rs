//! DDL 済みの Tx で発火するトリガ本体が読むビュー（Issue #4334。SQL-80・TABLE-43・TABLE-45 のポインタ）。
//! 比較対象は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。起点（UPDATE・DELETE・
//! INSERT VALUES・INSERT ... SELECT）と本体の形を簡易・拡張クエリの両方で比べ、結果・Tx 内の観測・COMMIT 後の
//! 状態の一致に加えて絶対値（受理か SQLSTATE）を固定する。

use crate::sql3737_common::{run_script_ddl, Ddl, PROBE_SET};
use crate::sql3772_common::{after_row_trigger, body_fn};

const PRE: [&str; 3] = [
    "CREATE TABLE vsrc (k INTEGER)",
    "INSERT INTO vsrc (k) VALUES (4) USING OPERATION_ID 'vs1'",
    "CREATE VIEW vw AS SELECT k FROM vsrc",
];

const AUDIT: &str = "INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, x, 1);";

/// (ラベル, 本体, 積む DDL, 期待: `None` は受理して発火、`Some` は起点の文の SQLSTATE)
type Shape = (
    &'static str,
    &'static str,
    &'static str,
    Option<&'static str>,
);

const SHAPES: &[Shape] = &[
    (
        "live view",
        "SELECT k INTO x FROM vw;",
        "CREATE TABLE pubx (k INTEGER)",
        None,
    ),
    (
        "fresh view",
        "SELECT k INTO x FROM vw2;",
        "CREATE VIEW vw2 AS SELECT k FROM vsrc",
        None,
    ),
    (
        "aggregate over a view",
        "SELECT count(*) INTO x FROM vw;",
        "CREATE TABLE pubx (k INTEGER)",
        None,
    ),
    (
        "fresh view over a fresh view",
        "SELECT k INTO x FROM vw3;",
        "CREATE VIEW vw2 AS SELECT k FROM vsrc; CREATE VIEW vw3 AS SELECT k FROM vw2",
        None,
    ),
    (
        "dropped view",
        "SELECT k INTO x FROM vw;",
        "DROP VIEW vw",
        Some("42P01"),
    ),
];

fn ddls_of(ddl: &str) -> Vec<&str> {
    ddl.split("; ").collect()
}

fn run(
    label: &str,
    shape: &Shape,
    event: &str,
    stmt: &str,
    extended: bool,
    ddl: Ddl,
) -> crate::sql3737_common::Run {
    let mut extra: Vec<String> = PRE.iter().map(|s| s.to_string()).collect();
    extra.push(body_fn(&format!("{} {AUDIT}", shape.1)));
    extra.push(after_row_trigger(event));
    let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
    run_script_ddl(
        label,
        &ddls_of(shape.2),
        ddl,
        extended,
        &extra,
        &[stmt],
        &PROBE_SET,
        "COMMIT",
    )
}

/// 起点の種類ごとに、オラクルと一致し、受理は発火、拒否は固定の SQLSTATE で部分適用を残さない。
#[test]
fn view_reads_in_bodies_match_the_oracle() {
    let origins = [
        ("UPDATE", "UPDATE s.t SET v = 0 WHERE id = 1"),
        ("DELETE", "DELETE FROM s.t WHERE id = 1"),
        (
            "INSERT",
            "INSERT INTO s.t (id, v, w) VALUES (9, 9, 90) USING OPERATION_ID 'o9'",
        ),
        (
            "INSERT",
            "INSERT INTO s.t (id, v, w) SELECT id + 100, v, w FROM s.t WHERE id = 1 USING OPERATION_ID 'o10'",
        ),
    ];
    let mut bad = Vec::new();
    for shape in SHAPES {
        for (event, stmt) in origins {
            for extended in [false, true] {
                let tag = format!("{} {event} {extended}", shape.0);
                let oracle = run("o4334", shape, event, stmt, extended, Ddl::Committed);
                let got = run("t4334", shape, event, stmt, extended, Ddl::InTx);
                eprintln!(
                    "TB {tag} => {:?} {:?} | {:?}",
                    got.stmts, got.after, oracle.stmts
                );
                let same = got.stmts == oracle.stmts
                    && got.after == oracle.after
                    && got.probes == oracle.probes;
                let first = &got.stmts[0];
                let abs = match shape.3 {
                    None => first.ends_with("[InTransaction]") && got.after[0].starts_with("g,"),
                    Some(code) => first.starts_with(code) && got.after[0].is_empty(),
                };
                if !same || !abs {
                    bad.push(format!("{tag}: {got:?} / {oracle:?}"));
                }
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// 本体の実行器が受け付けない形（ビューを読む JOIN・集合演算・部分クエリつき DML）は、オラクルと一致するか、
/// 固定文言の `0A000` で閉じる。閉じるときは名前を含まず、部分適用を残さない。
#[test]
fn unsupported_body_forms_match_the_oracle_or_close_with_a_fixed_message() {
    let bodies = [
        "SELECT k INTO x FROM vw JOIN vsrc ON vw.k = vsrc.k;",
        "SELECT k INTO x FROM vw UNION SELECT k FROM vsrc;",
        "UPDATE audit SET n = 2 WHERE o IN (SELECT k FROM vw);",
        "DELETE FROM audit WHERE o IN (SELECT k FROM vw);",
    ];
    let mut bad = Vec::new();
    for body in bodies {
        for extended in [false, true] {
            let shape: Shape = ("closed", body, "CREATE TABLE pubx (k INTEGER)", None);
            let origin = "UPDATE s.t SET v = 0 WHERE id = 1";
            let oracle = run_body("c4334o", body, extended, Ddl::Committed, origin);
            let got = run_body("c4334t", body, extended, Ddl::InTx, origin);
            let _ = shape;
            eprintln!(
                "CL {body} {extended} => {:?} | {:?}",
                got.stmts, oracle.stmts
            );
            let first = &got.stmts[0];
            let same = got.stmts == oracle.stmts && got.after == oracle.after;
            let closed = first.starts_with("0A000")
                && first.ends_with("[Failed]")
                && !first.contains("vw")
                && !first.contains("vsrc")
                && got.after[0].is_empty()
                && got.after[1] == "1,1,10;2,2,20;3,3,30";
            if !(same || closed) {
                bad.push(format!("{body} {extended}: {got:?} / {oracle:?}"));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// 名前を置き換える DDL（`removed` の印）の後は、本体のビュー読み取りを開かず、オラクルと一致するか固定文言の
/// `0A000` で閉じる。
#[test]
fn replaced_views_keep_body_reads_closed_or_match_the_oracle() {
    let body = format!("SELECT k INTO x FROM vw; {AUDIT}");
    let origin = "UPDATE s.t SET v = 0 WHERE id = 1";
    let mut bad = Vec::new();
    for extended in [false, true] {
        let ddl = "CREATE OR REPLACE VIEW vw AS SELECT k FROM vsrc";
        let oracle = run_body_ddl("p4334o", &body, extended, Ddl::Committed, origin, ddl);
        let got = run_body_ddl("p4334t", &body, extended, Ddl::InTx, origin, ddl);
        eprintln!("RP {extended} => {:?} | {:?}", got.stmts, oracle.stmts);
        let first = &got.stmts[0];
        let same = got.stmts == oracle.stmts && got.after == oracle.after;
        let closed = first.starts_with("0A000")
            && first.ends_with("[Failed]")
            && !first.contains("vw")
            && got.after[0].is_empty();
        if !(same || closed) {
            bad.push(format!("{extended}: {got:?} / {oracle:?}"));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

fn run_body(
    label: &str,
    body: &str,
    extended: bool,
    ddl: Ddl,
    origin: &str,
) -> crate::sql3737_common::Run {
    run_body_ddl(
        label,
        body,
        extended,
        ddl,
        origin,
        "CREATE TABLE pubx (k INTEGER)",
    )
}

fn run_body_ddl(
    label: &str,
    body: &str,
    extended: bool,
    ddl: Ddl,
    origin: &str,
    ddl_stmt: &str,
) -> crate::sql3737_common::Run {
    let mut extra: Vec<String> = PRE.iter().map(|s| s.to_string()).collect();
    extra.push(body_fn(body));
    extra.push(after_row_trigger("UPDATE"));
    let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
    run_script_ddl(
        label,
        &[ddl_stmt],
        ddl,
        extended,
        &extra,
        &[origin],
        &PROBE_SET,
        "COMMIT",
    )
}
