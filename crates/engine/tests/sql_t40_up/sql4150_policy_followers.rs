//! ポリシー・行セキュリティの DDL を積んだ Tx の後続文（簡易・拡張・COPY）が、同じ DDL を確定済みにした別 DB（オラクル）と
//! 一致することの結合テスト（Issue #4150。SQL-80・RLS-13 のポインタ。設計記録: `docs/design/explicit-transaction.md`）。
//! 主体は運用者・所有者・付与のある非所有者。COMMIT・ROLLBACK・`ROLLBACK TO` の後の状態も確かめる。

use engine::core::{CopyPlan, EngineCore};
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};

use crate::sql3723_txn_extended_copy::{begin_extended, bind_copy, finish_from};
use crate::sql3737_common::rows_text;
use crate::sql3746_common::{ctx, ddl_session, ext, new_core};
use crate::temp_db::CleanupGuard;

pub(crate) fn alice() -> SessionState {
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("t1"));
    s.bind_role_ids(1, 1);
    s
}

pub(crate) fn bob() -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("t1"));
    s.bind_role_ids(2, 2);
    s
}

pub(crate) fn operator() -> SessionState {
    ddl_session()
}

/// 表 `docs`（ポリシー `pa`）・挿入先 `sink`・SCHEMA `s` のトリガ表 `ev`／`lg`。`enabled` なら確定済みで ENABLE 済み。
pub(crate) fn world(label: &str, enabled: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    let mut op = ddl_session();
    for q in ["CREATE ROLE alice", "CREATE ROLE bob"] {
        core.execute_sql_in_session(&ctx("t1"), &mut op, q).unwrap();
    }
    let mut a = alice();
    let mut setup = vec![
        "CREATE TABLE docs (id BIGINT PRIMARY KEY, lang TEXT, embedding VECTOR(2) NOT NULL)",
        "CREATE TABLE sink (id BIGINT PRIMARY KEY)",
        "CREATE SCHEMA s",
        "CREATE TABLE s.ev (id BIGINT PRIMARY KEY)",
        "CREATE TABLE lg (n BIGINT)",
        "GRANT USAGE ON SCHEMA s TO bob",
        "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON docs TO bob",
        "GRANT SELECT, INSERT ON sink TO bob",
        "GRANT SELECT, INSERT ON s.ev TO bob",
        "GRANT SELECT, INSERT ON lg TO bob",
        "INSERT INTO docs (id, lang, embedding) VALUES (1, 'en', '[1,0]'), (2, 'ja', '[0,1]')",
        "CREATE POLICY pa ON docs FOR ALL USING (lang = 'en')",
        "CREATE FUNCTION rec() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE c BIGINT; BEGIN SELECT COUNT(*) INTO c FROM docs; INSERT INTO lg (n) VALUES (c); RETURN NEW; END $$",
        "CREATE TRIGGER trg AFTER INSERT ON s.ev FOR EACH ROW EXECUTE FUNCTION rec()",
    ];
    if enabled {
        setup.push("ALTER TABLE docs ENABLE ROW LEVEL SECURITY");
    }
    for sql in setup {
        if let Err(e) = core.execute_sql_in_session(&ctx("t1"), &mut a, sql) {
            panic!("{sql}: {} {e}", e.wire_code());
        }
    }
    (core, g)
}

/// (DDL, 確定済みが ENABLE 済みか)
const DDLS: [(&str, bool); 6] = [
    ("CREATE POLICY pb ON docs FOR ALL USING (lang = 'ja')", true),
    ("ALTER POLICY pa ON docs USING (lang = 'ja')", true),
    ("DROP POLICY pa ON docs", true),
    ("ALTER TABLE docs ENABLE ROW LEVEL SECURITY", false),
    ("ALTER TABLE docs DISABLE ROW LEVEL SECURITY", true),
    ("ALTER TABLE docs FORCE ROW LEVEL SECURITY", true),
];

const COPY_FROM: &str = "COPY docs (id, lang, embedding) FROM STDIN\n7\tja\t[1,1]\n8\ten\t[1,1]\n";

