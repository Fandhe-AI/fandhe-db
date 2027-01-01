//! 権限の `GRANT`／`REVOKE`・`ALTER DEFAULT PRIVILEGES` だけを積んだ明示 Tx の読み取り系の後続文が、同じ DDL を autocommit で
//! 先に確定させた世界（オラクル）と結果・SQLSTATE・判定順で一致することの固定（Issue #4151。SQL-80・SQL-40 のポインタ）。
//! 簡易クエリ・拡張クエリ（Parse の前後）・COPY を、ACL で判定される非所有者 `rb` で観測する。

use crate::sql4039_common::{run_world, World as SimpleWorld};
use crate::sql4040_common::{run_world_ext, Entry, ParseAt, World, PARSE_FAILED, SKIPPED};
use crate::sql4151_common::{CASES, READS};

/// どのケースも、簡易クエリ（COPY を含む）の結果がオラクルと一致する。
#[test]
fn simple_in_txn_matches_the_committed_oracle() {
    for c in CASES {
        let oracle = run_world(
            &format!("o4151-{}", c.name),
            SimpleWorld::Oracle,
            c.pre,
            c.ddls,
            READS,
        );
        let target = run_world(
            &format!("t4151-{}", c.name),
            SimpleWorld::Target,
            c.pre,
            c.ddls,
            READS,
        );
        assert_eq!(oracle, target, "{}", c.name);
    }
}

/// DDL の後に Parse する拡張クエリの結果・公告列は、オラクルの拡張クエリと一致する。DDL の前に Parse した文は、Parse の
/// ACL が `BEGIN` 時点の判定のため GRANT の後に偽の拒否になりうるが、DDL の後の判定が拒否なら決して通らない（古い ACL で通さない）。
#[test]
fn extended_in_txn_matches_the_committed_oracle() {
    let accepted =
        |v: &str| v.contains("=> rows") || v.contains("=> copy-to ok") || v.contains("=> Explain");
    // Parse の時点ごとの、後の段が拒否した組の数。
    let mut late_denials = [0usize; 2];
    for c in CASES {
        let run = |kind, parse_at| {
            run_world_ext(
                &format!("e4151-{}", c.name),
                kind,
                Entry::Extended,
                parse_at,
                c.pre,
                c.ddls,
                READS,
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

/// 拡張クエリの結果は、同じ Tx の簡易クエリの結果と一致する（公告列を除く）。
#[test]
fn extended_matches_simple_in_the_same_txn() {
    for c in CASES {
        let simple = run_world_ext(
            &format!("s4151-{}", c.name),
            World::Target,
            Entry::Simple,
            ParseAt::AfterDdl,
            c.pre,
            c.ddls,
            READS,
        );
        let ext = run_world_ext(
            &format!("e4151-{}", c.name),
            World::Target,
            Entry::Extended,
            ParseAt::AfterDdl,
            c.pre,
            c.ddls,
            READS,
        );
        let verdicts: Vec<Vec<String>> = ext
            .iter()
            .map(|row| {
                row.iter()
                    .map(|s| s.split(" => ").nth(1).unwrap_or(s).to_string())
                    .collect()
            })
            .collect();
        assert_eq!(simple, verdicts, "{}", c.name);
    }
}

/// 期待値の絶対値（オラクルとの一致だけでは、双方が同じ誤りでも通るため）。GRANT の後は通り、REVOKE の後は `42501`
/// （簡易クエリ・拡張クエリ・COPY のどの入口でも。ACL は同じ write txn を読む）。
#[test]
fn grant_accepts_and_revoke_rejects_with_42501_in_every_entry() {
    let sel: &[&[&str]] = &[
        &["SELECT a FROM t ORDER BY a"],
        &["EXPLAIN SELECT a FROM t"],
        &["COPY t TO STDOUT"],
    ];
    let revoke = &["REVOKE SELECT ON t FROM rb"];
    let grant = &["GRANT SELECT ON t TO rb"];
    let revoked = run_world("p4151-r", SimpleWorld::Target, &[], revoke, sel);
    for row in &revoked {
        assert!(row[0].starts_with("42501"), "{revoked:?}");
    }
    let granted = run_world("p4151-g", SimpleWorld::Target, revoke, grant, sel);
    assert!(granted[0][0].starts_with("rows"), "{granted:?}");
    assert!(granted[1][0].starts_with("Explain"), "{granted:?}");
    assert!(granted[2][0].starts_with("copy-to ok"), "{granted:?}");
    for parse_at in [ParseAt::AfterDdl, ParseAt::BeforeDdl] {
        let revoked = run_world_ext(
            "pe4151-r",
            World::Target,
            Entry::Extended,
            parse_at,
            &[],
            revoke,
            sel,
        );
        for row in &revoked {
            assert!(row[0].contains("42501|"), "{parse_at:?}: {revoked:?}");
        }
        if parse_at == ParseAt::BeforeDdl {
            continue;
        }
        let granted = run_world_ext(
            "pe4151-g",
            World::Target,
            Entry::Extended,
            parse_at,
            revoke,
            grant,
            sel,
        );
        assert!(
            granted[0][0].contains("=> rows"),
            "{parse_at:?}: {granted:?}"
        );
        assert!(
            granted[2][0].contains("=> copy-to ok"),
            "{parse_at:?}: {granted:?}"
        );
    }
}

/// 未修飾名の `search_path` 解決と SCHEMA の USAGE は、確定済みではなく write txn で決まる
/// （`GRANT ALL ON SCHEMA s` の後は先行 path の `s.t` へ解決され、`REVOKE ALL` の後は USAGE の段で `42501`）。
#[test]
fn schema_privileges_are_read_from_the_write_txn() {
    let scenarios: &[&[&str]] = &[
        &["SET search_path TO s, public", "SELECT a FROM t ORDER BY a"],
        &["SET search_path TO s, public", "COPY t TO STDOUT"],
        &["SELECT a FROM s.t ORDER BY a"],
    ];
    let pre = &["REVOKE SELECT ON t FROM rb"];
    let grant = &["GRANT ALL ON SCHEMA s TO rb"];
    let granted = run_world_ext(
        "u4151-g",
        World::Target,
        Entry::Extended,
        ParseAt::AfterDdl,
        pre,
        grant,
        scenarios,
    );
    assert!(
        granted[0][1].contains("=> rows [[Text(\"s1\")]]"),
        "{granted:?}"
    );
    assert!(granted[1][1].contains("=> copy-to ok"), "{granted:?}");
    assert!(granted[2][0].contains("=> rows"), "{granted:?}");
    let revoked = run_world_ext(
        "u4151-r",
        World::Target,
        Entry::Extended,
        ParseAt::AfterDdl,
        &["GRANT ALL ON SCHEMA s TO rb"],
        &["REVOKE ALL ON SCHEMA s FROM rb"],
        scenarios,
    );
    assert!(revoked[2][0].contains("42501|"), "{revoked:?}");
    for entry in [Entry::Simple, Entry::Extended] {
        let oracle = run_world_ext(
            "uo4151",
            World::Oracle,
            entry,
            ParseAt::AfterDdl,
            pre,
            grant,
            scenarios,
        );
        let target = run_world_ext(
            "ut4151",
            World::Target,
            entry,
            ParseAt::AfterDdl,
            pre,
            grant,
            scenarios,
        );
        assert_eq!(oracle, target, "{entry:?}");
    }
}
