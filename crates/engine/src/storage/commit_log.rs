//! 明示トランザクションの書き込み時直列化検査（SQL-38・TASK-333）が使う「commit 記録」。`Storage` が持つ
//! インメモリの有界な記録で、redb へは永続化しない（設計: `docs/design/explicit-transaction.md` 1a-5・1a-7）。
//!
//! - [`CommitLog`] は commit ごとに「書き込んだ表と、表ごとの行の足跡（書き換えた行の前後の
//!   `(tenant_id, visibility)` の組）・DDL フラグ」を世代 `G_c` 順に保持する。追記は
//!   `recovery::commit_boundary::commit_and_finish`（と `storage::bump_generation_and_commit`）が、redb の
//!   commit 成功後・`WriterPermit` 解放前に [`CommitSession::finish`] 経由で行う（1a-5 の順序不変条件:
//!   writer 取得時点の世代までの commit がすべて記録済みになる）。
//! - 保持範囲は「生存中で writer 未取得の明示トランザクション」が [`SnapshotRegistration`] で登録した `G_s` の
//!   最小値より新しい記録だけ（登録が無ければ何も保持しない）。件数と足跡の要素数の両方に上限を持ち、
//!   超えたら最古から捨てて「床」を上げる（1a-7）。
//! - 行の足跡は書き込み点が [`note_row`] などで write トランザクション単位の frame（`GatedWriteTxn` の寿命に
//!   結び付く）へ積む。書き込まれた表は表世代の差分（`catalog::changed_table_generations_in_write_txn`）で
//!   確定するため、frame に足跡が無い書き込み表は commit 前に拒否する（fail-closed。結線漏れは拒否として検出される）。
//! - 照会 [`CommitLog::records_between`]・衝突述語 [`conflicts_with`] は writer 取得時の `40001` 判定が呼ぶ。
//!
//! テナント境界（P0）: 足跡は書き込んだ行の実際の `(tenant_id, visibility)` を持つ。全テナント共通で見える
//! `Public` 行だけはテナントを区別しない 1 要素へ畳み（`PolicyContext::is_visible` は `Public` 行のテナントを
//! 見ないため判定は変わらない）、`Private` 行は畳まない。記録できない書き込みは commit 前に拒否し、不可視の組を
//! 可視扱いで記録しない。エラー・ログへ表名・テナント ID・世代・件数を含めない。数値の上限は実装既定値。

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};

use redb::ReadableDatabase;

use super::{Result, StorageError, Visibility};

pub(crate) mod txn_sequence;

/// 保持する commit 記録の件数上限。
pub(crate) const MAX_COMMIT_RECORDS: usize = 16_384;
/// 保持する全記録の足跡要素数の合計上限。
pub(crate) const MAX_FOOTPRINT_ELEMENTS: usize = 262_144;
/// 1 commit が持てる足跡要素数の上限。超える commit は redb の commit 前に拒否する。
/// RLS 下の書き込みは所有者の行に限られるため、通常の 1 commit が持つのは表ごとに
/// 「自テナントの Private」と「Public」の 2 要素までで、この上限は複数テナントにまたがる
/// 管理系経路のためのもの（通常の負荷では到達しない）。
pub(crate) const MAX_FOOTPRINT_ELEMENTS_PER_COMMIT: usize = 1024;

/// 上限の組。本番は定数、テストは小さい値を注入できる。
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    pub(crate) max_records: usize,
    pub(crate) max_elements: usize,
    pub(crate) max_per_commit: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_records: MAX_COMMIT_RECORDS,
            max_elements: MAX_FOOTPRINT_ELEMENTS,
            max_per_commit: MAX_FOOTPRINT_ELEMENTS_PER_COMMIT,
        }
    }
}

/// 1 つの表についての足跡。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TableFootprint {
    /// 全セッションから可視な種別（`Public`）の行を書き換えたか。テナントは区別しない。
    pub(crate) public: bool,
    /// `Private` 行を書き換えたテナントの集合（畳まない）。
    pub(crate) private_tenants: BTreeSet<Box<str>>,
    /// matview の文脈の実体を書き換えたテナントの集合（畳まない）。そのテナントの読み手には、許可する可視性に
    /// 関わらず可視（Public だけを許す文脈の読み手にも伝える）。他テナントの読み手には不可視。
    pub(crate) context_tenants: BTreeSet<Box<str>>,
    /// 表のスキーマやカタログを変えたか。
    pub(crate) ddl: bool,
}

impl TableFootprint {
    /// 上限判定に使う要素数（表自身を 1 と数える）。
    fn elements(&self) -> usize {
        1usize
            .saturating_add(usize::from(self.public))
            .saturating_add(self.private_tenants.len())
            .saturating_add(self.context_tenants.len())
    }

    /// この足跡が `ctx` のセッションから見て衝突の原因になるか（#2405）。
    /// DDL は常に原因。行の足跡は `PolicyContext::is_visible` を通して可視なものだけを数える
    /// （他テナントの `Private` 行だけを書いた commit は原因にならず、`40001` の有無から
    /// 不可視の行の存在を推測できない。可視性の判定ロジックをここで二重に書かない）。
    fn visible_to(&self, ctx: &crate::policy::PolicyContext) -> bool {
        self.ddl
            || (self.public && ctx.is_visible(ctx.tenant_id(), Visibility::Public))
            || self
                .private_tenants
                .iter()
                .any(|t| ctx.is_visible(t, Visibility::Private))
            || self
                .context_tenants
                .iter()
                .any(|t| t.as_bytes() == ctx.tenant_id().as_bytes())
    }

    /// 行の足跡が 1 つも無く DDL でもないか（0 行更新で表だけを触った場合）。
    fn is_empty(&self) -> bool {
        !self.public
            && self.private_tenants.is_empty()
            && self.context_tenants.is_empty()
            && !self.ddl
    }
}

/// 1 commit 分の記録。`generation` は commit が書き込んだ世代 `G_c`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommitRecord {
    pub(crate) generation: u64,
    /// 書き込んだ表（小文字化した名前）と足跡。
    pub(crate) tables: Vec<(Box<str>, TableFootprint)>,
}

impl CommitRecord {
    fn elements(&self) -> usize {
        self.tables
            .iter()
            .fold(0usize, |acc, (_, fp)| acc.saturating_add(fp.elements()))
    }
}

/// 記録から判定できない（床より古い・記録の欠け・mutex の汚染）ことを表す。
/// 呼び出し側（`ensure_writer_with`・#2405）は衝突として扱う（fail-closed）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Unverifiable;

/// 読み取り集合と、`G_s` より後の commit 記録が衝突するか（SQL-38・Issue #2405）。
/// `SessionTransaction::ensure_writer_with` が permit 保持中に呼ぶ純関数。読み取り集合に
/// 含まれる表（ワイルドカードは全表）への書き込みで、`ctx` から可視な足跡または DDL を
/// 持つ記録が 1 つでもあれば真。
pub(crate) fn conflicts_with(
    read_set: &crate::sql::read_set::ReadSet,
    records: &[CommitRecord],
    ctx: &crate::policy::PolicyContext,
) -> bool {
    records.iter().any(|r| {
        r.tables
            .iter()
            .any(|(table, fp)| read_set.contains(table) && fp.visible_to(ctx))
    })
}