/// 1 つの Tx で順に流す文の列（`COPY` は 1 行目が文、2 行目以降が本文）。
const SEQS: [&[&str]; 14] = [
    &["SELECT id, lang FROM docs ORDER BY id"],
    &["SELECT id FROM docs ORDER BY embedding <=> '[1,0]' LIMIT 5"],
    &["SELECT id FROM docs USING PLAN('find a') LIMIT 5"],
    &[
        "INSERT INTO docs (id, lang, embedding) VALUES (9, 'en', '[1,1]')",
        "SELECT id FROM docs ORDER BY id",
    ],
    &[
        "UPDATE docs SET lang = 'en' WHERE id > 0",
        "SELECT id, lang FROM docs ORDER BY id",
    ],
    &["DELETE FROM docs WHERE id > 0", "SELECT id FROM docs"],
    &[
        "INSERT INTO sink SELECT id FROM docs",
        "SELECT id FROM sink ORDER BY id",
    ],
    &["EXPLAIN INSERT INTO sink SELECT id FROM docs"],
    &["EXPLAIN SELECT id FROM docs"],
    &["SET row_security = off", "SELECT id FROM docs"],
    &["COPY docs TO STDOUT"],
    &[COPY_FROM, "SELECT id, lang FROM docs ORDER BY id"],
    &["INSERT INTO s.ev (id) VALUES (1)", "SELECT n FROM lg"],
    &[
        "SELECT count(*) FROM docs",
        "SELECT a.id FROM docs a JOIN docs b ON a.lang = b.lang ORDER BY a.id",
    ],
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Simple,
    Ext,
}

pub(crate) fn stmt<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    mode: Mode,
    sql: &str,
) -> String {
    if sql.starts_with("COPY") {
        let (st, data) = sql.split_once('\n').unwrap_or((sql, ""));
        let r = (|| {
            let plan = match mode {
                Mode::Simple => core.begin_copy_in_txn(&ctx("t1"), s, txn, st)?,
                Mode::Ext => {
                    let portal = bind_copy(core, s, txn, st)?;
                    begin_extended(core, "t1", s, txn, &portal, st, Some(&portal.0))?
                }
            };
            match plan {
                CopyPlan::From(_) => finish_from(core, "t1", s, txn, plan, data.as_bytes())
                    .map(|n| format!("COPY {n}")),
                CopyPlan::To(_, result, _) => Ok(format!("COPY [{}]", rows_text(&result))),
            }
        })();
        return match r {
            Ok(v) => v,
            Err(e) => {
                txn.fail();
                format!("{}: {e}", e.wire_code())
            }
        };
    }
    let r = match mode {
        Mode::Simple => core.execute_sql_in_txn(&ctx("t1"), s, txn, sql),
        Mode::Ext => ext(core, "t1", s, txn, sql),
    };
    format!("{r:?}")
}

/// `ddls` を所有者が積んだ Tx で `seq` を `subject` として流した結果（`ROLLBACK` で閉じる）。
pub(crate) fn run(
    core: &EngineCore,
    ddls: &[&str],
    subject: fn() -> SessionState,
    seq: &[&str],
    mode: Mode,
) -> String {
    let mut a = alice();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
        .expect("begin");
    for d in ddls {
        core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, d)
            .unwrap_or_else(|e| panic!("{d}: {e}"));
    }
    let mut s = subject();
    let mut out = Vec::new();
    for sql in seq {
        out.push(stmt(core, &mut s, &mut txn, mode, sql));
        if txn.status() == TransactionStatus::Failed {
            break;
        }
    }
    let _ = core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK");
    out.join(" | ")
}

pub(crate) type Subject = fn() -> SessionState;

pub(crate) const SUBJECTS: [(&str, Subject); 3] =
    [("operator", operator), ("alice", alice), ("bob", bob)];

