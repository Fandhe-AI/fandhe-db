//! 利用者定義ポリシーを「このセッションに適用するか」の単一の判定点（RLS-13・Issue #2278）。
//!
//! 役割: `catalog::row_security::RowSecurityState`（表 x テナントの ENABLE／FORCE）と、セッション側の
//! 事情（所有者か・`BYPASSRLS` を持つか・`row_security` が on か）を PostgreSQL 17 の判定順で合成する。
//! 読み取り側（#2276）・書き込み側（#2277 の WITH CHECK）の判定点は、第 2 の判定系を作らずここを呼ぶ。
//!
//! **テナント境界には一切触れない**: [`PolicyDecision::Skip`] で外れるのは利用者ポリシーだけで、
//! `PolicyContext::is_visible`／`ImplicitRlsHook`／`RlsSafetyNet` は本判定と独立に常に適用される
//! （`docs/design/row-security-policy-composition.md` の判断 A。BYPASSRLS でも他テナントは不可視）。
//!
//! fail-closed: ロール未紐付け・所有者表（#2236）未実装の間は「BYPASSRLS なし・非所有者」とみなし、
//! 利用者ポリシーを適用する側（狭める側）へ倒す。
//!
//! `TO <ロール>` の適用（#4371）は [`retain_applicable`] だけが行う。現在ロール（メンバーシップの継承を含む）に
//! 効かない定義を除き、ロール未束縛で名前付きロール宛の定義が該当するときは文を拒否する。

use crate::catalog::policy::{names_roles, PolicyCommand, PolicyDef, PolicyRole};
use crate::catalog::role::graph::{effective_roles_in_txn, Mode};
use crate::catalog::role::roles_exist_by_ids_in_txn;
use crate::catalog::row_security::RowSecurityState;
use crate::sql::mode::SessionState;
use crate::storage::read_source::ReadSource;

/// 名前付きロール宛のポリシーがあるのにロールが未束縛のときの固定文言（`0A000`。名前を含めない）。
pub(crate) const MSG_ROLE_UNBOUND: &str =
    "row-level security policies for named roles require a bound role";

thread_local! {
    /// 現在の文の実行区間に束縛された `row_security`（`true` = on）。スコープが無い経路（NoSQL・内部
    /// 書き込み等）は既定の on（利用者ポリシーを適用する側。fail-closed）。
    static ROW_SECURITY_ON: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    /// 現在の文の実行区間に束縛された現在ロール ID（未束縛・スコープ外は `None`）。
    static POLICY_ROLE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// セッションの `row_security` を文の実行区間へ束縛する RAII（`core.rs` のセッション入口が
/// `session_time_zone_scope` と同じ区間で張る）。書き込みの検査点（`policy_eval::compile_in_txn`）は
/// `SessionState` を持たないため、この束縛経由で [`decide`] へ実行時の値を渡す。
pub(crate) struct RowSecurityScope {
    prev: bool,
    prev_role: Option<u64>,
}

impl RowSecurityScope {
    /// `role` はセッションの現在ロール ID（`TO <ロール>` の適用判定に使う。未束縛は `None`）。
    pub(crate) fn enter(on: bool, role: Option<u64>) -> Self {
        let prev = ROW_SECURITY_ON.with(|c| c.replace(on));
        let prev_role = POLICY_ROLE.with(|c| c.replace(role));
        Self { prev, prev_role }
    }
}

impl Drop for RowSecurityScope {
    fn drop(&mut self) {
        ROW_SECURITY_ON.with(|c| c.set(self.prev));
        POLICY_ROLE.with(|c| c.set(self.prev_role));
    }
}

/// 現在スレッドに束縛された現在ロール ID（スコープが無ければ `None`）。
pub(crate) fn current_policy_role() -> Option<u64> {
    POLICY_ROLE.with(std::cell::Cell::get)
}

/// [`retain_applicable`] の拒否理由。呼び出し元が各経路のエラー型へ写す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotApplicable {
    /// ロール未束縛で、該当するコマンドに名前付きロール宛の定義がある（`0A000`）。
    RoleUnbound,
    /// ロールの解決・探索に失敗した（保存 ID の不在・探索の上限・破損。`XX000`）。
    Unresolvable,
}