#[derive(Default)]
struct State {
    next_id: u64,
    /// 登録ハンドル ID → `G_s`。
    registrations: HashMap<u64, u64>,
    records: VecDeque<CommitRecord>,
    elements: usize,
    /// 捨てた記録の最大世代。`G_s` がこれより古い登録は判定できない。
    floor: u64,
    /// 最後に記録した（または欠けとして扱った）commit の世代。
    last_generation: u64,
    /// mutex の汚染を検知したか。
    tainted: bool,
    /// 「記録を計算しない」と決めて commit 中の writer の数。0 でない間は登録を待たせる
    /// （[`CommitLog::claim_skip_recording`]）。
    unrecorded_inflight: usize,
}

/// `Storage` ごとの commit 記録と、生存中スナップショットの登録簿。
pub(crate) struct CommitLog {
    /// commit できなかった索引作りの覚え（`Storage` ごと。Issue #4669）。
    index_builds: Arc<crate::index_build::Remembered>,
    state: Mutex<State>,
    /// `unrecorded_inflight` が 0 になるのを待つ登録側の待機点。
    unrecorded_done: Condvar,
    limits: Limits,
    /// `Storage::open` の最後で立てる。open 中の移行 commit は記録対象外。
    armed: AtomicBool,
    /// 登録の数（ロック無しで記録要否を判定するための写し。更新はロック下）。
    live: AtomicUsize,
}

impl CommitLog {
    pub(crate) fn new() -> Self {
        Self::with_limits(Limits::default())
    }

    /// 索引作りの覚えと、分けて作る GIN の登録の受け渡し（Issue #4669）。
    pub(crate) fn index_builds(&self) -> &Arc<crate::index_build::Remembered> {
        &self.index_builds
    }

    pub(crate) fn with_limits(limits: Limits) -> Self {
        Self {
            index_builds: Default::default(),
            state: Mutex::new(State::default()),
            unrecorded_done: Condvar::new(),
            limits,
            armed: AtomicBool::new(false),
            live: AtomicUsize::new(0),
        }
    }

    /// ロックを取る。汚染されていても中身を回収し、`tainted` を立てる（post-commit 区間や
    /// Drop から呼ぶため panic させない）。
    fn lock(&self) -> MutexGuard<'_, State> {
        match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                let mut g = poisoned.into_inner();
                g.tainted = true;
                g
            }
        }
    }

    /// 記録を始める。`current_generation` は open 時点の確定世代。
    pub(crate) fn arm(&self, current_generation: u64) {
        let mut st = self.lock();
        st.last_generation = current_generation;
        st.floor = st.floor.max(current_generation);
        drop(st);
        self.armed.store(true, Ordering::SeqCst);
    }

    /// 記録を始めているか（`Storage::open` の最後で arm 済みか）。write トランザクションの開始時に
    /// 開始時点の確定状態（`base`）を開くかの判定に使う。登録の有無によらず開くのは、write
    /// トランザクションの開始後に登録が現れても、その commit の記録を取れるようにするため
    /// （取れない窓を「開始から commit まで」ではなく「準備段階から追記まで」へ縮める）。
    pub(crate) fn is_armed(&self) -> bool {
        self.armed.load(Ordering::SeqCst)
    }

    /// 今この commit の記録を計算する必要があるか。登録が無ければ不要。
    /// テストビルドでは、全既存テストが結線漏れ検査を通るよう常に計算する。
    #[cfg(test)]
    pub(crate) fn should_record(&self) -> bool {
        if !self.armed.load(Ordering::SeqCst) {
            return false;
        }
        cfg!(test) || self.live.load(Ordering::SeqCst) > 0
    }

    /// commit の準備段階で「この commit の記録を計算しない」と決められるか。
    /// 返り値は `(計算を省く, 解除が要る)`。登録が無いことの確認と、後から来る登録を待たせる印の
    /// 設置を同じ mutex の下で行うため、確認後に登録が現れて記録が欠ける窓は残らない。
    /// 解除が要るときは呼び出し側が [`Self::release_skip_recording`] を必ず呼ぶ。
    pub(crate) fn claim_skip_recording(&self) -> (bool, bool) {
        if !self.armed.load(Ordering::SeqCst) {
            return (true, false);
        }
        if cfg!(test) {
            return (false, false);
        }
        let mut st = self.lock();
        if st.registrations.is_empty() {
            st.unrecorded_inflight = st.unrecorded_inflight.saturating_add(1);
            (true, true)
        } else {
            (false, false)
        }
    }

    /// [`Self::claim_skip_recording`] で設置した印を外し、待たされた登録を起こす。
    pub(crate) fn release_skip_recording(&self) {
        let mut st = self.lock();
        st.unrecorded_inflight = st.unrecorded_inflight.saturating_sub(1);
        drop(st);
        self.unrecorded_done.notify_all();
    }

    pub(crate) fn limits(&self) -> Limits {
        self.limits
    }

    /// 確定済み読み取りスナップショットを開いて登録する（1a-7 の登録順序）。
    /// ロックを取り、保持したまま `ReadTransaction` を開いて `G_s` を読み、登録してから
    /// ロックを放す。刈り込みも同じロックの下で行うため、取得と登録の間に `G_s` より
    /// 新しい記録が刈り込まれることはない。
    pub(crate) fn open_registered_snapshot(
        self: &Arc<Self>,
        db: &redb::Database,
    ) -> Result<(redb::ReadTransaction, SnapshotRegistration)> {
        let mut st = self.lock();
        // 記録を計算しないと決めた commit が redb へ書き終えるまで登録を待たせる。待たないと、
        // 他テナントの commit がその後に追記する「記録なし」の床上げで、この登録の `40001` 判定が
        // 不能（衝突扱い）になり、不可視な commit の時点が `40001` から観測できてしまう。
        // 待機中は mutex を手放す。解除は `CommitSession` の Drop（成功・失敗・panic を問わない）。
        while st.unrecorded_inflight > 0 {
            st = match self.unrecorded_done.wait(st) {
                Ok(g) => g,
                Err(poisoned) => {
                    let mut g = poisoned.into_inner();
                    g.tainted = true;
                    g
                }
            };
        }
        let read_txn = db.begin_read()?;
        let g_s = super::current_generation_in_txn(&read_txn)?;
        let id = st.next_id;
        st.next_id = st.next_id.saturating_add(1);
        st.registrations.insert(id, g_s);
        self.live.store(st.registrations.len(), Ordering::SeqCst);
        drop(st);
        Ok((
            read_txn,
            SnapshotRegistration {
                log: Arc::clone(self),
                id,
                g_s,
            },
        ))
    }

    fn unregister(&self, id: u64) {
        let mut st = self.lock();
        st.registrations.remove(&id);
        self.live.store(st.registrations.len(), Ordering::SeqCst);
        self.prune_locked(&mut st);
    }

    /// 刈り込みの規則（1 本）。捨てた記録の最大世代を必ず床へ反映する。
    fn prune_locked(&self, st: &mut State) {
        if st.registrations.is_empty() {
            st.records.clear();
            st.elements = 0;
            return;
        }
        let min_gs = st.registrations.values().copied().min().unwrap_or(0);
        while st.records.front().is_some_and(|r| r.generation <= min_gs) {
            Self::pop_front_locked(st);
        }
        while st.records.len() > self.limits.max_records || st.elements > self.limits.max_elements {
            if st.records.is_empty() {
                break;
            }
            Self::pop_front_locked(st);
        }
    }

    fn pop_front_locked(st: &mut State) {
        if let Some(r) = st.records.pop_front() {
            st.elements = st.elements.saturating_sub(r.elements());
            st.floor = st.floor.max(r.generation);
        }
    }

    /// commit 成功後・permit 解放前に呼ぶ追記（panic・失敗させない）。
    ///
    /// `record` が `None` は「この commit の記録を計算しなかった」。計算しなかった commit の
    /// 後に登録が存在するなら、その記録は無いので床を `g_c` まで上げる（fail-closed）。
    pub(crate) fn finish_commit(&self, g_c: u64, record: Option<CommitRecord>) {
        if !self.armed.load(Ordering::SeqCst) {
            return;
        }
        let mut st = self.lock();
        if g_c != st.last_generation.saturating_add(1) {
            // 世代の欠け（記録を経ない commit があった）。それ以前は判定できない。
            st.floor = st.floor.max(g_c.saturating_sub(1));
        }
        st.last_generation = g_c;
        if st.registrations.is_empty() {
            st.records.clear();
            st.elements = 0;
            return;
        }
        match record {
            Some(mut r) => {
                r.generation = g_c;
                if !r.tables.is_empty() {
                    st.elements = st.elements.saturating_add(r.elements());
                    st.records.push_back(r);
                }
            }
            None => st.floor = st.floor.max(g_c),
        }
        self.prune_locked(&mut st);
    }

    /// `g_s < G_c <= g_now` の記録を返す。床より古い・記録の欠け・汚染のときは
    /// [`Unverifiable`]（`ensure_writer_with` が衝突として扱う。#2405）。
    pub(crate) fn records_between(
        &self,
        g_s: u64,
        g_now: u64,
    ) -> std::result::Result<Vec<CommitRecord>, Unverifiable> {
        let st = self.lock();
        if st.tainted || g_s < st.floor || st.last_generation < g_now {
            return Err(Unverifiable);
        }
        Ok(st
            .records
            .iter()
            .filter(|r| r.generation > g_s && r.generation <= g_now)
            .cloned()
            .collect())
    }

    #[cfg(test)]
    pub(crate) fn snapshot_stats(&self) -> (usize, usize, u64) {
        let st = self.lock();
        (st.records.len(), st.elements, st.floor)
    }

    #[cfg(test)]
    pub(crate) fn last_generation(&self) -> u64 {
        self.lock().last_generation
    }

    #[cfg(test)]
    pub(crate) fn poison_for_test(self: &Arc<Self>) {
        let log = Arc::clone(self);
        let _ = std::thread::spawn(move || {
            let _g = log.state.lock().unwrap();
            panic!("poison");
        })
        .join();
    }
}

