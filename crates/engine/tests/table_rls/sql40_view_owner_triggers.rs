//! ビューへの書き込みが表に届くときの、ビューの所有者の権限（SQL-40・RLS-12・TABLE-45 のポインタ。Issue #4693。設計は
//! `docs/design/privilege-check-paths.md` の「ビューの本文の権限」節）。
//!
//! 所有者に表の書き込みの権限を求めないのは、文が実際に `INSTEAD OF` のトリガーで動くときだけ。トリガーの組・文の種類・
//! 所有者の持つ権限の全部の組で、`postgres:17.11` の実測と比べる。ロールは `World` のもので、`cols` がビューの所有者。

use crate::sql40_read_target_collection::{Route, World, OWNER, READER};
use crate::sql40_view_owner_privileges::{answer, world};

const SELECT: u8 = 1;
const INSERT: u8 = 2;
const UPDATE: u8 = 4;
const DELETE: u8 = 8;
const NAMES: [(u8, &str); 4] = [
    (SELECT, "SELECT"),
    (INSERT, "INSERT"),
    (UPDATE, "UPDATE"),
    (DELETE, "DELETE"),
];

/// トリガーが文をどう扱うか。
#[derive(Clone, Copy, PartialEq, Debug)]
enum By {
    /// この操作のトリガーがあれば、表へ書かずにトリガーが動く。所有者に要るのは第 2 要素だけ。
    Trigger(u8, u8),
    /// この操作のトリガーがあれば、`0A000` で受理しない（PG はトリガーが動くか `42P10`）。所有者に要るのは第 2 要素だけ。
    Unsupported(u8, u8),
    /// どれかの操作のトリガーがあれば `0A000`。トリガーでは動かないので、表の権限は変わらない（PG は全部の操作に
    /// トリガーがあれば動く）。
    Merge(u8),
}

/// ビュー `@` へ書く文と、トリガーが無いときに所有者に要る表の権限（PG の実測と同じ）と、トリガーの扱い。
const WRITES: [(&str, u8, By); 14] = [
    (
        "INSERT INTO @ (id, n) VALUES (9, 1)",
        INSERT,
        By::Trigger(INSERT, 0),
    ),
    (
        "INSERT INTO @ (id, n) VALUES (9, 1) RETURNING id",
        SELECT | INSERT,
        By::Unsupported(INSERT, SELECT),
    ),
    (
        "INSERT INTO @ (id, n) VALUES (1, 1) ON CONFLICT DO NOTHING",
        INSERT,
        By::Unsupported(INSERT, 0),
    ),
    (
        "INSERT INTO @ (id, n) VALUES (1, 1) ON CONFLICT (id) DO NOTHING",
        SELECT | INSERT,
        By::Unsupported(INSERT, SELECT),
    ),
    (
        "INSERT INTO @ (id, n) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = 2",
        SELECT | INSERT | UPDATE,
        By::Unsupported(INSERT, SELECT),
    ),
    (
        "INSERT INTO @ (id, n) VALUES (9, 1) ON CONFLICT (id) DO UPDATE SET n = 2",
        SELECT | INSERT | UPDATE,
        By::Unsupported(INSERT, SELECT),
    ),
    (
        "UPDATE @ SET n = 7 WHERE id = 1",
        SELECT | UPDATE,
        By::Trigger(UPDATE, SELECT),
    ),
    ("UPDATE @ SET n = 7", UPDATE, By::Trigger(UPDATE, SELECT)),
    (
        "DELETE FROM @ WHERE id = 1",
        SELECT | DELETE,
        By::Trigger(DELETE, SELECT),
    ),
    ("DELETE FROM @", DELETE, By::Trigger(DELETE, SELECT)),
    (
        "MERGE INTO @ AS m USING s.src AS x ON m.id = x.id WHEN MATCHED THEN UPDATE SET n = x.n",
        SELECT | UPDATE,
        By::Merge(UPDATE),
    ),
    (
        "MERGE INTO @ AS m USING s.src AS x ON m.id = x.id WHEN MATCHED THEN DELETE",
        SELECT | DELETE,
        By::Merge(DELETE),
    ),
    (
        "MERGE INTO @ AS m USING s.src AS x ON m.id = x.id WHEN NOT MATCHED THEN INSERT (id, n) VALUES (x.id, x.n)",
        SELECT | INSERT,
        By::Merge(INSERT),
    ),
    (
        "MERGE INTO @ AS m USING s.src AS x ON m.id = x.id WHEN MATCHED AND x.n = 99 THEN DELETE \
         WHEN MATCHED THEN UPDATE SET n = x.n WHEN NOT MATCHED THEN INSERT (id, n) VALUES (x.id, x.n)",
        SELECT | INSERT | UPDATE | DELETE,
        By::Merge(INSERT | UPDATE | DELETE),
    ),
];

