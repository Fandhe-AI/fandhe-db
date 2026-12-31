//! SEQUENCE・関数単位の権限の判定部品（SQL-40・RLS-12 のポインタ、Issue #2235。設計記録:
//! `docs/design/role-privilege-model.md`「Issue #2235 実装記録」S1・S2・S7）。
//!
//! 役割: `schema_privilege.rs` と同じ流儀で、カタログ（`Storage`）に依存しない判定の唯一の分岐点を置く。
//! - [`check_any_of`]: SEQUENCE の判定（`nextval` は USAGE か UPDATE、`currval`・`lastval` は USAGE か SELECT、
//!   `setval` は UPDATE。いずれか 1 ビットで可）。ACL の読み取りは呼び出し元が渡す `lookup` に閉じる。
//! - [`FunctionAclScope`]: 関数 EXECUTE の拒否集合を運ぶスレッドローカルの RAII スコープ。`core.rs` が
//!   セッションの文を実行する区間の頭で、束縛ロールが EXECUTE を持たないカタログ由来の関数名の集合を
//!   1 回の読み取り txn で作って張る。参照点は式束縛（`udf_call::bind_call` の宣言的 UDF の展開）と
//!   `LANGUAGE sql|plpgsql` の関数の解決（`routine_fold`・`function_scan::plan`）で、入れ子の展開・ビュー本文・
//!   CHECK／DEFAULT・PL/pgSQL 本体内の呼び出しも同じ点を通るため、呼び出し元ロールで判定される
//!   （PostgreSQL と同じ）。書き込みの占有を取った直後に [`FunctionAclScope::refresh`] が集合を引き直し、すでに
//!   通した関数も判定し直す（Issue #4675。占有を待つ間に確定した `REVOKE` を反映する）。
//!
//! 主体の扱い: ACL で判定すべき主体は `schema_privilege::acl_checked_principal`（束縛済みかつ所有者相当
//! でない主体）だけ。未束縛・所有者相当・セッションを持たない Rust API 経路は検査しない（#1971 で全セッション
//! が束縛された時点で全面適用になる。S1）。スコープが張られていない区間（内部経路）は検査しないが、公開の
//! セッション入口はすべてスコープを張る（`core.rs` の `function_acl_scope`）。
//!
//! 拒否は固定文言の `InsufficientPrivilege`（`42501`）で、名前・ID・ACL の断片を含めない。

use std::cell::RefCell;
use std::collections::BTreeSet;

use crate::sql::allowlist::SqlSurfaceError;

/// ACL で判定すべき主体 `role` が、`needed_any` のいずれかのビットを持つか検査する。`lookup(role_id)` は
/// そのロールが対象に持つ権限ビットの和（PUBLIC 込み）を返す。`role` が `None`（検査しない主体）なら
/// `lookup` を呼ばずに通す。読み取りの失敗は呼び出し元の `Err` のまま伝える（fail-closed）。
pub(crate) fn check_any_of(
    role: Option<u64>,
    needed_any: u16,
    lookup: &dyn Fn(u64) -> Result<u16, SqlSurfaceError>,
) -> Result<(), SqlSurfaceError> {
    let Some(role) = role else {
        return Ok(());
    };
    if lookup(role)? & needed_any != 0 {
        Ok(())
    } else {
        Err(SqlSurfaceError::InsufficientPrivilege)
    }
}

/// 1 つの文の実行区間の、関数 EXECUTE の判定。
struct FunctionAcl {
    /// EXECUTE を持たない関数名（小文字）。
    denied: BTreeSet<String>,
    /// この区間で [`check_execute`] を通した関数名（小文字）。
    passed: BTreeSet<String>,
    tenant: String,
    role: u64,
}

thread_local! {
    /// 現在の文の実行区間の判定。`None` はスコープ外。
    static ACL: RefCell<Option<FunctionAcl>> = const { RefCell::new(None) };
}

/// 関数 EXECUTE の拒否集合を張る RAII ガード。drop で直前の状態へ戻す（入れ子・panic でも他の文脈へ
/// 漏れない）。
pub(crate) struct FunctionAclScope {
    prev: Option<FunctionAcl>,
}

impl FunctionAclScope {
    /// 現スレッドへ拒否集合を張る（`denied` の名前は小文字。`tenant`・`role` は引き直しに使う）。
    pub(crate) fn enter(denied: BTreeSet<String>, tenant: &str, role: u64) -> Self {
        let acl = FunctionAcl {
            denied,
            passed: BTreeSet::new(),
            tenant: tenant.to_string(),
            role,
        };
        FunctionAclScope {
            prev: ACL.replace(Some(acl)),
        }
    }

