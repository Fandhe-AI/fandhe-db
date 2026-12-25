//! 自動コミットの拡張クエリが、1 メッセージ（Bind・Execute）の処理の中で共有する確定済みスナップショット
//! （Issue #4302。SQL-40・RLS-12 のポインタ）。
//!
//! 判定ごとに別の最新のスナップショットを開くと、USAGE と表の権限が同時に有効だった時点が無くても通りうる。
//! 入口が 1 回だけ開いて全段へ渡す。portal には保存しない（Sync の時点はクライアントが決めるため、
//! 握り続けると redb のページを回収できず DoS になる）。

use super::EngineCore;
use crate::sql::allowlist::{SqlSurfaceError, Statement};
use crate::sql::mode::SessionState;
use crate::sql::transaction::{SessionTransaction, TransactionStatus};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// 自動コミット（`Idle`）の 1 メッセージの処理が共有する最新の確定済みスナップショット。
/// 空（明示 Tx・writer 取得後・`Failed`）のときは、各段が従来の読み取り元を選ぶ。
///
/// - 契約: ハンドラの関数の中で生成し、そこで破棄する（Sync を跨いで保持しない）。`Clone` を実装しない
/// - 寿命: LLM 呼び出し・コミット・応答の送出より前に手放す
#[derive(Default)]
pub struct AutocommitReadPoint {
    snap: Option<redb::ReadTransaction>,
}

impl AutocommitReadPoint {
    /// 空のハンドル（各段が従来どおり自前で読み取り元を選ぶ）。
    pub fn empty() -> Self {
        Self::default()
    }

    /// スナップショットを持つか。
    pub fn is_open(&self) -> bool {
        self.snap.is_some()
    }

    /// 共有するスナップショット。空、または `txn` が `Idle` でなければ `None`。
    /// - 理由: `Idle` で開いた点を `BEGIN` 後などの Tx へ渡しても、最新判定を古い点にすり替えない（fail-closed）
    pub(crate) fn snapshot_for(
        &self,
        txn: &SessionTransaction<'_>,
    ) -> Option<&redb::ReadTransaction> {
        if txn.status() == TransactionStatus::Idle {
            self.snap.as_ref()
        } else {
            None
        }
    }
}

impl EngineCore {
    /// `txn` が自動コミット（`Idle`）で、`session` が権限を強制するときだけ、最新の確定済みスナップショットを
    /// 1 回開いて返す。それ以外は空を返す（明示 Tx の読み取り元の選択は変えない。権限を強制しない
    /// セッションは判定の時点が無いので読み取り Tx を握らない）。
    /// - エラー: 開けなければ、他の拡張クエリの判定と同じく Tx 対応の scrub を通して返す
    pub fn open_autocommit_read_point(
        &self,
        session: &SessionState,
        txn: &SessionTransaction<'_>,
    ) -> Result<AutocommitReadPoint, SqlSurfaceError> {
        if txn.status() != TransactionStatus::Idle || !session.object_privileges_enforced() {
            return Ok(AutocommitReadPoint::empty());
        }
        match self.begin_read_txn() {
            Ok(snap) => Ok(AutocommitReadPoint { snap: Some(snap) }),
            Err(e) => Err(self.scrub_error_in_txn(session, txn, e)),
        }
    }

    /// 読み取り腕が使うスナップショット。文単位で固定されたものがあれば返し、無ければ新しく開く。
    /// 固定は 1 回の呼び出しで取り出す。[`RetainPinScope`] の区間内では取り出さず共有する。
    pub(super) fn statement_read_txn(&self) -> Result<Rc<redb::ReadTransaction>, SqlSurfaceError> {
        let key = self.pin_key();
        let pinned = PINNED.with(|p| {
            let mut slot = p.borrow_mut();
            match slot.as_ref() {
                Some((k, snap)) if *k == key && RETAIN.with(Cell::get) => Some(Rc::clone(snap)),
                Some((k, _)) if *k == key => slot.take().map(|(_, snap)| snap),
                _ => None,
            }
        });
        match pinned {
            Some(snap) => Ok(snap),
            None => self.begin_read_txn().map(Rc::new),
        }
    }

    /// 固定スナップショットを借りて `f` を呼ぶ。固定が無い、または別のコアの固定なら `None`。
    /// `f` の実行中は固定を一時的に外し（`RefCell` の借用を持ち越さない）、終わったら戻す。
    /// `f` から固定を再訪しても panic せず「固定なし」に見える。
    pub(super) fn with_pinned_snapshot<R>(
        &self,
        f: impl FnOnce(&redb::ReadTransaction) -> R,
    ) -> Option<R> {
        let key = self.pin_key();
        let (k, snap) = PINNED.with(|p| {
            let mut slot = p.borrow_mut();
            match slot.as_ref() {
                Some((k, _)) if *k == key => slot.take(),
                _ => None,
            }
        })?;
        let out = f(&snap);
        PINNED.with(|p| {
            let mut slot = p.borrow_mut();
            if slot.is_none() {
                *slot = Some((k, snap));
            }
        });
        Some(out)
    }

