//! DDL 済みの Tx で発火するトリガの本体が読むカタログ（列・表・ビュー・SEQUENCE・ENUM 型・ルーチン）を、
//! 同じ Tx の DDL の後の定義に揃えて固定する結合テスト（Issue #3772。SQL-80・TABLE-45 のポインタ。
//! 設計記録: `docs/design/explicit-transaction.md` の「#3772 の実装記録」と、#3737 の棚卸し表）。
//!
//! 比較対象は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。起点（UPDATE・DELETE・
//! INSERT VALUES・INSERT ... SELECT。DROP TABLE の後の `dropped` の Tx を含む）と本体の形の全組み合わせを、簡易・拡張クエリの
//! 両方で比べ、結果・タグ・SQLSTATE・Tx 内の観測・終端後の状態の一致に加えて絶対値（発火件数・SQLSTATE）を固定する。
//! 古い定義で通らないこと（DROP 済みの表・ビュー・列は不在、語彙外の ENUM ラベルは拒否）も同じ表で固定する。
//! 受理の形（本ファイルの前半）と、受け皿つきの拒否の形（`tracked:` 注記つきの後半）はテスト関数を分けている。

use crate::sql3737_common::probe_auto;
use crate::sql3737_common::{assert_oracle_ddl, run_script_ddl, Ddl, Run, PROBE_SET};
use crate::sql3737_txn_update_delete_triggers::{auto, ddl_session, new_core, tx, tx_ok, SETUP};
use crate::sql3772_common::{after_row_trigger, body_fn};

/// 本体の形ごとの期待。
#[derive(Clone, Copy)]
enum Expect {
    /// 監査表へ 1 行入る（`audit` の `n` が 1）。
    Fires,
    /// 本体が ENUM 列の表 `em` へ `'a'` を 1 行入れる。
    EnumRow,
    /// 起点の文が SQLSTATE で失敗し、Tx は `Failed`。監査行・対象表の変更は残らない。
    Fails(&'static str),
}

struct Body {
    label: &'static str,
    /// DDL を積む世界・確定させる世界の前に autocommit で流す準備（本体関数・トリガの前）。
    pre: &'static [&'static str],
    /// Tx に積む DDL（比較対象の世界では先に確定させる）。
    ddls: &'static [&'static str],
    /// トリガ関数の本体（`BEGIN` と `RETURN NULL; END` の間）。
    body: &'static str,
    expect: Expect,
}

const AUDIT_Z: &str = "INSERT INTO audit (tg, op, o, n, z) VALUES (TG_NAME, TG_OP, NULL, 1, 7);";
const AUDIT_N1: &str = "INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, NULL, 1);";

