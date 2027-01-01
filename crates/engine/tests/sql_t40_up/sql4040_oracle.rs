//! SCHEMA の USAGE の `GRANT`／`REVOKE` だけを積んだ明示 Tx の拡張クエリが、同じ DDL を autocommit で先に確定させた世界
//! （オラクル）と、結果・公告列・SQLSTATE で一致することの固定（Issue #4040。SQL-80・SQL-40 のポインタ）。

use crate::sql4039_oracle::{CASES, SCENARIOS};
use crate::sql4040_common::{run_world_ext, Entry, ParseAt, World, PARSE_FAILED};

/// どのケース・どの Parse の時点でも、Tx で積んだ拡張クエリの結果と失敗した段がオラクルの拡張クエリと一致する。
#[test]
fn extended_in_txn_matches_the_committed_oracle() {
    for parse_at in [
        ParseAt::AfterDdl,
        ParseAt::BeforeDdl,
        ParseAt::BeforeDdlWithUsage,
    ] {
        for c in CASES {
            let oracle = run_world_ext(
                &format!("o4040-{}", c.name),
                World::Oracle,
                Entry::Extended,
                parse_at,
                c.pre,
                c.ddls,
                SCENARIOS,
            );
            let target = run_world_ext(
                &format!("t4040-{}", c.name),
                World::Target,
                Entry::Extended,
                parse_at,
                c.pre,
                c.ddls,
                SCENARIOS,
            );
            assert_eq!(oracle, target, "{} {parse_at:?}", c.name);
        }
    }
}

/// 拡張クエリの結果は、同じ Tx の簡易クエリの結果と一致する（公告列を除く。判定順・SQLSTATE も同じ）。
#[test]
fn extended_matches_simple_in_the_same_txn() {
    for c in CASES {
        let simple = run_world_ext(
            &format!("s4040-{}", c.name),
            World::Target,
            Entry::Simple,
            ParseAt::AfterDdl,
            c.pre,
            c.ddls,
            SCENARIOS,
        );
        let ext = run_world_ext(
            &format!("e4040-{}", c.name),
            World::Target,
            Entry::Extended,
            ParseAt::AfterDdl,
            c.pre,
            c.ddls,
            SCENARIOS,
        );
        let ext_verdicts: Vec<Vec<String>> = ext
            .iter()
            .map(|row| {
                row.iter()
                    .map(|s| s.split(" => ").nth(1).unwrap_or(s).to_string())
                    .collect()
            })
            .collect();
        assert_eq!(simple, ext_verdicts, "{}", c.name);
    }
}

/// 期待値の固定（オラクルとの一致だけでは、双方が同じ誤りでも通らないよう絶対値でも確かめる）。USAGE の無い時点の Parse は
/// Parse の段で、USAGE のある時点に Parse した文は Describe(S) の段で `42501` になる。後者は、Tx の中の `GRANT` の後なら
/// write txn の USAGE で受理される。
#[test]
fn grant_accepts_and_revoke_rejects_without_advertising_columns() {
    let sel: &[&[&str]] = &[&["SELECT a FROM s.t ORDER BY a"]];
    let at_parse = format!("{PARSE_FAILED} => 42501|");
    let after_parse = "- => 42501|";
    for (parse_at, denied) in [
        (ParseAt::AfterDdl, at_parse.as_str()),
        (ParseAt::BeforeDdl, at_parse.as_str()),
        (ParseAt::BeforeDdlWithUsage, after_parse),
    ] {
        let granted = run_world_ext(
            "p4040-g",
            World::Target,
            Entry::Extended,
            parse_at,
            &[],
            &["GRANT USAGE ON SCHEMA s TO rb"],
            sel,
        );
        if parse_at == ParseAt::BeforeDdl {
            assert!(granted[0][0].starts_with(denied), "{granted:?}");
        } else {
            assert!(
                granted[0][0].contains("=> rows [[Text(\"s1\")]]"),
                "{parse_at:?}: {granted:?}"
            );
        }
        let none = run_world_ext(
            "p4040-n",
            World::Target,
            Entry::Extended,
            parse_at,
            &[],
            &[],
            sel,
        );
        assert!(none[0][0].starts_with(denied), "{parse_at:?}: {none:?}");
        let revoked = run_world_ext(
            "p4040-r",
            World::Target,
            Entry::Extended,
            parse_at,
            &["GRANT USAGE ON SCHEMA s TO rb"],
            &["REVOKE USAGE ON SCHEMA s FROM rb"],
            sel,
        );
        // 前準備で USAGE を持つため、DDL の前の Parse は通り、REVOKE の後の段で拒否される。
        let expected = if parse_at == ParseAt::AfterDdl {
            at_parse.as_str()
        } else {
            after_parse
        };
        let r = &revoked[0][0];
        assert!(r.starts_with(expected), "{parse_at:?}: {r}");
    }
}

/// 未修飾名の `search_path` 解決と `COPY` の宛先は、確定済みの USAGE ではなく write txn の USAGE で決まる
/// （`public.t` を読めない主体でも、GRANT の後は先行 path の `s.t` へ解決されて受理される）。
/// DDL の後に Parse する場合だけを対象にする（DDL 前の Parse は確定時点の USAGE で解決されるため別の挙動）。
#[test]
fn unqualified_names_resolve_by_the_txn_usage_when_parsed_after_ddl() {
    let scenarios: &[&[&str]] = &[
        &["SET search_path TO s, public", "SELECT a FROM t ORDER BY a"],
        &["SET search_path TO s, public", "COPY t TO STDOUT"],
    ];
    let parse_at = ParseAt::AfterDdl;
    {
        let r = run_world_ext(
            "u4040",
            World::Target,
            Entry::Extended,
            parse_at,
            &["REVOKE SELECT ON t FROM rb"],
            &["GRANT USAGE ON SCHEMA s TO rb"],
            scenarios,
        );
        assert!(
            r[0][1].contains("=> rows [[Text(\"s1\")]]"),
            "{parse_at:?}: {r:?}"
        );
        assert!(r[1][1].contains("=> copy-to ok"), "{parse_at:?}: {r:?}");
        let o = run_world_ext(
            "uo4040",
            World::Oracle,
            Entry::Extended,
            parse_at,
            &["REVOKE SELECT ON t FROM rb"],
            &["GRANT USAGE ON SCHEMA s TO rb"],
            scenarios,
        );
        assert_eq!(o, r, "{parse_at:?}");
    }
}
