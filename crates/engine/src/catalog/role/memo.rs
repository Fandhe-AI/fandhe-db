//! ロールの実在確認が走査で分かったことの覚え（Issue #4731。SQL-39・RLS-12 のポインタ）。
//!
//! 改名・削除されたロール、名前を持たないセッションの実在確認は、名前の 1 件引きが当たらず、テナントのロールを
//! 走査する。走査の結果を [`crate::storage::Storage`] が 1 つだけ持ち（プロセス内・保存しない）、
//! [`super::role_exists_in_txn`] が次の確認で使う。
//!
//! # 不変条件
//!
//! - キーは (テナント, ロール内部 ID)。内部 ID は再利用しないので、名前・セッション・`SET ROLE` に依らない。
//! - 覚えるのは確定済みの読み取りで分かったことだけ。書き込みトランザクションの結果は `ROLLBACK` で戻りうる。
//! - 覚えた名前は手掛かりで、使うときは表を引いて ID の一致を確かめる。覚えだけで実在とはしない。
//! - 削除済みは戻らない。名前の手掛かりで上書きしない。
//! - 容量を超えたら全部捨てる。ロックが壊れていれば使わない。どちらも走査に戻る。
//! - 覚えが当たる確認は他の行を読まない。走査なら `XX000` になる他の行の破損は、走査に戻るまで応答に出ない。

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

/// 覚える件数の上限（DDL の繰り返しで際限なく増えないようにする）。
const CAPACITY: usize = 65_536;

/// 1 つのロール ID について分かったこと。
#[derive(Debug, Clone)]
pub(super) enum Remembered {
    /// 直近の走査で見つかった名前。
    Name(Arc<str>),
    /// 払い出し済みの ID が確定済みの表に無い。
    Dropped,
}

#[derive(Debug, Default)]
struct Entries {
    by_tenant: HashMap<String, HashMap<u64, Remembered>>,
    len: usize,
}

/// モジュールドキュメントの覚え。
#[derive(Debug, Default)]
pub(crate) struct RoleIdMemo(RwLock<Entries>);

impl RoleIdMemo {
    pub(super) fn get(&self, tenant: &str, id: u64) -> Option<Remembered> {
        let entries = self.0.read().ok()?;
        entries.by_tenant.get(tenant)?.get(&id).cloned()
    }

    pub(super) fn remember(&self, tenant: &str, id: u64, value: Remembered) {
        self.remember_bounded(tenant, id, value, CAPACITY);
    }

    fn remember_bounded(&self, tenant: &str, id: u64, value: Remembered, capacity: usize) {
        let Ok(mut entries) = self.0.write() else {
            return;
        };
        match entries.by_tenant.get(tenant).and_then(|ids| ids.get(&id)) {
            // 削除済みは、古いスナップショットで見つかった名前で上書きしない。
            Some(Remembered::Dropped) => return,
            Some(Remembered::Name(_)) => {}
            None => {
                if entries.len >= capacity {
                    *entries = Entries::default();
                }
                entries.len = entries.len.saturating_add(1);
            }
        }
        // テナント名の確保は、そのテナントの最初の 1 件だけ。
        match entries.by_tenant.get_mut(tenant) {
            Some(ids) => {
                ids.insert(id, value);
            }
            None => {
                let ids = HashMap::from([(id, value)]);
                entries.by_tenant.insert(tenant.to_string(), ids);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(memo: &RoleIdMemo, tenant: &str, id: u64) -> Option<String> {
        match memo.get(tenant, id)? {
            Remembered::Name(name) => Some(name.to_string()),
            Remembered::Dropped => Some("<dropped>".to_string()),
        }
    }

    #[test]
    fn a_dropped_id_is_terminal_and_tenants_are_separate() {
        let memo = RoleIdMemo::default();
        memo.remember("t1", 1, Remembered::Name("a".into()));
        memo.remember("t1", 1, Remembered::Name("b".into()));
        assert_eq!(name(&memo, "t1", 1).as_deref(), Some("b"));
        assert_eq!(name(&memo, "t2", 1), None);
        memo.remember("t1", 1, Remembered::Dropped);
        memo.remember("t1", 1, Remembered::Name("c".into()));
        assert_eq!(name(&memo, "t1", 1).as_deref(), Some("<dropped>"));
    }

    #[test]
    fn a_full_memo_is_cleared_and_stays_within_capacity() {
        let memo = RoleIdMemo::default();
        for id in 1..=3 {
            memo.remember_bounded("t1", id, Remembered::Dropped, 2);
        }
        assert_eq!(name(&memo, "t1", 1), None);
        assert_eq!(name(&memo, "t1", 3).as_deref(), Some("<dropped>"));
        // 既にある ID の更新は件数を増やさない。
        memo.remember_bounded("t1", 4, Remembered::Name("a".into()), 2);
        memo.remember_bounded("t1", 4, Remembered::Name("b".into()), 2);
        assert_eq!(name(&memo, "t1", 3).as_deref(), Some("<dropped>"));
    }
}