const BODIES: &[Body] = &[
    // (a) 同じ Tx で足した列。
    Body {
        label: "col",
        pre: &[],
        ddls: &["ALTER TABLE audit ADD COLUMN z INTEGER"],
        body: AUDIT_Z,
        expect: Expect::Fires,
    },
    // (a) の裏: 同じ Tx で落とした列は旧定義で通らない。
    Body {
        label: "dropped-col",
        pre: &["CREATE TABLE ev (a INTEGER, b INTEGER)"],
        ddls: &["ALTER TABLE ev DROP COLUMN b"],
        body: "INSERT INTO ev (a, b) VALUES (1, 2);",
        expect: Expect::Fails("42703"),
    },
    // (b) DROP 済みの表。
    Body {
        label: "dropped-table",
        pre: &["CREATE TABLE side (k INTEGER)"],
        ddls: &["DROP TABLE side"],
        body: "INSERT INTO side (k) VALUES (1);",
        expect: Expect::Fails("42P01"),
    },
    // (c) DROP 済みのビュー。
    Body {
        label: "dropped-view",
        pre: &[
            "CREATE TABLE vsrc (k INTEGER)",
            "INSERT INTO vsrc (k) VALUES (4) USING OPERATION_ID 'vs1'",
            "CREATE VIEW vw AS SELECT k FROM vsrc",
        ],
        ddls: &["DROP VIEW vw"],
        body: "SELECT k INTO x FROM vw; INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, x, 1);",
        expect: Expect::Fails("42P01"),
    },
    // (d) の対照: 同じ Tx で作った SEQUENCE は本体の採番が読む（DROP 済みは別テスト）。
    Body {
        label: "new-sequence",
        pre: &[],
        ddls: &["CREATE SEQUENCE sq2"],
        body: "INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, nextval('sq2'), 1);",
        expect: Expect::Fires,
    },
    // (e) 同じ Tx で作った ENUM 型と、その列の表。
    Body {
        label: "enum-column",
        pre: &[],
        ddls: &[
            "CREATE TYPE mood AS ENUM ('a', 'b')",
            "CREATE TABLE em (m mood)",
        ],
        body: "INSERT INTO em (m) VALUES ('a');",
        expect: Expect::EnumRow,
    },
    // (e) の裏: 語彙外のラベルは両世界で同じ SQLSTATE。
    Body {
        label: "enum-bad-label",
        pre: &[],
        ddls: &[
            "CREATE TYPE mood AS ENUM ('a', 'b')",
            "CREATE TABLE em (m mood)",
        ],
        body: "INSERT INTO em (m) VALUES ('zz');",
        expect: Expect::Fails("22P02"),
    },
    // 本体の中の ENUM へのキャストは、比較対象の世界でも型が引けない（両世界で同じ。今回の範囲では変えない）。
    Body {
        label: "enum-cast",
        pre: &[],
        ddls: &[
            "CREATE TYPE mood AS ENUM ('a', 'b')",
            "CREATE TABLE em (m mood)",
        ],
        body: "SELECT count(*) INTO x FROM em WHERE m = 'a'::mood; INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, x, 1);",
        expect: Expect::Fails("42704"),
    },
    // 関数: 本体からのルーチン呼び出しは解析の段で不在（両世界で同じ。UDF 登録が空の派生セッションで流れる）。
    Body {
        label: "routine-call",
        pre: &["CREATE FUNCTION h(a INTEGER) RETURNS INTEGER LANGUAGE plpgsql AS $$ BEGIN RETURN a; END $$"],
        ddls: &["ALTER TABLE audit ADD COLUMN z INTEGER"],
        body: "x := h(1); INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, x, 1);",
        expect: Expect::Fails("42883"),
    },
];

/// 起点: (ラベル, トリガのイベント, 起点の文)。
const ORIGINS: &[(&str, &str, &str)] = &[
    ("update", "UPDATE", "UPDATE s.t SET v = 0 WHERE id = 1"),
    ("delete", "DELETE", "DELETE FROM s.t WHERE id = 1"),
    (
        "update-from",
        "UPDATE",
        "UPDATE s.t AS x SET v = 0 FROM s.par AS p WHERE x.id = p.id",
    ),
    (
        "delete-using",
        "DELETE",
        "DELETE FROM s.t AS x USING s.par AS p WHERE x.id = p.id",
    ),
    (
        "insert",
        "INSERT",
        "INSERT INTO s.t (id, v, w) VALUES (9, 9, 90) USING OPERATION_ID 'o9'",
    ),
    (
        "insert-select",
        "INSERT",
        "INSERT INTO s.t (id, v, w) SELECT id + 100, v, w FROM s.t WHERE id = 1 USING OPERATION_ID 'o10'",
    ),
    (
        "merge-update",
        "UPDATE",
        "MERGE INTO s.t AS x USING s.par AS p ON x.id = p.id WHEN MATCHED THEN UPDATE SET v = 0",
    ),
    (
        "merge-delete",
        "DELETE",
        "MERGE INTO s.t AS x USING s.par AS p ON x.id = p.id WHEN MATCHED THEN DELETE",
    ),
    (
        "merge-insert",
        "INSERT",
        "MERGE INTO s.t AS x USING s.par AS p ON x.id = p.id AND x.v < 0 WHEN NOT MATCHED THEN INSERT (id, v, w) VALUES (p.id + 100, 9, 90)",
    ),
];

