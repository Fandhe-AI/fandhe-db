//! ビューへ書く文を、`INSTEAD OF` のトリガーで動かすか、本文の表へ書くかの振り分け（TABLE-43・TABLE-45・SQL-40 のポインタ。
//! Issue #3193・#4693。設計記録: `docs/design/trigger-instead-of.md`・`docs/design/privilege-check-paths.md`）。
//!
//! 実行（`core.rs`・`core/view_instead_of.rs`・`core/merge_exec.rs`・`core/plpgsql_trigger_host.rs`・[`super::view_write_scope`]）と
//! 権限の判定（`privilege_gate/view_body.rs`）が、どちらもこのファイルの関数を使う。別々に判断すると、表へ書く文を、トリガーで
//! 動く文として判定しうる。
//!
//! 振り分けは、文が使う権限の種類ではなく、文のコマンドで決まる（PostgreSQL と同じ）。`INSERT` は、`ON CONFLICT` が行を
//! 更新しても `INSERT` のトリガーだけを見る。`MERGE` はトリガーへ振り分けない（トリガーがあれば `0A000`）。トリガーは、文が
//! 直接書くビューのものだけを見る。

use crate::catalog::privilege::PRIV_SELECT;
use crate::catalog::trigger::{
    list_triggers_in_source, TriggerDef, TriggerEvents, TriggerLevel, TriggerTiming,
};
use crate::catalog::CatalogError;
use crate::storage::read_source::ReadSource;

/// ビューへ書くコマンド。同じ名前のイベントのトリガーだけが、そのコマンドの文を置き換える。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ViewWriteCommand {
    Insert,
    Update,
    Delete,
}

impl ViewWriteCommand {
    /// このコマンドを置き換えるトリガーのイベント。
    pub(crate) fn event(self) -> u8 {
        match self {
            Self::Insert => TriggerEvents::INSERT,
            Self::Update => TriggerEvents::UPDATE,
            Self::Delete => TriggerEvents::DELETE,
        }
    }

    /// トリガーで動く文が、ビューの所有者に求める表の権限。`UPDATE`・`DELETE` は、対象の行を本文から読む。
    pub(crate) fn bits_when_replaced(self) -> u16 {
        match self {
            Self::Insert => 0,
            Self::Update | Self::Delete => PRIV_SELECT,
        }
    }

    /// 文が書くビューのトリガー `t` が、このコマンドの文を置き換えるか。
    pub(crate) fn is_replaced_by(self, t: &TriggerDef) -> bool {
        t.timing == TriggerTiming::InsteadOf
            && t.level == TriggerLevel::Row
            && t.events.contains(self.event())
    }

    /// `src` の状態で、`tenant` がビュー `view` へ流すこのコマンドの文を、トリガーが置き換えるか。ほかのテナントの定義は
    /// 見ない。
    pub(crate) fn is_replaced_in<R: ReadSource>(
        self,
        src: &R,
        tenant: &str,
        view: &str,
    ) -> Result<bool, CatalogError> {
        Ok(list_triggers_in_source(src, tenant, view)?
            .iter()
            .any(|t| self.is_replaced_by(t)))
    }
}
