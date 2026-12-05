//! `sql4050_*` の追加テスト（Issue #4050。SQL-80・SQL-76・SQL-79・SQL-53・TABLE-45 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md` の「#4050 の実装記録」）が共有する部品。DDL 済みの明示 Tx の
//! `EXPLAIN ANALYZE`（結合形 DML・`MERGE`）のトリガ発火の一致、`EXPLAIN` の受理範囲の表、3 テナントの越境の全面行列、
//! 残る拒否の個別固定を、同じ世界の下ごしらえ・文列の実行・正規化で支える。
//!
//! トリガは public の共有表に作れないため、トリガの世界は SCHEMA `s` の表を対象にし、`USING` の元は public の表（`tg_*`）にする。
//! `DELETE ... USING`・`MERGE` の `USING` 句の SCHEMA 修飾は `EXPLAIN` の構文の段で（DDL の有無によらず）`42601` になるため。
//! 入口・簡約表示は `sql3737_common`・`sql3743_common` の部品を再利用する。

use crate::sql3737_common::{run_script_ddl, Ddl, Run};
use crate::sql3737_txn_update_delete_triggers::PUBLIC_DDL;

/// `EXPLAIN ANALYZE` の前置き（時間・要約を出さず、計画を決定的にする）。
pub(crate) const ANALYZE: &str = "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) ";

/// write txn 上の走査は可視ビットマップのキャッシュを使わず `full_scan` と表示される（sql3776〜3778・sql4048 と同じ正規化）。
pub(crate) fn norm(s: String) -> String {
    s.replace("visible_bitmap_cache", "full_scan")
}

/// 簡易クエリだけで文列を流す（`run_script_ddl` の拡張クエリなし版）。各観測に [`norm`] を掛ける。
/// 拡張クエリの経路は #4049 の範囲で、ここでは流さない。
pub(crate) fn run_simple(
    label: &str,
    ddl: Ddl,
    extra: &[&str],
    stmts: &[&str],
    probes: &[&str],
    end: &str,
) -> Run {
    let r = run_script_ddl(label, &PUBLIC_DDL, ddl, false, extra, stmts, probes, end);
    Run {
        stmts: r.stmts.into_iter().map(norm).collect(),
        probes: r.probes.into_iter().map(norm).collect(),
        after: r.after.into_iter().map(norm).collect(),
    }
}

/// トリガの世界（public の元の表 3 本と、行トリガ用の関数）。`SETUP`（SCHEMA `s` の `s.t`〔3 行〕・`s.par`・`s.chi`・`audit`・
/// `rec`・`recs`）の後に流す。トリガは public の共有表には作れないため対象は `s.*`。`USING` の元は public の表にする
/// （`EXPLAIN` は `DELETE ... USING`・`MERGE` の `USING` 句の SCHEMA 修飾を、DDL の有無によらず構文の段で拒否するため）。
/// `tg_par` は 1 行（id 1）、`tg_x` は id 1・2・3、`tg_src` は MERGE の元（id 1 は対象と一致、id 4 は対象に無い）。
pub(crate) const TG_WORLD: [&str; 9] = [
    "CREATE TABLE tg_par (id BIGINT PRIMARY KEY)",
    "CREATE TABLE tg_x (id BIGINT PRIMARY KEY)",
    "CREATE TABLE tg_src (id BIGINT PRIMARY KEY, v INTEGER)",
    "INSERT INTO tg_par (id) VALUES (1) USING OPERATION_ID 'tg-p'",
    "INSERT INTO tg_x (id) VALUES (1), (2), (3) USING OPERATION_ID 'tg-x'",
    "INSERT INTO tg_src (id, v) VALUES (1, 100), (4, 400) USING OPERATION_ID 'tg-s'",
    RECM,
    SKIP,
    BUMP,
];

/// INSERT・UPDATE・DELETE のどれでも 1 行を記録する行トリガ関数（INSERT は OLD を持たない）。
pub(crate) const RECM: &str = "CREATE FUNCTION recm() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF TG_OP = 'DELETE' THEN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, OLD.v, NULL); RETURN OLD; ELSE IF TG_OP = 'UPDATE' THEN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, OLD.v, NEW.v); RETURN NEW; ELSE INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, NULL, NEW.v); RETURN NEW; END IF; END IF; END $$";
/// 行を記録して `NULL` を返す BEFORE 用の関数（行の適用を飛ばす）。
pub(crate) const SKIP: &str = "CREATE FUNCTION skip() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, OLD.v, NULL); RETURN NULL; END $$";
/// BEFORE で NEW を書き換える関数。
pub(crate) const BUMP: &str = "CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.w := NEW.w + 100; RETURN NEW; END $$";

/// 監査表・対象表・子表の probe。
pub(crate) const TG_PROBES: [&str; 3] = [
    "SELECT tg, op, o, n FROM audit ORDER BY o, n, tg, op",
    "SELECT id, v, w FROM s.t ORDER BY id",
    "SELECT id FROM s.chi ORDER BY id",
];

/// 世界の基準の状態（監査は空・`s.t` は 3 行・子は 1 行）。
pub(crate) const BASE_PROBES: [&str; 3] = ["", "1,1,10;2,2,20;3,3,30", "1"];

/// トリガ DDL（`CREATE TRIGGER ...`）の列を、`TG_WORLD` の後ろへ足した世界の文列にする。
pub(crate) fn tg_world(triggers: &[String]) -> Vec<String> {
    let mut w: Vec<String> = TG_WORLD.iter().map(|s| s.to_string()).collect();
    w.extend(triggers.iter().cloned());
    w
}

pub(crate) fn strs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

/// `CREATE TRIGGER` 文（`sql3737_txn_update_delete_triggers::trigger` の薄い別名）。
pub(crate) fn trig(name: &str, when: &str, target: &str, level: &str, func: &str) -> String {
    crate::sql3737_txn_update_delete_triggers::trigger(name, when, target, level, func)
}