/// 生存中の明示トランザクションの `G_s` の登録（RAII。Drop で外して刈り込む）。
pub(crate) struct SnapshotRegistration {
    log: Arc<CommitLog>,
    id: u64,
    g_s: u64,
}

impl SnapshotRegistration {
    /// 登録時に読んだ読み取りスナップショットの世代 `G_s`。
    pub(crate) fn snapshot_generation(&self) -> u64 {
        self.g_s
    }
}

impl Drop for SnapshotRegistration {
    fn drop(&mut self) {
        self.log.unregister(self.id);
    }
}

// ---------------------------------------------------------------------------
// 書き込みトランザクション単位の frame（行の足跡の収集）
// ---------------------------------------------------------------------------

/// 足跡へ「新しく立った」ものの取り消しの記録（Issue #3625・#3709）。`ROLLBACK TO` が水位より後の分を逆順に
/// 取り消して足跡を savepoint 時点へ戻すための仕訳。要素数を増やすもの（表・Public・Private）と DDL 印だけを積む。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Undo {
    /// 表の要素の新規作成（要素 +1）。
    Table(Box<str>),
    /// 表の Public 行の足跡が false から true に変わった（要素 +1）。
    Public(Box<str>),
    /// 表の Private 行の足跡にテナントが加わった（要素 +1）。
    Private(Box<str>, Box<str>),
    /// 表の文脈の実体の足跡にテナントが加わった（要素 +1）。
    Context(Box<str>, Box<str>),
    /// DDL 印が false から true に変わった（要素数は変えない）。
    Ddl(Box<str>),
}

/// `SAVEPOINT` が控える足跡の水位（Issue #3709）。`WriteMarks` が持ち、[`rollback_footprint_to`] が戻す。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FootprintMark {
    /// 取り消しの記録の長さ。
    len: usize,
    /// savepoint の時点で 1 commit の上限を超えていたか（戻しても下ろさない）。
    overflowed: bool,
    /// 作りかけの GIN を無効へ戻した控えの長さ。
    restarted: usize,
}

#[derive(Default)]
struct FrameState {
    tables: HashMap<Box<str>, TableFootprint>,
    /// 新しく立った足跡・DDL 印の取り消しの記録（`ROLLBACK TO` が水位まで逆順に取り消す。Issue #3625・#3709）。
    /// 長さは要素数＋DDL 印の数以下で、上限超過の後は積まないため約 2×(上限+1) で止まる。
    undo: Vec<Undo>,
    elements: usize,
    /// 1 commit の上限を超えた。上限超過では積んだ足跡を捨てない（上限内に収まっており、`ROLLBACK TO` が
    /// savepoint 時点へ戻したとき前の足跡が残っている必要があるため。Issue #3709）。
    overflow: bool,
    /// 足跡を取れない書き込み（ヘッダを読めない行など）があった。`ROLLBACK TO` でも戻さない。
    unrecordable: bool,
    /// `ALTER SEQUENCE ... RESTART` した SEQUENCE の Tx 専用カーソル（Issue #3702）。足跡の上限・競合判定とは
    /// 無関係で、`check_overflow` も捨てない。
    restarts: txn_sequence::SequenceRestarts,
    /// `SET CONSTRAINTS` の指定の写し（文単位の FK 検査が読む。権威は `ActiveTxn`。Issue #4242）。
    /// 足跡とは無関係で、`ROLLBACK TO` は `ActiveTxn` 側から押し直す。
    constraint_modes: Option<crate::constraint::ConstraintModes>,
}

pub(crate) struct Frame {
    state: Mutex<FrameState>,
    /// 補助索引を作る判断（Issue #4669）。無効へ戻した控えのほかは `ROLLBACK TO` で戻さないので `state` と分ける。
    index_builds: crate::index_build::TxnBuilds,
    max_per_commit: usize,
}