/// `defs` から、ロール `role` に効く定義だけを残す（単一の判定点。読み取り・書き込み・カーソルの指紋が共有する）。
///
/// - 前提: `commands` は文が評価する層。該当しない定義（`FOR` が別）は判定せずそのまま残す（後段が除く）。
/// - 適用: `PUBLIC` 宛は常に、名前付きは `role` から `INHERIT` の辺で到達できるロールに含まれるとき。
/// - エラー: 該当定義に名前付きがあり `role` が未束縛なら `RoleUnbound`。それ以外の失敗は `Unresolvable`。
///   どちらも文を拒否し、ロールを黙って落として適用範囲を変えない。
pub(crate) fn retain_applicable_for<R: ReadSource>(
    src: &R,
    tenant: &str,
    role: Option<u64>,
    defs: Vec<PolicyDef>,
    commands: &[PolicyCommand],
) -> Result<Vec<PolicyDef>, NotApplicable> {
    let relevant = |d: &PolicyDef| d.command == PolicyCommand::All || commands.contains(&d.command);
    if !defs.iter().any(|d| relevant(d) && names_roles(&d.roles)) {
        return Ok(defs);
    }
    let Some(role) = role.filter(|r| *r != 0) else {
        return Err(NotApplicable::RoleUnbound);
    };
    let mut named: Vec<u64> = defs
        .iter()
        .filter(|d| relevant(d))
        .flat_map(|d| d.roles.iter())
        .filter_map(|r| match r {
            PolicyRole::Role(id) => Some(*id),
            PolicyRole::Public => None,
        })
        .collect();
    named.sort_unstable();
    named.dedup();
    // 保存 ID が実在しない定義は黙って落とさない（RESTRICTIVE が消えて広がるのを防ぐ）。
    let exists =
        roles_exist_by_ids_in_txn(src, tenant, &named).map_err(|_| NotApplicable::Unresolvable)?;
    if exists.iter().any(|e| !e) {
        return Err(NotApplicable::Unresolvable);
    }
    let reach: Vec<u64> = effective_roles_in_txn(src, tenant, role, Mode::Inherit)
        .map_err(|_| NotApplicable::Unresolvable)?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    Ok(defs
        .into_iter()
        .filter(|d| {
            !relevant(d)
                || d.roles.iter().any(|r| match r {
                    PolicyRole::Public => true,
                    PolicyRole::Role(id) => reach.contains(id),
                })
        })
        .collect())
}

/// [`retain_applicable_for`] を文の実行区間に束縛された現在ロールで呼ぶ（スコープ外は未束縛）。
pub(crate) fn retain_applicable<R: ReadSource>(
    src: &R,
    tenant: &str,
    defs: Vec<PolicyDef>,
    commands: &[PolicyCommand],
) -> Result<Vec<PolicyDef>, NotApplicable> {
    retain_applicable_for(src, tenant, current_policy_role(), defs, commands)
}

/// 現在スレッドに束縛された `row_security`（スコープが無ければ on）。
pub(crate) fn current_row_security() -> bool {
    ROW_SECURITY_ON.with(std::cell::Cell::get)
}

/// 判定に使うセッション側の事情。判定は実行時に現在の [`SessionState`] から作り、準備済み文や
/// 各種キャッシュのキーには混ぜない（判断 A）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolicyActor {
    /// 現在のロール ID（未紐付けは `None`）。
    pub current_role_id: Option<u64>,
    /// セッションのロール ID（未紐付けは `None`）。
    pub session_role_id: Option<u64>,
    /// 現在のロール自身が `BYPASSRLS` を持つか。継承しない（PG 17 と同じ）。ロール属性のカタログ
    /// （#1961）が入るまで常に `false`（利用者ポリシーを適用する側。fail-closed）。
    pub bypass_rls: bool,
    /// `row_security` が on か。
    pub row_security: bool,
}

impl PolicyActor {
    /// 現在のセッションから作る。呼び出し元は読み書きの判定点（`sql::policy_eval` 等）。
    pub fn from_session(session: &SessionState) -> Self {
        Self {
            current_role_id: session.current_role_id(),
            session_role_id: session.session_role_id(),
            bypass_rls: false,
            row_security: session.row_security(),
        }
    }
}

/// [`decide`] の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyDecision {
    /// 利用者ポリシーを適用しない（テナント境界は別途常に適用される）。
    Skip,
    /// 利用者ポリシーを適用する。
    Apply,
    /// 適用されるはずだが `row_security = off` のため文を拒否する（`42501`。fail-closed）。
    /// 呼び出し元は副作用ゼロのうちに（行を書く前に）文全体を拒否する。
    RejectRowSecurityOff,
}