/// 表 `s.base` を読む `s.inn` と、それを読む `s.w`。どちらも `cols` が所有する。
fn views(label: &str) -> World {
    let w = world(label);
    for sql in [
        "CREATE SCHEMA s",
        "GRANT USAGE ON SCHEMA s TO reader",
        "CREATE TABLE s.base (id BIGINT PRIMARY KEY, n BIGINT)",
        "INSERT INTO s.base (id, n) VALUES (1, 5)",
        "CREATE TABLE s.src (id BIGINT PRIMARY KEY, n BIGINT)",
        "INSERT INTO s.src (id, n) VALUES (1, 6), (2, 7)",
        "GRANT SELECT ON s.src TO reader",
        "CREATE VIEW s.inn AS SELECT id, n FROM s.base",
        "CREATE VIEW s.w AS SELECT id, n FROM s.inn",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON s.w, s.inn TO reader",
        "CREATE FUNCTION s.tg() RETURNS trigger LANGUAGE plpgsql AS $q$ BEGIN RETURN NEW; END $q$",
        "CREATE FUNCTION s.tgd() RETURNS trigger LANGUAGE plpgsql AS $q$ BEGIN RETURN OLD; END $q$",
        "ALTER VIEW s.inn OWNER TO cols",
        "ALTER VIEW s.w OWNER TO cols",
    ] {
        w.owner(sql);
    }
    w
}

/// `s.inn` の置き換えのトリガーを、`mask` の操作だけにする。
fn set_triggers(w: &World, from: u8, to: u8) {
    for (bit, event) in &NAMES[1..] {
        let f = if *bit == DELETE { "tgd" } else { "tg" };
        if from & bit != 0 {
            w.owner(&format!("DROP TRIGGER g{event} ON s.inn"));
        }
        if to & bit != 0 {
            w.owner(&format!(
                "CREATE TRIGGER g{event} INSTEAD OF {event} ON s.inn FOR EACH ROW EXECUTE FUNCTION s.{f}()"
            ));
        }
    }
}

/// 所有者の表の権限を `mask` だけにする。
fn set_privileges(w: &World, mask: u8) {
    w.owner("REVOKE ALL ON s.base FROM cols");
    for (bit, name) in NAMES {
        if mask & bit != 0 {
            w.owner(&format!("GRANT {name} ON s.base TO cols"));
        }
    }
}

/// 文が書くビューに `triggers` があり、所有者が `held` を持つときの応答。
fn expected(direct: u8, by: By, triggers: u8, held: u8) -> &'static str {
    let (needs, done) = match by {
        By::Trigger(event, reads) if triggers & event != 0 => (reads, "ok"),
        By::Unsupported(event, reads) if triggers & event != 0 => (reads, "0A000"),
        By::Merge(events) if triggers & events != 0 => (direct, "0A000"),
        _ => (direct, "ok"),
    };
    if held & needs == needs {
        done
    } else {
        "42501"
    }
}

/// トリガーの 8 通りの組 × 文 × 所有者の持つ権限の 16 通り。トリガーは、文が書くビューに付ける形と、その内側のビューだけに
/// 付ける形（内側のトリガーは動かず、表へ書く。PG は内側のトリガーを動かす）を見る。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn the_owner_needs_the_privileges_of_what_the_statement_does_to_the_table() {
    let w = views("sql40-vown-triggers");
    let rows = || w.run(OWNER, "SELECT id, n FROM s.base ORDER BY id");
    let was = rows();
    let (mut bad, mut ran) = (Vec::new(), 0);
    let mut triggers = 0;
    for mask in 0..8u8 {
        let mask = mask << 1;
        set_triggers(&w, triggers, mask);
        triggers = mask;
        for held in 0..16u8 {
            set_privileges(&w, held);
            for (template, direct, by) in WRITES {
                for view in ["s.inn", "s.w"] {
                    let sql = template.replace('@', view);
                    let on_target = if view == "s.inn" { mask } else { 0 };
                    let want = expected(direct, by, on_target, held);
                    for role in [READER, OWNER] {
                        // 全部の組を明示 Tx の簡易・拡張クエリで見て、拒否する組は自動コミットでも見る。
                        let mut got: Vec<String> = [Route::Simple, Route::Extended]
                            .into_iter()
                            .map(|r| w.run_tx(role, r, std::slice::from_ref(&sql)))
                            .collect();
                        if want == "42501" {
                            got.push(w.run(role, &sql));
                        }
                        ran += got.len();
                        for (route, got) in got.iter().enumerate() {
                            if !got.starts_with(want) {
                                bad.push(format!(
                                    "triggers {mask:04b} held {held:04b} {role} route {route} {sql}: {got}, want {want}"
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    // 通してはいけない組を先に出す。
    bad.sort_by_key(|b| !b.contains(": ok"));
    assert!(
        bad.is_empty(),
        "{} {:#?}",
        bad.len(),
        &bad[..bad.len().min(40)]
    );
    assert!(ran > 10_000, "{ran}");
    assert_eq!(rows(), was);
    // トリガーを無効にする文は無い。受理するようにするときは、無効なトリガーの組を上の表に足す。
    let disable = "ALTER TABLE s.inn DISABLE TRIGGER gINSERT";
    assert_eq!(answer(&w, OWNER, disable), "42601");
}