// intentional: docs/design/explicit-transaction.md
/// 全 DDL × 主体 × 文の列 × 入口で、オラクルと一致する（ACL の照会が要る主体の拡張クエリを除く）。結果が旧定義と変わる組み合わせがある。
#[test]
fn every_entry_matches_the_oracle() {
    let mut changed = 0;
    let mut acl_closed = 0;
    for (ddl, enabled) in DDLS {
        let (core, _g) = world("sql4150_follow", enabled);
        let (oracle, _og) = world("sql4150_oracle", enabled);
        let (old, _og2) = world("sql4150_old", enabled);
        let mut a = alice();
        oracle
            .execute_sql_in_session(&ctx("t1"), &mut a, ddl)
            .unwrap_or_else(|e| panic!("{ddl}: {e}"));
        for (name, subject) in SUBJECTS {
            for seq in SEQS {
                for mode in [Mode::Simple, Mode::Ext] {
                    let want = run(&oracle, &[], subject, seq, mode);
                    let got = run(&core, &[ddl], subject, seq, mode);
                    let before = run(&old, &[], subject, seq, mode);
                    let what = format!("{ddl} / {name} / {seq:?} / {mode:?}");
                    // ACL の照会が要る主体の拡張クエリは、DDL 済みの Tx で意図的に閉じたまま（#3818）。
                    let closed = got.contains("not supported after DDL inside");
                    if closed {
                        assert!(name == "bob" && mode == Mode::Ext, "{what}: {got}");
                        acl_closed += 1;
                        continue;
                    }
                    assert_eq!(got, want, "{what}");
                    assert!(!got.contains("not supported after"), "{what}: {got}");
                    if got != before {
                        changed += 1;
                    }
                }
            }
        }
    }
    assert!(
        changed > 0,
        "some result must differ from the old definition"
    );
    assert!(acl_closed > 0);
}

/// 付与のある非所有者の行の可視性が、Tx 内で変えたポリシーに従う（古いポリシーの結果では通らない）。
#[test]
fn visibility_follows_the_txn_policy_for_a_granted_subject() {
    let (core, _g) = world("sql4150_vis", true);
    let q = &["SELECT id FROM docs ORDER BY id"];
    let confirmed = run(&core, &[], bob, q, Mode::Simple);
    let altered = run(
        &core,
        &["ALTER POLICY pa ON docs USING (lang = 'ja')"],
        bob,
        q,
        Mode::Simple,
    );
    let dropped = run(&core, &["DROP POLICY pa ON docs"], bob, q, Mode::Simple);
    for (name, r) in [
        ("confirmed", &confirmed),
        ("altered", &altered),
        ("dropped", &dropped),
    ] {
        assert!(r.starts_with("Ok("), "{name}: {r}");
    }
    assert_ne!(confirmed, altered);
    assert_ne!(confirmed, dropped);
    assert_ne!(altered, dropped);
}

/// COMMIT で確定した後の読みと、ROLLBACK・`ROLLBACK TO` の後の状態がオラクルと一致する。
#[test]
fn commit_rollback_and_rollback_to_match_the_oracle() {
    let ddl = "ALTER POLICY pa ON docs USING (lang = 'ja')";
    let q = &["SELECT id, lang FROM docs ORDER BY id"];
    let (core, _g) = world("sql4150_commit", true);
    let (oracle, _og) = world("sql4150_commit_o", true);
    let (plain, _pg) = world("sql4150_commit_p", true);
    let mut a = alice();
    oracle
        .execute_sql_in_session(&ctx("t1"), &mut a, ddl)
        .unwrap();
    let confirmed = run(&plain, &[], bob, q, Mode::Simple);

    // ROLLBACK の後は確定済みが変わらない。
    let _ = run(&core, &[ddl], bob, q, Mode::Simple);
    assert_eq!(run(&core, &[], bob, q, Mode::Simple), confirmed);

    // ROLLBACK TO: savepoint の後の DDL は消え、前の DDL は残る。
    let mut s = alice();
    let mut txn = core.new_session_transaction();
    for sql in ["BEGIN", "SAVEPOINT sp", ddl, "ROLLBACK TO sp"] {
        core.execute_sql_in_txn(&ctx("t1"), &mut s, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let mut b = bob();
    assert_eq!(stmt(&core, &mut b, &mut txn, Mode::Simple, q[0]), {
        run(&plain, &[], bob, q, Mode::Simple)
    });
    core.execute_sql_in_txn(&ctx("t1"), &mut s, &mut txn, "ROLLBACK")
        .unwrap();
    let mut s2 = alice();
    let mut txn2 = core.new_session_transaction();
    for sql in ["BEGIN", ddl, "SAVEPOINT sp", "ROLLBACK TO sp"] {
        core.execute_sql_in_txn(&ctx("t1"), &mut s2, &mut txn2, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let mut b2 = bob();
    assert_eq!(
        stmt(&core, &mut b2, &mut txn2, Mode::Simple, q[0]),
        run(&oracle, &[], bob, q, Mode::Simple)
    );
    core.execute_sql_in_txn(&ctx("t1"), &mut s2, &mut txn2, "COMMIT")
        .unwrap();
    assert_eq!(
        run(&core, &[], bob, q, Mode::Simple),
        run(&oracle, &[], bob, q, Mode::Simple)
    );
}