    /// 張ってあるスコープの拒否集合に、`lookup(tenant, role)` が返す今の拒否集合を足す（通る集合は広げない）。すでに
    /// 通した関数が拒否に変わっていれば `42501`。スコープが無ければ何もしない。
    pub(crate) fn refresh(
        lookup: impl FnOnce(&str, u64) -> Result<BTreeSet<String>, SqlSurfaceError>,
    ) -> Result<(), SqlSurfaceError> {
        ACL.with_borrow_mut(|acl| {
            let Some(acl) = acl else {
                return Ok(());
            };
            acl.denied.extend(lookup(&acl.tenant, acl.role)?);
            if acl.passed.is_disjoint(&acl.denied) {
                Ok(())
            } else {
                Err(SqlSurfaceError::InsufficientPrivilege)
            }
        })
    }

    /// スコープが既に張られているか（入れ子の入口が二重に読み取り txn を開かないための判定）。
    pub(crate) fn is_active() -> bool {
        ACL.with_borrow(Option::is_some)
    }
}

impl Drop for FunctionAclScope {
    fn drop(&mut self) {
        let prev = self.prev.take();
        ACL.set(prev);
    }
}

/// カタログ由来の関数 `name` の呼び出しを許すか検査する（解決点から呼ぶ。式束縛・ルーチン解決）。
/// スコープが無い区間・拒否集合に載らない名前は通す。
pub(crate) fn check_execute(name: &str) -> Result<(), SqlSurfaceError> {
    ACL.with_borrow_mut(|acl| {
        let Some(acl) = acl else {
            return Ok(());
        };
        let name = name.to_ascii_lowercase();
        if acl.denied.contains(&name) {
            return Err(SqlSurfaceError::InsufficientPrivilege);
        }
        acl.passed.insert(name);
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unreachable_lookup(_: u64) -> Result<u16, SqlSurfaceError> {
        panic!("lookup must not run for this principal");
    }

    #[test]
    fn exempt_principal_skips_the_lookup() {
        assert!(check_any_of(None, 0b1, &unreachable_lookup).is_ok());
    }

    #[test]
    fn any_one_bit_is_enough() {
        let held = |bits: u16| move |_: u64| Ok(bits);
        assert!(check_any_of(Some(7), 0b101, &held(0b001)).is_ok());
        assert!(check_any_of(Some(7), 0b101, &held(0b100)).is_ok());
        let deny = check_any_of(Some(7), 0b101, &held(0b010)).expect_err("no bit");
        assert_eq!(deny.wire_code(), "42501");
        assert!(check_any_of(Some(7), 0b101, &held(0)).is_err());
    }

    #[test]
    fn lookup_failure_is_fail_closed() {
        let boom = |_: u64| {
            Err(SqlSurfaceError::Internal {
                detail: "x".to_string(),
            })
        };
        assert!(check_any_of(Some(7), 0b1, &boom).is_err());
    }

    #[test]
    fn scope_denies_only_listed_names_and_restores_on_drop() {
        assert!(!FunctionAclScope::is_active());
        assert!(check_execute("f").is_ok());
        {
            let _s = FunctionAclScope::enter(BTreeSet::from(["f".to_string()]), "t", 7);
            assert!(FunctionAclScope::is_active());
            assert_eq!(check_execute("F").expect_err("denied").wire_code(), "42501");
            assert!(check_execute("g").is_ok());
            {
                let _inner = FunctionAclScope::enter(BTreeSet::new(), "t", 7);
                assert!(check_execute("f").is_ok());
            }
            assert!(check_execute("f").is_err());
        }
        assert!(!FunctionAclScope::is_active());
        assert!(check_execute("f").is_ok());
    }

    #[test]
    fn refresh_adds_denials_and_judges_the_functions_already_passed() {
        let now = |names: &'static [&'static str]| {
            move |tenant: &str, role: u64| {
                assert_eq!((tenant, role), ("t", 7));
                Ok(names.iter().map(|n| n.to_string()).collect())
            }
        };
        assert!(FunctionAclScope::refresh(|_, _| panic!("no scope")).is_ok());
        let _s = FunctionAclScope::enter(BTreeSet::from(["f".to_string()]), "t", 7);
        assert!(check_execute("G").is_ok());
        // 通していない関数が拒否に変わっただけなら、文は続く。以後の呼び出しは拒否する。
        assert!(FunctionAclScope::refresh(now(&["h"])).is_ok());
        assert!(check_execute("h").is_err());
        // 先に拒否だった関数は、付与されても文の終わりまで拒否のまま。
        assert!(check_execute("f").is_err());
        let error = FunctionAclScope::refresh(now(&["g"])).expect_err("g was called");
        assert_eq!(error.wire_code(), "42501");
        let broken = |_: &str, _: u64| {
            Err(SqlSurfaceError::Internal {
                detail: "x".to_string(),
            })
        };
        assert!(FunctionAclScope::refresh(broken).is_err());
    }
}
