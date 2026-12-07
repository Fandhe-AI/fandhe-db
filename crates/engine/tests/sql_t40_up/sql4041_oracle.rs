//! 所有者相当でない `rc` が積んだ SCHEMA の USAGE の `REVOKE` の後続文が、同じ REVOKE を autocommit で先に確定させた
//! 世界（オラクル）と結果・SQLSTATE・判定順で一致することの固定（Issue #4041。SQL-80・SQL-40 のポインタ）。

use crate::sql4039_oracle::SCENARIOS;
use crate::sql4041_common::{run_world_by, Case, Obs, World, CASES};

/// どの経路でも、`rb` の全シナリオと `rc` 自身の後続文が、Tx の結果とオラクルで一致する。
#[test]
fn nonowner_revoke_in_txn_matches_the_committed_oracle() {
    for c in CASES {
        for obs in [Obs::Rb, Obs::Rc] {
            let o = run_world_by(
                &format!("o4041-{}", c.name),
                World::Oracle,
                c,
                obs,
                SCENARIOS,
            );
            let t = run_world_by(
                &format!("t4041-{}", c.name),
                World::Target,
                c,
                obs,
                SCENARIOS,
            );
            assert_eq!(o, t, "{} {obs:?}", c.name);
        }
    }
}

/// 期待値の固定（双方が同じ誤りでも通るのを防ぐ）。DDL の結果は先頭の要素。
#[test]
fn revoke_effect_is_pinned_per_case() {
    let sel: &[&[&str]] = &[&["SELECT a FROM s.t ORDER BY a"]];
    for c in CASES {
        let t = run_world_by(&format!("p4041-{}", c.name), World::Target, c, Obs::Rb, sel);
        let last = t[0].last().expect("row");
        assert!(
            last.starts_with(c.rb_after),
            "{}: expected {} got {last} ({:?})",
            c.name,
            c.rb_after,
            t[0]
        );
        // DDL 自体は成功する（権限が変わる／変わらないに関わらず）。
        for d in &t[0][..t[0].len() - 1] {
            assert!(d.starts_with("GrantRevoke"), "{}: {d}", c.name);
        }
    }
}

/// 剥奪前（前準備だけ）の rb は通る。REVOKE が実際に状態を変えたこと（前後の差）を示す。
#[test]
fn before_the_revoke_rb_is_allowed_on_the_revoking_paths() {
    let sel: &[&[&str]] = &[&["SELECT a FROM s.t ORDER BY a"]];
    // grant-then-revoke は前準備に rb への付与が無い（Tx の中で付与して剥奪する）ため対象外。
    for c in CASES
        .iter()
        .filter(|c| c.rb_after == "42501" && c.name != "grant-then-revoke")
    {
        let before = Case {
            name: c.name,
            prep: c.prep,
            by: c.by,
            ddls: &[],
            rb_after: "rows",
        };
        let t = run_world_by(
            &format!("b4041-{}", c.name),
            World::Oracle,
            &before,
            Obs::Rb,
            sel,
        );
        assert!(t[0][0].starts_with("rows"), "{}: {:?}", c.name, t);
    }
}

/// 剥奪後の未修飾名は、USAGE の無い SCHEMA `s` を飛ばして `public.t` に解決される。
#[test]
fn unqualified_name_skips_the_revoked_schema() {
    let sc: &[&[&str]] = &[&["SET search_path TO s, public", "SELECT a FROM t ORDER BY a"]];
    let t = run_world_by("u4041", World::Target, &CASES[0], Obs::Rb, sc);
    let last = t[0].last().expect("row");
    assert!(last.starts_with("rows [[Text(\"p1\")]]"), "{last}");
}