impl Frame {
    fn lock(&self) -> MutexGuard<'_, FrameState> {
        match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                let mut g = poisoned.into_inner();
                g.unrecordable = true;
                g
            }
        }
    }

    fn entry_mut<'a>(
        st: &'a mut FrameState,
        table: &str,
    ) -> Option<(&'a mut TableFootprint, &'a mut usize, &'a mut Vec<Undo>)> {
        if !st.tables.contains_key(table) {
            st.tables.insert(table.into(), TableFootprint::default());
            st.elements = st.elements.saturating_add(1);
            st.undo.push(Undo::Table(table.into()));
        }
        let FrameState {
            tables,
            elements,
            undo,
            ..
        } = st;
        tables.get_mut(table).map(|t| (t, elements, undo))
    }

    fn touch(&self, table: &str) {
        let table = lower(table);
        let mut st = self.lock();
        if st.overflow {
            return;
        }
        let _ = Self::entry_mut(&mut st, &table);
        self.check_overflow(&mut st);
    }

    fn add_row(&self, table: &str, tenant: &str, visibility: Visibility) {
        let table = lower(table);
        let mut st = self.lock();
        if st.overflow {
            return;
        }
        if let Some((fp, elements, undo)) = Self::entry_mut(&mut st, &table) {
            match visibility {
                Visibility::Public => {
                    if !fp.public {
                        fp.public = true;
                        *elements = elements.saturating_add(1);
                        undo.push(Undo::Public(table.as_ref().into()));
                    }
                }
                Visibility::Private => {
                    if !fp.private_tenants.contains(tenant) {
                        fp.private_tenants.insert(tenant.into());
                        *elements = elements.saturating_add(1);
                        undo.push(Undo::Private(table.as_ref().into(), tenant.into()));
                    }
                }
            }
        }
        self.check_overflow(&mut st);
    }

    /// matview の文脈の実体の書き換えを足跡へ積む（そのテナントの読み手にだけ可視。可視性の許可に依らない）。
    fn add_context_entity(&self, table: &str, tenant: &str) {
        let table = lower(table);
        let mut st = self.lock();
        if st.overflow {
            return;
        }
        if let Some((fp, elements, undo)) = Self::entry_mut(&mut st, &table) {
            if !fp.context_tenants.contains(tenant) {
                fp.context_tenants.insert(tenant.into());
                *elements = elements.saturating_add(1);
                undo.push(Undo::Context(table.as_ref().into(), tenant.into()));
            }
        }
        self.check_overflow(&mut st);
    }

    fn add_ddl(&self, table: &str) {
        let table = lower(table);
        let mut st = self.lock();
        if st.overflow {
            return;
        }
        if let Some((fp, _, undo)) = Self::entry_mut(&mut st, &table) {
            if !fp.ddl {
                fp.ddl = true;
                undo.push(Undo::Ddl(table.as_ref().into()));
            }
        }
        self.check_overflow(&mut st);
    }

    /// 現在の足跡の水位（取り消しの記録の長さと、上限超過済みか）。
    fn footprint_mark(&self) -> FootprintMark {
        let restarted = self.index_builds.restart_mark();
        let st = self.lock();
        FootprintMark {
            len: st.undo.len(),
            overflowed: st.overflow,
            restarted,
        }
    }

    /// `mark` より後に足した足跡（表・Public・Private の要素と DDL 印）を逆順にすべて取り消し、足跡を
    /// savepoint 時点へ戻す（Issue #3709）。取り消した書き込みは redb の復元で確定しないため、足跡から外しても
    /// 並行 Tx の偽陰性は生まない。上限超過は savepoint 時点で超過していなければ下ろす。`unrecordable` は戻さない。
    fn rollback_footprint_to(&self, mark: FootprintMark) {
        self.index_builds.rollback_restarts_to(mark.restarted);
        let mut st = self.lock();
        while st.undo.len() > mark.len {
            let Some(entry) = st.undo.pop() else { break };
            match entry {
                Undo::Ddl(name) => {
                    if let Some(fp) = st.tables.get_mut(&name) {
                        fp.ddl = false;
                    }
                }
                Undo::Public(name) => {
                    if let Some(fp) = st.tables.get_mut(&name) {
                        fp.public = false;
                    }
                    st.elements = st.elements.saturating_sub(1);
                }
                Undo::Private(name, tenant) => {
                    if let Some(fp) = st.tables.get_mut(&name) {
                        fp.private_tenants.remove(&tenant);
                    }
                    st.elements = st.elements.saturating_sub(1);
                }
                Undo::Context(name, tenant) => {
                    if let Some(fp) = st.tables.get_mut(&name) {
                        fp.context_tenants.remove(&tenant);
                    }
                    st.elements = st.elements.saturating_sub(1);
                }
                Undo::Table(name) => {
                    st.tables.remove(&name);
                    st.elements = st.elements.saturating_sub(1);
                }
            }
        }
        // 下ろすのは「savepoint 時点で超過しておらず、戻した後の要素数が上限内」のときだけ（fail-closed）。
        st.overflow = st.overflow && (mark.overflowed || st.elements > self.max_per_commit);
    }

    fn mark_unrecordable(&self) {
        self.lock().unrecordable = true;
    }

    /// 上限を超えたら印を立て、以降は積まない。積んだ足跡は捨てない（上限内に収まっており、メモリの上限は
    /// 変わらない。`ROLLBACK TO` が戻すため。commit は `overflow` を先に見て拒否する）。
    fn check_overflow(&self, st: &mut FrameState) {
        if st.elements > self.max_per_commit {
            st.overflow = true;
        }
    }
}

/// 表名の比較は ASCII の大文字小文字を区別しない（書き込み点の綴りの揺れで結線漏れ扱いに
/// ならないようにする）。
fn lower(name: &str) -> std::borrow::Cow<'_, str> {
    if name.bytes().any(|b| b.is_ascii_uppercase()) {
        std::borrow::Cow::Owned(name.to_ascii_lowercase())
    } else {
        std::borrow::Cow::Borrowed(name)
    }
}

/// 進行中の write トランザクション（`Box` 内のアドレスをキーにする）→ frame。
/// 書き込み点は `&redb::WriteTransaction` しか持たないため、アドレスで frame を引く。
/// キーは `usize` として使うだけで逆参照しない。プロセス共有にするのは、明示トランザクションの
/// writer が文ごとに別スレッドから使われても frame を見失わないため。
static FRAMES: LazyLock<Mutex<HashMap<usize, Arc<Frame>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn frames_lock() -> MutexGuard<'static, HashMap<usize, Arc<Frame>>> {
    FRAMES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// frame の登録の RAII。Drop で登録簿から外す。
pub(crate) struct FootprintHandle {
    frame: Arc<Frame>,
    addr: usize,
}

impl Drop for FootprintHandle {
    fn drop(&mut self) {
        // 登録解除は自分の frame と同一のときだけ行う。Box の解放後に別の write トランザクションが
        // 同じアドレスを再利用して登録している場合、その新しい登録を消してはならない。
        let mut frames = frames_lock();
        if frames
            .get(&self.addr)
            .is_some_and(|f| Arc::ptr_eq(f, &self.frame))
        {
            frames.remove(&self.addr);
        }
    }
}

impl FootprintHandle {
    /// `write_txn`（`Box` に入れて寿命中アドレスが動かないもの）の frame を登録する。
    pub(crate) fn register(write_txn: &redb::WriteTransaction, max_per_commit: usize) -> Self {
        let addr = addr_of(write_txn);
        let frame = Arc::new(Frame {
            state: Mutex::new(FrameState::default()),
            index_builds: Default::default(),
            max_per_commit,
        });
        frames_lock().insert(addr, Arc::clone(&frame));
        Self { frame, addr }
    }
}