/// 世界を `extra`（準備・本体関数・トリガ）と DDL 列で組み、比較対象との一致を確かめて DDL 済みの簡易の観測を返す。
fn run(label: &str, body: &Body, event: &str, stmt: &str, with_dropped: bool) -> Run {
    let mut extra: Vec<String> = body.pre.iter().map(|s| s.to_string()).collect();
    extra.push("CREATE TABLE dx (k INTEGER)".to_string());
    extra.push(body_fn(body.body));
    extra.push(after_row_trigger(event));
    let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
    let mut ddls: Vec<&str> = body.ddls.to_vec();
    if with_dropped {
        ddls.push("DROP TABLE dx");
    }
    let mut probes: Vec<&str> = PROBE_SET.to_vec();
    if matches!(body.expect, Expect::EnumRow) {
        probes.push("SELECT m FROM em ORDER BY m");
    }
    assert_oracle_ddl(label, &ddls, &extra, &[stmt], &probes, "COMMIT")
}

/// 本体が読むカタログ（列・表・ビュー・SEQUENCE・ENUM 型・ルーチン）の読み取り元は、同じ Tx の DDL の後の定義に揃う。
/// 起点 9 種（Issue #3979 の `UPDATE ... FROM`・Issue #3980 の `DELETE ... USING`・Issue #3981 の `MERGE` の 3 形を含む） × 本体 9 形 × （DDL のみ・DROP TABLE の後の `dropped` を足した形）を、簡易・拡張クエリの両方でオラクルと比べ、
/// 発火件数・SQLSTATE・Tx の状態・部分適用の無さを絶対値で固定する（Issue #3772。#3737・#3770・#3771 の起点を含む）。
#[test]
fn body_reads_match_the_committed_ddl_oracle() {
    for body in BODIES {
        for (origin, event, stmt) in ORIGINS {
            for with_dropped in [false, true] {
                let label = format!("{}-{origin}-{with_dropped}", body.label);
                let got = run(&label, body, event, stmt, with_dropped);
                let first = &got.stmts[0];
                match body.expect {
                    Expect::Fires | Expect::EnumRow => {
                        assert!(first.ends_with("[InTransaction]"), "{label}: {first}");
                        assert_eq!(
                            got.probes[0].matches(';').count() + 1,
                            1,
                            "{label}: {:?}",
                            got.probes
                        );
                        assert_eq!(got.after[0], got.probes[0], "{label}: commit keeps audit");
                        if let Expect::EnumRow = body.expect {
                            assert_eq!(got.after[3], "a", "{label}");
                        } else {
                            assert!(got.after[0].ends_with(",1"), "{label}: {:?}", got.after);
                        }
                    }
                    Expect::Fails(code) => {
                        assert!(
                            first.starts_with(&format!("{code}:")) && first.ends_with("[Failed]"),
                            "{label}: {first}"
                        );
                        // 失敗した文は監査行も起点の変更も残さない（ROLLBACK の後の状態）。
                        assert_eq!(got.after[0], "", "{label}");
                        assert_eq!(got.after[1], "1,1,10;2,2,20;3,3,30", "{label}");
                        assert_eq!(got.after[2], "1", "{label}");
                    }
                }
            }
        }
    }
}

/// DDL 済みの Tx の `ROLLBACK` の後は、本体が読んだ DDL の効果（列・表・型・SEQUENCE）が確定済みカタログに残らない。
/// 各本体の形で DDL を積んで発火させた後に `ROLLBACK` し、確定済みの旧定義のまま（監査表の件数 0・対象表の値が元のまま）。
#[test]
fn rollback_after_body_reads_leaves_the_committed_catalog_unchanged() {
    for body in BODIES {
        let mut extra: Vec<String> = body.pre.iter().map(|s| s.to_string()).collect();
        extra.push(body_fn(body.body));
        extra.push(after_row_trigger("UPDATE"));
        let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
        let got = run_script_ddl(
            body.label,
            body.ddls,
            Ddl::InTx,
            false,
            &extra,
            &["UPDATE s.t SET v = 0 WHERE id = 1"],
            &PROBE_SET,
            "ROLLBACK",
        );
        assert_eq!(got.after[0], "", "{}", body.label);
        assert_eq!(got.after[1], "1,1,10;2,2,20;3,3,30", "{}", body.label);
    }
}