/// PostgreSQL 17 の `check_enable_rls` と同じ順序で適用可否を決める。
///
/// 1. 表が ENABLE でなければ `Skip`
/// 2. `BYPASSRLS` なら `Skip`
/// 3. 所有者で FORCE でなければ `Skip`
/// 4. `row_security = off` なら `RejectRowSecurityOff`
/// 5. それ以外は `Apply`
///
/// `is_owner` は呼び出し側が渡す。所有者表（#2236）が入るまでは `false` 固定（狭める側）。
pub fn decide(state: RowSecurityState, actor: &PolicyActor, is_owner: bool) -> PolicyDecision {
    if !state.enabled {
        return PolicyDecision::Skip;
    }
    if actor.bypass_rls {
        return PolicyDecision::Skip;
    }
    if is_owner && !state.forced {
        return PolicyDecision::Skip;
    }
    if !actor.row_security {
        return PolicyDecision::RejectRowSecurityOff;
    }
    PolicyDecision::Apply
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RLS-13: enabled x forced x is_owner x bypass_rls x row_security の全 32 通りが PG 17 の順序どおり。
    #[test]
    fn decide_matches_pg17_order_for_all_combinations() {
        for bits in 0u8..32 {
            let enabled = bits & 1 != 0;
            let forced = bits & 2 != 0;
            let is_owner = bits & 4 != 0;
            let bypass = bits & 8 != 0;
            let rs = bits & 16 != 0;
            let actor = PolicyActor {
                current_role_id: None,
                session_role_id: None,
                bypass_rls: bypass,
                row_security: rs,
            };
            let expected = if !enabled || bypass || (is_owner && !forced) {
                PolicyDecision::Skip
            } else if !rs {
                PolicyDecision::RejectRowSecurityOff
            } else {
                PolicyDecision::Apply
            };
            assert_eq!(
                decide(RowSecurityState { enabled, forced }, &actor, is_owner),
                expected,
                "enabled={enabled} forced={forced} owner={is_owner} bypass={bypass} rs={rs}"
            );
        }
    }

    /// 既定セッション（ロール未紐付け・row_security on）は ENABLE 済みの表に利用者ポリシーを適用する。
    #[test]
    fn default_session_applies_policies_fail_closed() {
        let actor = PolicyActor::from_session(&SessionState::default());
        assert!(!actor.bypass_rls && actor.row_security);
        assert_eq!(actor.current_role_id, None);
        let st = RowSecurityState {
            enabled: true,
            forced: false,
        };
        assert_eq!(decide(st, &actor, false), PolicyDecision::Apply);
    }

    /// off のセッションは、ENABLE していない表には影響しない。
    #[test]
    fn row_security_off_is_irrelevant_for_disabled_tables() {
        let mut s = SessionState::default();
        s.set_row_security(false);
        let actor = PolicyActor::from_session(&s);
        assert_eq!(
            decide(RowSecurityState::default(), &actor, false),
            PolicyDecision::Skip
        );
    }
}

#[cfg(test)]
mod scope_tests {
    use super::*;

    /// スコープは入れ子で巻き戻り、既定は on。
    #[test]
    fn scope_nests_and_restores() {
        assert!(current_row_security());
        {
            let _a = RowSecurityScope::enter(false, Some(7));
            assert!(!current_row_security());
            assert_eq!(current_policy_role(), Some(7));
            {
                let _b = RowSecurityScope::enter(true, None);
                assert!(current_row_security());
                assert_eq!(current_policy_role(), None);
            }
            assert!(!current_row_security());
            assert_eq!(current_policy_role(), Some(7));
        }
        assert!(current_row_security());
        assert_eq!(current_policy_role(), None);
    }
}

#[cfg(test)]
mod retain_tests {
    use super::*;
    use redb::ReadableDatabase;

    fn def(roles: Vec<PolicyRole>, command: PolicyCommand) -> PolicyDef {
        PolicyDef {
            id: 1,
            name: "p".to_string(),
            permissive: true,
            command,
            roles,
            using_sql: None,
            check_sql: None,
            referenced_columns: Vec::new(),
            arith: crate::sql::udf_call::ExprArith::Float,
        }
    }

    /// 未束縛・保存 ID の不在は拒否し、`PUBLIC` だけ・別コマンドの名前付きは判定せずに通す（fail-closed）。
    #[test]
    fn unbound_and_dangling_ids_are_rejected() {
        let path = crate::test_util::temp_db::unique_db_path("pol_retain");
        let _g = crate::test_util::temp_db::CleanupGuard(path.clone());
        let s = crate::storage::Storage::open(&path).expect("open");
        let rt = s.db().begin_read().expect("read");
        let named = vec![def(vec![PolicyRole::Role(99)], PolicyCommand::All)];
        let sel = [PolicyCommand::Select];
        let run = |role, defs: Vec<PolicyDef>| retain_applicable_for(&rt, "t1", role, defs, &sel);
        assert_eq!(
            run(None, named.clone()).unwrap_err(),
            NotApplicable::RoleUnbound
        );
        assert_eq!(
            run(Some(0), named.clone()).unwrap_err(),
            NotApplicable::RoleUnbound
        );
        assert_eq!(
            run(Some(1), named).unwrap_err(),
            NotApplicable::Unresolvable
        );
        let public = vec![def(vec![PolicyRole::Public], PolicyCommand::All)];
        assert_eq!(run(None, public.clone()).expect("public"), public);
        let other_cmd = vec![def(vec![PolicyRole::Role(99)], PolicyCommand::Insert)];
        assert_eq!(
            run(None, other_cmd.clone()).expect("insert only"),
            other_cmd
        );
    }
}
