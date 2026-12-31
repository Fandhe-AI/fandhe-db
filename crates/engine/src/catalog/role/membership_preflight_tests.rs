//! ロールのメンバーシップの `GRANT`・`REVOKE` で、占有の前の判定と本体の結果が食い違わないことの単体テスト（SQL-40 の
//! ポインタ、Issue #4675。設計記録: `docs/design/privilege-check-paths.md`「占有の前の判定」）。
//!
//! 小さいロールの集まりに無作為のメンバーシップを置き、無作為の文を両方の経路へ流して比べる。乱数は固定の種から作る。

use super::membership_apply::{MemberSpec, MembershipOpt, MembershipRequest};
use super::*;
use crate::catalog::txn_target::CatalogTarget;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

const TENANT: &str = "t1";
/// 無作為に置くメンバーシップの数と、それぞれに流す文の数。
const STATES: usize = 60;
const REQUESTS: usize = 150;
const ROLES: usize = 6;

/// 固定の種の乱数（xorshift64）。
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % n
    }
    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
    /// `0..n` から重複なしに `k` 個。
    fn pick(&mut self, n: usize, k: usize) -> Vec<usize> {
        let mut all: Vec<usize> = (0..n).collect();
        for i in 0..k {
            let j = i + self.below(n - i);
            all.swap(i, j);
        }
        all.truncate(k);
        all
    }
}

fn name(i: usize) -> String {
    format!("r{i}")
}

/// メンバーシップ（メンバー・付与されたロールの番号・ADMIN の有無）。
type Edges = Vec<(usize, usize, bool)>;

/// メンバーシップを循環の無い無作為のものへ置き換えて確定し、置いたものを返す。付与者は、できるだけそのロールの ADMIN を
/// 持つロールから選ぶ（文の実行で実際に作られる行に近づけ、後の文の付与者と一致する行を増やす）。
fn reset(s: &Storage, ids: &[u64], rng: &mut Rng) -> Edges {
    let order = rng.pick(ROLES, ROLES);
    let mut rows: Edges = Vec::new();
    for (i, a) in order.iter().enumerate() {
        for b in order.iter().skip(i + 1) {
            if rng.one_in(2) {
                rows.push((*a, *b, rng.one_in(2)));
            }
        }
    }
    s.run_catalog_write(None, |txn| {
        for m in ids {
            for g in ids.iter().filter(|g| *g != m) {
                if get_membership(txn, TENANT, *m, *g)?.is_some() {
                    remove_membership_in_txn(txn, TENANT, *m, *g)?;
                }
            }
        }
        for (member, granted, admin) in &rows {
            let admins: Vec<usize> = rows
                .iter()
                .filter(|(m, g, admin)| *admin && g == granted && m != member)
                .map(|(m, _, _)| *m)
                .collect();
            let grantor = if admins.is_empty() || rng.one_in(4) {
                rng.below(ROLES)
            } else {
                admins[rng.below(admins.len())]
            };
            let opts = MembershipOptions {
                admin: *admin,
                inherit: rng.one_in(2),
                set: rng.one_in(2),
                grantor_id: Some(ids[grantor]),
                grantor_root: rng.one_in(6),
            };
            put_membership_in_txn(txn, TENANT, ids[*member], ids[*granted], opts)?;
        }
        Ok::<_, CatalogError>(((), true))
    })
    .expect("reset");
    rows
}

