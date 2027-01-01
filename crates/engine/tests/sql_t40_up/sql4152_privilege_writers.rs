//! 権限の `GRANT`／`REVOKE`・`ALTER DEFAULT PRIVILEGES` だけを積んだ明示 Tx の書き込み系の後続文が、同じ DDL を autocommit で
//! 先に確定させた世界（オラクル）と結果・SQLSTATE・判定順で一致することの固定（Issue #4152。SQL-80・SQL-40 のポインタ）。
//! 簡易クエリ・拡張クエリ（Parse の前後）・COPY を、ACL で判定される非所有者 `rb` で観測する。

use crate::sql4039_common::{run_world, World as SimpleWorld};
use crate::sql4040_common::{run_world_ext, Entry, ParseAt, World, PARSE_FAILED, SKIPPED};
use crate::sql4152_common::{CASES, WRITES};

/// どのケースも、簡易クエリ（COPY FROM の開始を含む）の結果がオラクルと一致する。
#[test]
fn simple_in_txn_matches_the_committed_oracle() {
    for c in CASES {
        let oracle = run_world(
            &format!("o4152-{}", c.name),
            SimpleWorld::Oracle,
            c.pre,
            c.ddls,
            WRITES,
        );
        let target = run_world(
            &format!("t4152-{}", c.name),
            SimpleWorld::Target,
            c.pre,
            c.ddls,
            WRITES,
        );
        assert_eq!(oracle, target, "{}", c.name);
    }
}

/// DDL の後に Parse する拡張クエリの結果・公告列は、オラクルの拡張クエリと一致する。DDL の前に Parse した文は、DDL の後の
/// 判定が拒否なら決して通らない（古い ACL で書けない）。
#[test]
fn extended_in_txn_matches_the_committed_oracle() {
    let accepted = |v: &str| {
        v.contains("=> Insert")
            || v.contains("=> UPDATE")
            || v.contains("=> DELETE")
            || v.contains("=> Truncate")
            || v.contains("=> copy-from ok")
    };
    // Parse の時点ごとの、後の段が拒否した組の数。
    let mut late_denials = [0usize; 2];
    for c in CASES {
        let run = |kind, parse_at| {
            run_world_ext(
                &format!("e4152-{}", c.name),
                kind,
                Entry::Extended,
                parse_at,
                c.pre,
                c.ddls,
                WRITES,
            )
        };
        let oracle = run(World::Oracle, ParseAt::AfterDdl);
        let after = run(World::Target, ParseAt::AfterDdl);
        assert_eq!(oracle, after, "{}", c.name);
        for (late, parse_at) in late_denials
            .iter_mut()
            .zip([ParseAt::BeforeDdl, ParseAt::BeforeDdlWithUsage])
        {
            let before = run(World::Target, parse_at);
            for (rb, ra) in before.iter().zip(&after) {
                for (b, a) in rb.iter().zip(ra) {
                    // 後の段の拒否を確かめた組（Parse は通り、DDL の後の判定が拒否する）。
                    let judged = b != SKIPPED && !b.starts_with(PARSE_FAILED);
                    *late += usize::from(judged && a.contains("=> 42501|"));
                    assert!(
                        !(accepted(b) && !accepted(a)),
                        "{} {parse_at:?}: {b} / {a}",
                        c.name
                    );
                }
            }
        }
    }
    assert!(
        late_denials.iter().all(|n| *n > 0),
        "no denial after Parse was checked: {late_denials:?}"
    );
}