    /// 固定スナップショットの持ち主の識別（一時表のコアなど、別の `EngineCore` が取り出さないための比較用）。
    fn pin_key(&self) -> usize {
        std::ptr::from_ref(self) as usize
    }

    /// `parsed` が、固定したスナップショットで読める永続側の読み取り文か。静的な `EXPLAIN`
    /// （JSON の包みを含む）も対象。`USING PLAN` は LLM 呼び出しを跨ぐので、VERBOSE は 2 回読むので対象外。
    /// `EXPLAIN VERBOSE`・`EXPLAIN ANALYZE` は別の `ParsedSql` の variant で、下の `_ => false` で固定しない。
    pub(super) fn pinnable_read(parsed: &super::ParsedSql) -> bool {
        use super::ParsedSql;
        let inner = match parsed {
            ParsedSql::SessionRouted(routed) if routed.is_persistent() => routed.inner(),
            ParsedSql::SessionRouted(_) => return false,
            other => other,
        };
        match inner {
            // VERBOSE は計画の後に追加情報のため最新を読み直す（2 回読む形は固定しない）。
            ParsedSql::ExplainJson(target) => Self::pinnable_read(target),
            ParsedSql::Statement(Statement::Explain(target)) => !matches!(
                target,
                crate::sql::allowlist::ExplainTarget::Search(v) if v.using_plan().is_some()
            ),
            ParsedSql::Statement(Statement::Select(v)) => v.using_plan().is_none(),
            ParsedSql::Statement(
                Statement::Aggregate(_)
                | Statement::Scan(_)
                | Statement::SetOperation(_)
                | Statement::Join(_)
                | Statement::BufferedView(_),
            ) => true,
            _ => false,
        }
    }
}

thread_local! {
    static PINNED: RefCell<Option<(usize, Rc<redb::ReadTransaction>)>> = const { RefCell::new(None) };
    static RETAIN: Cell<bool> = const { Cell::new(false) };
}

/// 同じ読み取り文を 2 回実行しうる区間。固定したスナップショットを取り出さず共有し、
/// 2 回目も認可と同じ時点を読ませる（寿命は [`PinnedReadScope`] のまま）。
pub(super) struct RetainPinScope {
    prev: bool,
}

impl RetainPinScope {
    pub(super) fn enter() -> Self {
        Self {
            prev: RETAIN.with(|r| r.replace(true)),
        }
    }
}

impl Drop for RetainPinScope {
    fn drop(&mut self) {
        RETAIN.with(|r| r.set(self.prev));
    }
}

/// 文の実行区間だけスナップショットを現スレッドへ固定する RAII。固定は最初の読み取り腕が 1 回だけ取り出す。
/// ただし [`RetainPinScope`] の区間（`current_schema` 系を開く読み取り文で `USING PLAN` 以外）では共有する。
/// 残った固定は drop で破棄する。
pub(super) struct PinnedReadScope {
    prev: Option<(usize, Rc<redb::ReadTransaction>)>,
    armed: bool,
}

impl PinnedReadScope {
    /// `point` が開いていて `parsed` が固定できる読み取り文のときだけ張る。張らないときは `point` をその場で破棄する。
    /// 暗黙の write Tx で読むルーチン呼び出しの文も張らない（commit を跨いで握らないため）。
    pub(super) fn enter(
        engine: &EngineCore,
        session: &SessionState,
        parsed: &super::ParsedSql,
        point: AutocommitReadPoint,
    ) -> Self {
        let snap = match point.snap {
            Some(snap)
                if EngineCore::pinnable_read(parsed)
                    && !EngineCore::calls_session_routine(
                        session,
                        Self::unwrap_persistent(parsed),
                    ) =>
            {
                snap
            }
            _ => {
                return Self {
                    prev: None,
                    armed: false,
                }
            }
        };
        Self {
            prev: PINNED.with(|p| p.borrow_mut().replace((engine.pin_key(), Rc::new(snap)))),
            armed: true,
        }
    }
}

impl PinnedReadScope {
    /// 永続側の包み（`SessionRouted`）を剥がした文。
    fn unwrap_persistent(parsed: &super::ParsedSql) -> &super::ParsedSql {
        match parsed {
            super::ParsedSql::SessionRouted(routed) if routed.is_persistent() => routed.inner(),
            other => other,
        }
    }
}

impl Drop for PinnedReadScope {
    fn drop(&mut self) {
        if self.armed {
            let prev = self.prev.take();
            // 取り出されなかった固定分はここで手放す。
            let _unused = PINNED.with(|p| std::mem::replace(&mut *p.borrow_mut(), prev));
        }
    }
}