#[test]
fn the_first_check_agrees_with_the_real_one_on_random_memberships() {
    let path = unique_db_path("membership-preflight-random");
    let _guard = CleanupGuard(path.clone());
    let s = Storage::open(&path).expect("open");
    let ids: Vec<u64> = (0..ROLES)
        .map(|i| {
            let def = RoleDef {
                id: 0,
                name: name(i),
                attributes: RoleAttributes {
                    inherit: true,
                    ..RoleAttributes::default()
                },
                connection_limit: -1,
                valid_until: None,
                scram_verifier: Vec::new(),
                legacy_phc: Vec::new(),
            };
            s.create_role(TENANT, &def).expect("role")
        })
        .collect();
    let mut rng = Rng(0x4675_4675_4675_4675);
    // 前の判定の結果ごとの件数（拒否・変更なし・占有へ進む）。
    let (mut denied, mut unchanged, mut passed) = (0usize, 0usize, 0usize);
    for _ in 0..STATES {
        let edges = reset(&s, &ids, &mut rng);
        for _ in 0..REQUESTS {
            // 半分は、ADMIN を持つロールから始めて、実行ロール自身の `INHERIT` だけを変える形へ寄せる。先のロールの
            // 変更が自分の継承の範囲を変え、後のロールの付与者が入れ替わる（完全に無作為な文は大半が最初の判定で
            // 拒否され、CI の件数ではこの形がほとんど現れない）。
            let admins: Vec<(usize, usize)> = edges
                .iter()
                .filter(|(_, _, admin)| *admin)
                .map(|(m, g, _)| (*m, *g))
                .collect();
            let mut actor = rng.below(ROLES);
            let mut chosen: Vec<usize> = Vec::new();
            if !admins.is_empty() && rng.one_in(2) {
                let (member, first) = admins[rng.below(admins.len())];
                actor = member;
                let rest: Vec<usize> = edges
                    .iter()
                    .filter(|(m, g, _)| *m == actor && *g != first)
                    .map(|(_, g, _)| *g)
                    .collect();
                chosen.push(first);
                let more = rng.below(rest.len() + 1);
                chosen.extend(rng.pick(rest.len(), more).into_iter().map(|i| rest[i]));
            }
            let to_self = !chosen.is_empty();
            if !to_self {
                let count = 1 + rng.below(3);
                chosen = rng.pick(ROLES, count);
            }
            let roles: Vec<String> = chosen.into_iter().map(name).collect();
            let member_count = 1 + rng.below(2);
            let members: Vec<MemberSpec> = if to_self {
                vec![MemberSpec::Name(name(actor))]
            } else {
                rng.pick(ROLES, member_count)
                    .into_iter()
                    .map(|i| MemberSpec::Name(name(i)))
                    .collect()
            };
            let all = [
                MembershipOpt::Admin,
                MembershipOpt::Inherit,
                MembershipOpt::Set,
            ];
            let mut with_options = Vec::new();
            for opt in all {
                let named = if to_self {
                    opt == MembershipOpt::Inherit
                } else {
                    rng.one_in(2)
                };
                if named {
                    with_options.push((opt, rng.one_in(2)));
                }
            }
            let is_grant = to_self || !rng.one_in(4);
            let req = MembershipRequest {
                is_grant,
                actor_id: ids[actor],
                owner_equivalent: !to_self && rng.one_in(6),
                roles: &roles,
                members: &members,
                with_options: if is_grant { &with_options } else { &[] },
                option_for: (!is_grant && rng.one_in(2)).then(|| all[rng.below(3)]),
                cascade: !is_grant && rng.one_in(2),
            };
            let first = s
                .begin_preflight()
                .expect("preflight")
                .run(|target| s.apply_membership_changes_in(target, TENANT, &req));
            // 確定せずに捨てる（次の文も同じ状態から始める）。
            let txn = s.begin_write_txn().expect("begin");
            let real = s.apply_membership_changes_in(CatalogTarget::Shared(&txn), TENANT, &req);
            drop(txn);
            let n = denied + unchanged + passed;
            let what = || {
                let rows: Vec<_> = ids
                    .iter()
                    .map(|id| list_memberships_limited(&open_read(&s), TENANT, *id, 100))
                    .collect();
                format!(
                    "#{n} {req:?}\nmemberships by member: {rows:?}\nfirst={first:?}\nreal={real:?}"
                )
            };
            match &first {
                Err(e) => {
                    denied += 1;
                    let same = matches!(&real, Err(r) if format!("{r:?}") == format!("{e:?}"));
                    assert!(same, "denied only by the first check: {}", what());
                }
                Ok(Some(o)) => {
                    unchanged += 1;
                    let same = matches!(&real, Ok(r) if r == o && r.rows_changed == 0);
                    assert!(same, "unchanged only for the first check: {}", what());
                }
                Ok(None) => {
                    passed += 1;
                    // 1 つのロールへの `GRANT` の拒否は、ADMIN を外す変更の依存を除き、占有の前に決まる。
                    let decided = is_grant
                        && roles.len() == 1
                        && !with_options.contains(&(MembershipOpt::Admin, false));
                    assert!(
                        !decided || real.is_ok(),
                        "denied after the writer: {}",
                        what()
                    );
                }
            }
        }
    }
    assert!(denied > 100 && unchanged > 100 && passed > 100);
}

fn open_read(s: &Storage) -> redb::ReadTransaction {
    use redb::ReadableDatabase;
    s.db().begin_read().expect("read")
}