/// 生きているビューを本体が読む形（同じ Tx で無関係な DDL を積んだ後）と、同じ Tx で作ったビューを読む形は、DDL 済みの Tx では
/// 受理しない（ビュー経由の読み取りの重ね見が無いため。比較対象の世界は受理する）。生きているビューは固定文言の `0A000`、
/// 同じ Tx で作ったビューは確定済みカタログに無く `42P01`。いずれも Tx は `Failed` で部分適用を残さない。
/// 受け皿は #3769（ビュー経由の読み取りと同じ Tx で作ったビューの名前解決の受理）。
#[test]
// tracked: #3769
fn live_view_read_in_body_after_ddl_stays_rejected() {
    let pre = [
        "CREATE TABLE vsrc (k INTEGER)",
        "INSERT INTO vsrc (k) VALUES (4) USING OPERATION_ID 'vs1'",
        "CREATE VIEW vw AS SELECT k FROM vsrc",
    ];
    let live =
        "SELECT k INTO x FROM vw; INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, x, 1);";
    let fresh =
        "SELECT k INTO x FROM vw2; INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, x, 1);";
    // (ラベル, 本体, 積む DDL, DDL 済みの Tx の先頭)
    let cases = [
        ("live", live, "CREATE TABLE pubx (k INTEGER)", "0A000:"),
        (
            "fresh",
            fresh,
            "CREATE VIEW vw2 AS SELECT k FROM vsrc",
            "42P01:",
        ),
    ];
    for (label, body, ddl, want) in cases {
        let mut extra: Vec<String> = pre.iter().map(|s| s.to_string()).collect();
        extra.push(body_fn(body));
        extra.push(after_row_trigger("UPDATE"));
        let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
        for extended in [false, true] {
            let stmts = ["UPDATE s.t SET v = 0 WHERE id = 1"];
            let oracle = run_script_ddl(
                label,
                &[ddl],
                Ddl::Committed,
                extended,
                &extra,
                &stmts,
                &PROBE_SET,
                "COMMIT",
            );
            // 比較対象の世界は受理して発火する（対照として記録する）。
            assert_eq!(oracle.after[0], "g,UPDATE,4,1");
            let got = run_script_ddl(
                label,
                &[ddl],
                Ddl::InTx,
                extended,
                &extra,
                &stmts,
                &PROBE_SET,
                "COMMIT",
            );
            let first = &got.stmts[0];
            assert!(
                first.starts_with(want) && first.ends_with("[Failed]"),
                "{label}: {first}"
            );
            assert_eq!(got.after[0], "", "{label}");
            assert_eq!(got.after[1], "1,1,10;2,2,20;3,3,30", "{label}");
        }
    }
}

/// `removed` 印の形（SEQUENCE の `RENAME TO` の後）は、起点の文が本体より前に固定文言の `0A000` で閉じ、Tx は `Failed`。
/// 採番を消費せず（`ROLLBACK` の後も SEQUENCE は生きていて次の値は 1）、部分適用を残さない。比較対象の世界は、改名の
/// 後の本体の採番が `42P01`。受け皿は #3782（`RENAME TO` の後の参照）。`DROP SEQUENCE` の後は #3779 で受理した
/// （[`drop_sequence_body_matches_the_committed_oracle`]）。`DROP TYPE` の後は #3781 で受理した
/// （[`drop_type_body_matches_the_committed_oracle`]）。
#[test]
// tracked: #3782
fn removed_marks_close_the_tx_before_the_body_runs() {
    let seq_body = "INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, nextval('sq'), 1);";
    // (ラベル, 準備, DDL, 本体, 比較対象の世界の先頭)
    let cases = [(
        "rename-sequence",
        "CREATE SEQUENCE sq",
        "ALTER SEQUENCE sq RENAME TO sq2",
        seq_body,
        "42P01:",
    )];
    for (label, pre, ddl, body, oracle_first) in cases {
        let extra_s = [pre.to_string(), body_fn(body), after_row_trigger("UPDATE")];
        let extra: Vec<&str> = extra_s.iter().map(String::as_str).collect();
        let stmts = ["UPDATE s.t SET v = 0 WHERE id = 1"];
        for extended in [false, true] {
            let oracle = run_script_ddl(
                label,
                &[ddl],
                Ddl::Committed,
                extended,
                &extra,
                &stmts,
                &PROBE_SET,
                "COMMIT",
            );
            assert!(
                oracle.stmts[0].starts_with(oracle_first),
                "{label}: {:?}",
                oracle.stmts
            );
            let got = run_script_ddl(
                label,
                &[ddl],
                Ddl::InTx,
                extended,
                &extra,
                &stmts,
                &PROBE_SET,
                "COMMIT",
            );
            let first = &got.stmts[0];
            assert!(
                first.starts_with("0A000:") && first.ends_with("[Failed]"),
                "{label}: {first}"
            );
            assert_eq!(got.after[0], "", "{label}");
            assert_eq!(got.after[1], "1,1,10;2,2,20;3,3,30", "{label}");
        }
        if label == "rename-sequence" {
            // ROLLBACK の後も SEQUENCE は生きていて、拒否された文は採番を消費していない（次の払い出しは 1）。
            let (core, _g) = new_core("sql3772-seq-not-consumed");
            let mut s = ddl_session();
            for q in SETUP.iter().chain(extra.iter()) {
                auto(&core, "alice", &mut s, q);
            }
            let mut txn = core.new_session_transaction();
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            tx_ok(&core, "alice", &mut s, &mut txn, ddl);
            assert!(tx(&core, "alice", &mut s, &mut txn, stmts[0]).is_err());
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            auto(
                &core,
                "alice",
                &mut s,
                "INSERT INTO audit (tg, op, o, n) VALUES ('p', 'p', nextval('sq'), 0)",
            );
            assert_eq!(probe_auto(&core, "alice", "SELECT o FROM audit"), "1");
        }
    }
}