fn addr_of(write_txn: &redb::WriteTransaction) -> usize {
    std::ptr::from_ref(write_txn) as usize
}

fn frame_for(write_txn: &redb::WriteTransaction) -> Option<Arc<Frame>> {
    frames_lock().get(&addr_of(write_txn)).cloned()
}

/// `write_txn` の索引作りの記録に `f` を適用する。対象外（一時表用の `Storage`）なら `None`。
pub(crate) fn with_index_builds<T>(
    write_txn: &redb::WriteTransaction,
    f: impl FnOnce(&crate::index_build::TxnBuilds) -> T,
) -> Option<T> {
    frame_for(write_txn).map(|frame| f(&frame.index_builds))
}

/// commit 記録の対象の write トランザクションか（一時表用の `Storage` は対象外）。
pub(crate) fn is_recorded(write_txn: &redb::WriteTransaction) -> bool {
    frame_for(write_txn).is_some()
}

/// 行を 1 件書き換える（挿入・更新の前後・削除）ことを足跡へ積む。frame が無い write
/// トランザクション（一時表・テスト fixture）では何もしない。
pub(crate) fn note_row(
    write_txn: &redb::WriteTransaction,
    table: &str,
    tenant: &str,
    visibility: Visibility,
) {
    if let Some(frame) = frame_for(write_txn) {
        frame.add_row(table, tenant, visibility);
    }
}

/// matview の文脈の実体（テナント `tenant` の文脈の分）を書き換えることを足跡へ積む。`note_row` と違い、
/// 文脈が Private を許さない（Public だけの）場合も、同じテナントの読み手には競合が伝わる。他テナントには不可視。
pub(crate) fn note_context_entity(write_txn: &redb::WriteTransaction, table: &str, tenant: &str) {
    if let Some(frame) = frame_for(write_txn) {
        frame.add_context_entity(table, tenant);
    }
}

/// 行バイト列のヘッダから `(tenant_id, visibility)` を読んで足跡へ積む。ヘッダを読めない
/// ときは足跡を取れない書き込みとして記録し、commit 前に拒否させる（fail-closed）。
pub(crate) fn note_row_bytes(write_txn: &redb::WriteTransaction, table: &str, row_bytes: &[u8]) {
    let Some(frame) = frame_for(write_txn) else {
        return;
    };
    match super::decode_row_tenant_and_visibility(row_bytes) {
        Ok((tenant, visibility)) => frame.add_row(table, tenant, visibility),
        Err(_) => frame.mark_unrecordable(),
    }
}

/// 表の行を書き換えうる文が実行されたが、書き換えた行が 0 件でも commit が表世代を進める経路
/// （0 行更新など）のために、足跡が空のまま表を記録する。
pub(crate) fn note_table(write_txn: &redb::WriteTransaction, table: &str) {
    if let Some(frame) = frame_for(write_txn) {
        frame.touch(table);
    }
}

/// 表のスキーマやカタログを変える書き込み（DDL）を記録する。
pub(crate) fn note_ddl(write_txn: &redb::WriteTransaction, table: &str) {
    if let Some(frame) = frame_for(write_txn) {
        frame.add_ddl(table);
    }
}

/// `write_txn` の足跡に DDL として積まれた表名（小文字化済み・昇順）。frame が無ければ `None`
/// （テスト専用。中断した文が `note_ddl` を残していないこと、残す文では残っていることの観測に使う。
/// Issue #3552）。
#[cfg(test)]
pub(crate) fn ddl_tables_for_test(write_txn: &redb::WriteTransaction) -> Option<Vec<String>> {
    let frame = frame_for(write_txn)?;
    let st = frame.lock();
    let mut tables: Vec<String> = st
        .tables
        .iter()
        .filter(|(_, fp)| fp.ddl)
        .map(|(name, _)| name.to_string())
        .collect();
    tables.sort();
    Some(tables)
}

/// 現在の足跡の水位。frame が無い write トランザクションでは default（`SAVEPOINT` が `WriteMarks` へ控え、
/// [`rollback_footprint_to`] が戻す。Issue #3625・#3709）。
pub(crate) fn footprint_mark(write_txn: &redb::WriteTransaction) -> FootprintMark {
    frame_for(write_txn).map_or_else(FootprintMark::default, |f| f.footprint_mark())
}

/// `ROLLBACK TO` が呼ぶ。`mark` より後に足した足跡・DDL 印・上限超過を取り消し、取り消した書き込みを
/// `CommitSession::prepare` の記録（他の Tx の競合判定）へ載せない。savepoint より前の足跡は残す。
pub(crate) fn rollback_footprint_to(write_txn: &redb::WriteTransaction, mark: FootprintMark) {
    if let Some(frame) = frame_for(write_txn) {
        frame.rollback_footprint_to(mark);
    }
}

// ---------------------------------------------------------------------------
// RESTART した SEQUENCE の Tx 専用カーソル（Issue #3702）
// ---------------------------------------------------------------------------
//
// 足跡とは別の用途で同じ frame（write txn 単位・`GatedWriteTxn` の寿命）を借りる。採番の本体
// （`catalog::sequence`）はすべて `&redb::WriteTransaction` を受け取るため、frame なら引数を足さずに全入口へ効き、
// ROLLBACK・失敗・期限切れ・接続断では frame ごと消える。frame が無い write txn（一時ストレージ・テスト fixture）では
// RESTART を記録できず、呼び出し元が固定文言で拒否する（fail-closed）。

/// `SET CONSTRAINTS` の指定の写しを置く（frame が無い write txn では何もしない＝宣言どおりの検査になる）。
pub(crate) fn set_constraint_modes(
    write_txn: &redb::WriteTransaction,
    modes: &crate::constraint::ConstraintModes,
) {
    if let Some(frame) = frame_for(write_txn) {
        frame.lock().constraint_modes = Some(modes.clone());
    }
}

/// 写しがあれば `f` を適用する。frame・写しが無ければ `None`（呼び出し元は宣言どおりに倒す）。
pub(crate) fn with_constraint_modes<R>(
    write_txn: &redb::WriteTransaction,
    f: impl FnOnce(&crate::constraint::ConstraintModes) -> R,
) -> Option<R> {
    let frame = frame_for(write_txn)?;
    let st = frame.lock();
    st.constraint_modes.as_ref().map(f)
}

/// 進行中の write txn が Tx 専用カーソルを持てるか（frame があるか）。
pub(crate) fn sequence_restarts_available(write_txn: &redb::WriteTransaction) -> bool {
    frame_for(write_txn).is_some()
}

/// `sequence_id` の RESTART を記録する（新しい時代を開く）。frame が無ければ `false`。
pub(crate) fn begin_sequence_restart(write_txn: &redb::WriteTransaction, sequence_id: u64) -> bool {
    let Some(frame) = frame_for(write_txn) else {
        return false;
    };
    frame.lock().restarts.begin_epoch(sequence_id);
    true
}

/// RESTART の水位（`SAVEPOINT` が控える）。frame が無ければ 0。
pub(crate) fn sequence_restart_mark(write_txn: &redb::WriteTransaction) -> usize {
    frame_for(write_txn).map_or(0, |f| f.lock().restarts.mark())
}