/// 絶対値（オラクルとの一致だけでは、双方が同じ誤りでも通るため）。REVOKE の後は `42501`、GRANT の後は成功する。
/// 簡易クエリ・拡張クエリ・COPY のどの入口でも、ACL は同じ write txn を読む。
#[test]
fn revoke_rejects_with_42501_and_grant_accepts_in_every_entry() {
    let stmts: &[&[&str]] = &[
        &["INSERT INTO t (a) VALUES ('n')"],
        &["UPDATE t SET a = 'u'"],
        &["DELETE FROM t"],
        &["TRUNCATE t"],
        &["COPY t FROM STDIN"],
    ];
    let revoke = &["REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON t FROM rb"];
    let grant = &["GRANT INSERT, UPDATE, DELETE, TRUNCATE ON t TO rb"];
    let revoked = run_world("p4152-r", SimpleWorld::Target, &[], revoke, stmts);
    for (row, sql) in revoked.iter().zip(stmts) {
        assert!(row[0].starts_with("42501|"), "{sql:?}: {row:?}");
        assert!(!row[0].contains("rb"), "{row:?}");
    }
    let granted = run_world("p4152-g", SimpleWorld::Target, revoke, grant, stmts);
    assert!(granted[0][0].starts_with("Insert"), "{granted:?}");
    assert!(granted[1][0].starts_with("UPDATE"), "{granted:?}");
    assert!(granted[2][0].starts_with("DELETE"), "{granted:?}");
    assert!(granted[3][0].starts_with("Truncate"), "{granted:?}");
    assert!(granted[4][0].starts_with("copy-from ok"), "{granted:?}");
    for parse_at in [ParseAt::AfterDdl, ParseAt::BeforeDdl] {
        let revoked = run_world_ext(
            "pe4152-r",
            World::Target,
            Entry::Extended,
            parse_at,
            &[],
            revoke,
            stmts,
        );
        for row in &revoked {
            assert!(row[0].contains("42501|"), "{parse_at:?}: {revoked:?}");
        }
        if parse_at == ParseAt::BeforeDdl {
            continue;
        }
        let granted = run_world_ext(
            "pe4152-g",
            World::Target,
            Entry::Extended,
            parse_at,
            revoke,
            grant,
            stmts,
        );
        assert!(granted[0][0].contains("=> Insert"), "{granted:?}");
        assert!(granted[1][0].contains("=> UPDATE"), "{granted:?}");
        assert!(granted[2][0].contains("=> DELETE"), "{granted:?}");
        assert!(granted[3][0].contains("=> Truncate"), "{granted:?}");
        assert!(granted[4][0].contains("=> copy-from ok"), "{granted:?}");
    }
}

/// 未修飾名の `search_path` 解決と SCHEMA の USAGE は、確定済みではなく write txn で決まる（書き込みの入口でも同じ）。
#[test]
fn schema_privileges_are_read_from_the_write_txn_for_writes() {
    let scenarios: &[&[&str]] = &[
        &[
            "SET search_path TO s, public",
            "INSERT INTO t (a) VALUES ('n')",
            "SELECT a FROM t ORDER BY a",
        ],
        &["SET search_path TO s, public", "COPY t FROM STDIN"],
        &["INSERT INTO s.t (a) VALUES ('n')"],
    ];
    let revoke_schema = &["REVOKE ALL ON SCHEMA s FROM rb"];
    let grant_schema = &["GRANT ALL ON SCHEMA s TO rb"];
    for entry in [Entry::Simple, Entry::Extended] {
        for (pre, ddls) in [
            (&[][..], &grant_schema[..]),
            (&grant_schema[..], &revoke_schema[..]),
        ] {
            let oracle = run_world_ext(
                "uo4152",
                World::Oracle,
                entry,
                ParseAt::AfterDdl,
                pre,
                ddls,
                scenarios,
            );
            let target = run_world_ext(
                "ut4152",
                World::Target,
                entry,
                ParseAt::AfterDdl,
                pre,
                ddls,
                scenarios,
            );
            assert_eq!(oracle, target, "{entry:?} {ddls:?}");
        }
    }
    let after_revoke = run_world_ext(
        "ur4152",
        World::Target,
        Entry::Extended,
        ParseAt::AfterDdl,
        grant_schema,
        revoke_schema,
        scenarios,
    );
    assert!(after_revoke[2][0].contains("42501|"), "{after_revoke:?}");
}