/// `DROP SEQUENCE` の後（`dropped` 印。Issue #3779）は、トリガ本体の `nextval` が write txn の世界を読み、
/// 比較対象の世界（DROP を先に確定させた世界）と同じ `42P01` で Tx が `Failed` になり、COMMIT の後の状態も一致する。
#[test]
fn drop_sequence_body_matches_the_committed_oracle() {
    let seq_body = "INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, nextval('sq'), 1);";
    let extra_s = [
        "CREATE SEQUENCE sq".to_string(),
        body_fn(seq_body),
        after_row_trigger("UPDATE"),
    ];
    let extra: Vec<&str> = extra_s.iter().map(String::as_str).collect();
    let stmts = ["UPDATE s.t SET v = 0 WHERE id = 1"];
    for extended in [false, true] {
        let oracle = run_script_ddl(
            "drop-sequence",
            &["DROP SEQUENCE sq"],
            Ddl::Committed,
            extended,
            &extra,
            &stmts,
            &PROBE_SET,
            "COMMIT",
        );
        let got = run_script_ddl(
            "drop-sequence",
            &["DROP SEQUENCE sq"],
            Ddl::InTx,
            extended,
            &extra,
            &stmts,
            &PROBE_SET,
            "COMMIT",
        );
        assert!(oracle.stmts[0].starts_with("42P01:"), "{:?}", oracle.stmts);
        assert!(
            got.stmts[0].starts_with("42P01:") && got.stmts[0].ends_with("[Failed]"),
            "{:?}",
            got.stmts
        );
        assert_eq!(got.after, oracle.after);
    }
}

/// `DROP TYPE` の後（印なし。Issue #3781）は、型に触れないトリガ本体が比較対象の世界（DROP を先に確定させた世界）と
/// 同じく受理され、Tx 内の応答と COMMIT の後の状態が一致する。
#[test]
fn drop_type_body_matches_the_committed_oracle() {
    let extra_s = [
        "CREATE TYPE mood AS ENUM ('a', 'b')".to_string(),
        body_fn(AUDIT_N1),
        after_row_trigger("UPDATE"),
    ];
    let extra: Vec<&str> = extra_s.iter().map(String::as_str).collect();
    let stmts = ["UPDATE s.t SET v = 0 WHERE id = 1"];
    for extended in [false, true] {
        let oracle = run_script_ddl(
            "drop-type",
            &["DROP TYPE mood"],
            Ddl::Committed,
            extended,
            &extra,
            &stmts,
            &PROBE_SET,
            "COMMIT",
        );
        let got = run_script_ddl(
            "drop-type",
            &["DROP TYPE mood"],
            Ddl::InTx,
            extended,
            &extra,
            &stmts,
            &PROBE_SET,
            "COMMIT",
        );
        assert!(
            oracle.stmts[0].starts_with("UPDATE 1"),
            "{:?}",
            oracle.stmts
        );
        assert_eq!(got.stmts, oracle.stmts);
        assert_eq!(got.after, oracle.after);
    }
}