/// `ROLLBACK TO` が呼ぶ。`mark` より後の RESTART を取り消す（残った時代のカーソルは戻さない）。
pub(crate) fn rollback_sequence_restarts_to(write_txn: &redb::WriteTransaction, mark: usize) {
    if let Some(frame) = frame_for(write_txn) {
        frame.lock().restarts.rollback_to(mark);
    }
}

/// `(tenant, sequence_id)` の Tx カーソルの状態。frame が無ければ RESTART していない扱い。
pub(crate) fn sequence_txn_cursor(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    sequence_id: u64,
) -> txn_sequence::TxnCursor {
    match frame_for(write_txn) {
        Some(f) => f.lock().restarts.lookup(tenant, sequence_id),
        None => txn_sequence::TxnCursor::NotRestarted,
    }
}

/// RESTART 済みの ID のカーソルを書く。RESTART していなければ `Ok(false)`。
pub(crate) fn set_sequence_txn_cursor(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    sequence_id: u64,
    value: txn_sequence::CursorValue,
) -> std::result::Result<bool, txn_sequence::TooManyCursors> {
    match frame_for(write_txn) {
        Some(f) => f.lock().restarts.set(tenant, sequence_id, value),
        None => Ok(false),
    }
}

/// COMMIT 前の書き戻し対象（現在の時代のカーソル）と、COMMIT 成功後に採番器のメモリを捨てる ID の一覧。
pub(crate) fn sequence_restart_commit_plan(
    write_txn: &redb::WriteTransaction,
) -> (Vec<(String, u64, txn_sequence::CursorValue)>, Vec<u64>) {
    match frame_for(write_txn) {
        Some(f) => {
            let st = f.lock();
            (st.restarts.current_cursors(), st.restarts.restarted_ids())
        }
        None => (Vec::new(), Vec::new()),
    }
}

// ---------------------------------------------------------------------------
// commit 境界との結線
// ---------------------------------------------------------------------------

/// `GatedWriteTxn` が持つ記録の付帯物を commit 境界へ運ぶ束。
pub(crate) struct CommitSession {
    log: Arc<CommitLog>,
    handle: FootprintHandle,
    /// write トランザクション開始時点の確定状態（記録が要る場合だけ開く）。
    base: Option<redb::ReadTransaction>,
    /// `claim_skip_recording` の印を持っているか（Drop で外す）。
    holds_skip: AtomicBool,
}

impl Drop for CommitSession {
    fn drop(&mut self) {
        if self.holds_skip.swap(false, Ordering::SeqCst) {
            self.log.release_skip_recording();
        }
    }
}

impl CommitSession {
    /// 索引作りの記録（commit の成否を伝える。Issue #4669）。
    pub(crate) fn index_builds(&self) -> &crate::index_build::TxnBuilds {
        &self.handle.frame.index_builds
    }

    pub(crate) fn new(
        log: Arc<CommitLog>,
        handle: FootprintHandle,
        base: Option<redb::ReadTransaction>,
    ) -> Self {
        handle
            .frame
            .index_builds
            .attach(Arc::clone(&log.index_builds));
        Self {
            log,
            handle,
            base,
            holds_skip: AtomicBool::new(false),
        }
    }

    /// commit 前の検査と記録の組み立て（`prepare_generation_bump` の後に呼ぶ）。
    /// `Err` は commit 前の拒否で、durable な書き込みは発生していない。
    /// `Ok(None)` は記録を計算しなかった（開始時に記録が要らなかった）こと。
    pub(crate) fn prepare(
        &self,
        write_txn: &redb::WriteTransaction,
    ) -> Result<Option<CommitRecord>> {
        let Some(base) = self.base.as_ref() else {
            return Ok(None);
        };
        // 登録が無いなら表世代の差分（表数に比例）も取らず記録も計算しない。省く判断の間は印を
        // 立て、後から来る登録を commit 完了まで待たせる（取りこぼしによる偽の `40001` を防ぐ）。
        let (skip, held) = self.log.claim_skip_recording();
        if held {
            self.holds_skip.store(true, Ordering::SeqCst);
        }
        if skip {
            return Ok(None);
        }
        let written = crate::catalog::changed_table_generations_in_write_txn(write_txn, base)
            .map_err(|_| StorageError::CommitFootprintUnrecordable)?;
        let st = self.handle.frame.lock();
        if st.overflow || st.unrecordable {
            return Err(StorageError::CommitFootprintUnrecordable);
        }
        let mut tables = Vec::with_capacity(written.len().min(self.log.limits.max_per_commit));
        for name in &written {
            let key = lower(name);
            // 足跡も DDL フラグも積まれていない書き込み表は結線漏れ。取りこぼすより拒否する。
            let Some(fp) = st.tables.get(key.as_ref()) else {
                return Err(StorageError::CommitFootprintUnrecordable);
            };
            if fp.is_empty() {
                continue;
            }
            tables.push((Box::<str>::from(key.as_ref()), fp.clone()));
        }
        // 表世代を持たない関係（ビュー定義の変更）は `written` に現れない。DDL として記録された
        // frame の要素は、写し漏れて偽陰性にならないようここで追加する。
        let mut extra: Vec<&Box<str>> = st
            .tables
            .iter()
            .filter(|(name, fp)| {
                fp.ddl
                    && !tables
                        .iter()
                        .any(|(recorded, _)| recorded.as_ref() == name.as_ref())
            })
            .map(|(name, _)| name)
            .collect();
        extra.sort();
        for name in extra {
            if let Some(fp) = st.tables.get(name.as_ref()) {
                tables.push((name.clone(), fp.clone()));
            }
        }
        Ok(Some(CommitRecord {
            generation: 0,
            tables,
        }))
    }

    /// commit 成功後・permit 解放前の追記。
    pub(crate) fn finish(&self, g_c: u64, record: Option<CommitRecord>) {
        self.log.finish_commit(g_c, record);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(g: u64, tenant: &str) -> CommitRecord {
        let mut fp = TableFootprint::default();
        fp.private_tenants.insert(tenant.into());
        CommitRecord {
            generation: g,
            tables: vec![("t".into(), fp)],
        }
    }

    /// テスト用: DB を開かずに `G_s` を直接登録する。
    fn register(log: &Arc<CommitLog>, g_s: u64) -> SnapshotRegistration {
        let mut st = log.lock();
        let id = st.next_id;
        st.next_id += 1;
        st.registrations.insert(id, g_s);
        log.live.store(st.registrations.len(), Ordering::SeqCst);
        drop(st);
        SnapshotRegistration {
            log: Arc::clone(log),
            id,
            g_s,
        }
    }

    fn frame() -> Frame {
        Frame {
            index_builds: Default::default(),
            state: Mutex::new(FrameState::default()),
            max_per_commit: 1000,
        }
    }

    fn frame_with_limit(max_per_commit: usize) -> Frame {
        Frame {
            state: Mutex::new(FrameState::default()),
            index_builds: Default::default(),
            max_per_commit,
        }
    }

    /// 足跡の観測用の写し（表名 → (public, private_tenants, ddl)）と要素数。
    type FootprintView = Vec<(String, bool, Vec<String>, bool)>;

    fn snapshot(f: &Frame) -> (FootprintView, usize) {
        let st = f.lock();
        let mut v: Vec<_> = st
            .tables
            .iter()
            .map(|(n, fp)| {
                (
                    n.to_string(),
                    fp.public,
                    fp.private_tenants.iter().map(|t| t.to_string()).collect(),
                    fp.ddl,
                )
            })
            .collect();
        v.sort();
        (v, st.elements)
    }

    /// Issue #3625・#3709: 足跡の水位への戻し。savepoint より前の足跡・DDL 印は残り、同じ表に前後で印があっても
    /// 前の分は外れない。後で足した表の要素・行の足跡・印はすべて外れる。同じ水位への複数回の戻しも冪等。
    #[test]
    fn rollback_footprint_to_restores_the_footprint_at_the_mark() {
        let f = frame();
        f.add_ddl("Before");
        f.add_row("both", "t1", Visibility::Private);
        f.add_ddl("both");
        let mark = f.footprint_mark();
        let at_mark = snapshot(&f);
        f.add_ddl("before");
        f.add_ddl("BOTH");
        f.add_row("both", "t2", Visibility::Private);
        f.add_row("both", "t3", Visibility::Public);
        f.add_ddl("after");
        f.add_row("after", "t1", Visibility::Private);
        f.touch("touched");
        assert_ne!(snapshot(&f), at_mark);
        for _ in 0..2 {
            f.rollback_footprint_to(mark);
            assert_eq!(snapshot(&f), at_mark);
            assert_eq!(f.footprint_mark(), mark);
        }
        // 戻した後に再び足した分は、また水位より後として数える。
        f.add_ddl("after");
        assert!(f.lock().tables["after"].ddl);
        f.rollback_footprint_to(mark);
        assert_eq!(snapshot(&f), at_mark);
        f.rollback_footprint_to(FootprintMark::default());
        assert_eq!(snapshot(&f), (Vec::new(), 0));
    }

    /// Issue #3709: 水位の後の上限超過は下り、境界（上限ちょうどは通り、1 つ超えると超過）が戻した後も保たれる。
    #[test]
    fn rollback_footprint_to_lowers_an_overflow_raised_after_the_mark() {
        let f = frame_with_limit(4);
        f.add_row("t", "a", Visibility::Private); // 表 1 + Private 1
        let mark = f.footprint_mark();
        for i in 0..10 {
            f.add_row("u", &format!("x{i}"), Visibility::Private);
        }
        assert!(f.lock().overflow);
        f.rollback_footprint_to(mark);
        assert!(!f.lock().overflow);
        assert_eq!(f.lock().elements, 2);
        // 上限ちょうど（4）まで足せる。
        f.add_row("t", "b", Visibility::Private);
        f.add_row("t", "c", Visibility::Private);
        assert!(!f.lock().overflow);
        assert_eq!(f.lock().elements, 4);
        // 1 つ超えると超過。
        f.add_row("t", "d", Visibility::Private);
        assert!(f.lock().overflow);
    }

    /// Issue #3709: savepoint の時点で超過済みの Tx は、戻しても超過のまま。`unrecordable` も戻さない。
    #[test]
    fn rollback_footprint_to_keeps_overflow_and_unrecordable_from_before_the_mark() {
        let f = frame_with_limit(2);
        for i in 0..5 {
            f.add_row("t", &format!("x{i}"), Visibility::Private);
        }
        let mark = f.footprint_mark();
        assert!(mark.overflowed);
        f.rollback_footprint_to(mark);
        assert!(f.lock().overflow);
        let g = frame();
        let mark = g.footprint_mark();
        g.add_row("t", "a", Visibility::Private);
        g.mark_unrecordable();
        g.rollback_footprint_to(mark);
        assert!(g.lock().unrecordable);
    }

    fn armed(limits: Limits, g: u64) -> Arc<CommitLog> {
        let log = Arc::new(CommitLog::with_limits(limits));
        log.arm(g);
        log
    }

    #[test]
    fn nothing_is_retained_without_registrations() {
        let log = armed(Limits::default(), 0);
        for g in 1..=100 {
            log.finish_commit(g, Some(rec(g, "a")));
        }
        assert_eq!(log.snapshot_stats().0, 0);
        assert_eq!(log.last_generation(), 100);
    }

    #[test]
    fn records_are_kept_for_a_live_registration_and_dropped_with_it() {
        let log = armed(Limits::default(), 5);
        let reg = register(&log, 5);
        for g in 6..=10 {
            log.finish_commit(g, Some(rec(g, "a")));
        }
        let got = log.records_between(5, 10).unwrap();
        assert_eq!(got.len(), 5);
        assert_eq!(got.first().unwrap().generation, 6);
        // G_s 以下の記録は返らない。
        assert_eq!(log.records_between(7, 10).unwrap().len(), 3);
        drop(reg);
        assert_eq!(log.snapshot_stats().0, 0);
    }

    #[test]
    fn records_at_or_below_the_minimum_snapshot_are_pruned() {
        let log = armed(Limits::default(), 0);
        let _old = register(&log, 0);
        for g in 1..=4 {
            log.finish_commit(g, Some(rec(g, "a")));
        }
        let young = register(&log, 4);
        let old_id = 0;
        // 最古の登録を外すと G_c <= 4 の記録が捨てられる。
        {
            let mut st = log.lock();
            st.registrations.remove(&old_id);
        }
        log.finish_commit(5, Some(rec(5, "a")));
        assert_eq!(log.snapshot_stats().0, 1);
        assert_eq!(log.records_between(4, 5).unwrap().len(), 1);
        drop(young);
    }

    #[test]
    fn record_count_cap_evicts_oldest_and_raises_the_floor_monotonically() {
        let limits = Limits {
            max_records: 3,
            max_elements: usize::MAX,
            max_per_commit: 1024,
        };
        let log = armed(limits, 0);
        let _reg = register(&log, 0);
        let mut last_floor = 0;
        for g in 1..=20 {
            log.finish_commit(g, Some(rec(g, "a")));
            let (n, _, floor) = log.snapshot_stats();
            assert!(n <= 3, "retained {n}");
            assert!(floor >= last_floor);
            last_floor = floor;
        }
        assert_eq!(log.snapshot_stats().2, 17);
        // 床より古い G_s は判定できない。
        assert_eq!(log.records_between(0, 20), Err(Unverifiable));
        assert!(log.records_between(17, 20).is_ok());
    }

    #[test]
    fn element_cap_bounds_total_footprint_size() {
        let limits = Limits {
            max_records: usize::MAX,
            max_elements: 10,
            max_per_commit: 1024,
        };
        let log = armed(limits, 0);
        let _reg = register(&log, 0);
        for g in 1..=50 {
            log.finish_commit(g, Some(rec(g, "a")));
            assert!(log.snapshot_stats().1 <= 10);
        }
        // 1 記録 = 表 1 + Private 1 = 2 要素。
        assert_eq!(log.snapshot_stats().0, 5);
    }

    #[test]
    fn generation_gap_raises_the_floor() {
        let log = armed(Limits::default(), 0);
        let _reg = register(&log, 0);
        log.finish_commit(1, Some(rec(1, "a")));
        // 世代 2 が記録を経ずに commit された。
        log.finish_commit(3, Some(rec(3, "a")));
        assert_eq!(log.records_between(0, 3), Err(Unverifiable));
        // G_s = 2 の登録は、世代 3 の記録だけで足りる。
        assert_eq!(log.records_between(2, 3).unwrap().len(), 1);
    }

    #[test]
    fn skipped_record_with_a_registration_raises_the_floor_to_the_commit() {
        let log = armed(Limits::default(), 0);
        let _reg = register(&log, 0);
        log.finish_commit(1, None);
        assert_eq!(log.records_between(0, 1), Err(Unverifiable));
        assert!(log.records_between(1, 1).is_ok());
    }

    #[test]
    fn records_between_is_unverifiable_when_now_is_ahead_of_the_log() {
        let log = armed(Limits::default(), 0);
        let _reg = register(&log, 0);
        log.finish_commit(1, Some(rec(1, "a")));
        assert_eq!(log.records_between(0, 2), Err(Unverifiable));
    }

    #[test]
    fn poisoned_state_is_tainted_and_unverifiable() {
        let log = armed(Limits::default(), 0);
        let _reg = register(&log, 0);
        log.poison_for_test();
        // 追記は panic せず続行できる。
        log.finish_commit(1, Some(rec(1, "a")));
        assert_eq!(log.records_between(0, 1), Err(Unverifiable));
    }

    #[test]
    fn unarmed_log_records_nothing() {
        let log = Arc::new(CommitLog::new());
        let _reg = register(&log, 0);
        log.finish_commit(1, Some(rec(1, "a")));
        assert_eq!(log.snapshot_stats().0, 0);
        assert!(!log.should_record());
    }

    #[test]
    fn empty_table_records_do_not_occupy_the_log() {
        let log = armed(Limits::default(), 0);
        let _reg = register(&log, 0);
        log.finish_commit(
            1,
            Some(CommitRecord {
                generation: 1,
                tables: Vec::new(),
            }),
        );
        assert_eq!(log.snapshot_stats().0, 0);
        assert!(log.records_between(0, 1).unwrap().is_empty());
    }

    #[test]
    fn public_rows_collapse_to_one_element_and_private_tenants_do_not() {
        let frame = Frame {
            index_builds: Default::default(),
            state: Mutex::new(FrameState::default()),
            max_per_commit: 1024,
        };
        for _ in 0..100 {
            frame.add_row("T", "a", Visibility::Public);
            frame.add_row("t", "b", Visibility::Public);
        }
        frame.add_row("t", "a", Visibility::Private);
        frame.add_row("t", "b", Visibility::Private);
        let st = frame.lock();
        let fp = st.tables.get("t").unwrap();
        assert!(fp.public);
        assert_eq!(fp.private_tenants.len(), 2);
        // 表 1 + Public 1 + Private 2。
        assert_eq!(st.elements, 4);
    }

    #[test]
    fn per_commit_overflow_is_flagged_instead_of_collapsing_private_rows() {
        let frame = Frame {
            index_builds: Default::default(),
            state: Mutex::new(FrameState::default()),
            max_per_commit: 8,
        };
        for i in 0..100 {
            frame.add_row("t", &format!("tenant-{i}"), Visibility::Private);
        }
        let st = frame.lock();
        assert!(st.overflow);
        // 上限超過でも積んだ足跡は捨てない（`ROLLBACK TO` が戻すため。以降は積まないので上限で止まる）。
        assert_eq!(st.elements, 9);
    }

    /// `Public` 行の判定がテナントに依存しないことの固定。足跡を `Public` 1 要素へ畳む根拠が
    /// `PolicyContext::is_visible` の実装に対して成り立ち続けるかを検査する。
    #[test]
    fn public_collapse_matches_policy_is_visible() {
        use crate::policy::PolicyContext;
        let ctx = PolicyContext::with_visibilities(
            "tenant-me",
            [Visibility::Public, Visibility::Private],
        )
        .expect("ctx");
        for row_tenant in ["tenant-me", "tenant-other", "x"] {
            assert!(ctx.is_visible(row_tenant, Visibility::Public));
        }
        // Private は自テナントだけ可視。畳めない。
        assert!(ctx.is_visible("tenant-me", Visibility::Private));
        assert!(!ctx.is_visible("tenant-other", Visibility::Private));
    }

    // --- 衝突述語（#2405） ---

    fn pctx(tenant: &str, vis: &[Visibility]) -> crate::policy::PolicyContext {
        crate::policy::PolicyContext::with_visibilities(tenant, vis.iter().copied()).expect("ctx")
    }

    fn read_set_of(tables: &[&str]) -> crate::sql::read_set::ReadSet {
        let mut s = crate::sql::read_set::ReadSet::default();
        for t in tables {
            s.record(t);
        }
        s
    }

    fn rec_fp(table: &str, fp: TableFootprint) -> CommitRecord {
        CommitRecord {
            generation: 1,
            tables: vec![(table.into(), fp)],
        }
    }

    #[test]
    fn predicate_requires_read_table_and_visible_footprint() {
        let both = [Visibility::Public, Visibility::Private];
        let me = pctx("a", &both);
        // 自テナントの Private は衝突、他テナントの Private・読んでいない表は衝突しない。
        assert!(conflicts_with(&read_set_of(&["t"]), &[rec(1, "a")], &me));
        assert!(!conflicts_with(&read_set_of(&["t"]), &[rec(1, "b")], &me));
        assert!(!conflicts_with(&read_set_of(&["u"]), &[rec(1, "a")], &me));
        assert!(!conflicts_with(&read_set_of(&[]), &[rec(1, "a")], &me));
        // 大文字小文字は畳まれる。
        assert!(conflicts_with(&read_set_of(&["T"]), &[rec(1, "a")], &me));
    }

    /// 文脈の実体の足跡は、同じテナントの読み手には可視性の許可に依らず可視で、他テナントには不可視。
    #[test]
    fn context_entity_footprint_is_visible_only_to_its_tenant() {
        let mut fp = TableFootprint::default();
        fp.context_tenants.insert("a".into());
        assert!(fp.visible_to(&pctx("a", &[Visibility::Public])));
        assert!(fp.visible_to(&pctx("a", &[Visibility::Private])));
        assert!(!fp.visible_to(&pctx("b", &[Visibility::Public, Visibility::Private])));
        assert!(!fp.is_empty());
    }

    #[test]
    fn predicate_public_ddl_and_wildcard() {
        let public = TableFootprint {
            public: true,
            ..TableFootprint::default()
        };
        let ddl = TableFootprint {
            ddl: true,
            ..TableFootprint::default()
        };
        let me = pctx("a", &[Visibility::Public, Visibility::Private]);
        let private_only = pctx("a", &[Visibility::Private]);
        let r = read_set_of(&["t"]);
        assert!(conflicts_with(&r, &[rec_fp("t", public.clone())], &me));
        // Public を許可しない文脈では Public の足跡は原因にならない。
        assert!(!conflicts_with(
            &r,
            &[rec_fp("t", public.clone())],
            &private_only
        ));
        assert!(conflicts_with(&r, &[rec_fp("t", ddl)], &private_only));
        // ワイルドカードは全表で評価し、不可視の足跡だけなら衝突しない。
        let mut wild = crate::sql::read_set::ReadSet::default();
        wild.set_wildcard();
        assert!(conflicts_with(&wild, &[rec_fp("zzz", public)], &me));
        assert!(!conflicts_with(&wild, &[rec(1, "b")], &me));
    }
}
