//! DDL を積んだ明示・暗黙トランザクションの文の区間だけ張る、write txn 上の表スキーマの重ね見
//! （SQL-80・SQL-31・Issue #3313。設計記録: `docs/design/explicit-transaction.md`
//! 「明示トランザクション内の DDL の方式」）。
//!
//! 責務境界: 文の解析（`core.rs` の `parse_tokens_gated` 以降。`impl TableLookup for Storage` が確定済み
//! カタログから表の存在・列を引く）は、同じ Tx で作った表・変更した列を知らない。そこで
//! `core/txn_ddl.rs` の [`TxnCatalogOverlayScope::enter`] が、文の開始時に Tx が変更した表（dirty）の
//! スキーマを write txn から読んで現スレッドへ張り、`catalog.rs` の `TableLookup for Storage` と INSERT の
//! スキーマ取得（`core.rs::InsertSchemaLookup`）だけがそれを優先して見る。実行本体は write txn を直接読む
//! ため、ここで重ねるのは「解析が確定済みカタログを引く点」だけ。
//!
//! 非表の関係（ビュー・matview・SEQUENCE）の存在判定は、張る時点で全キーを走査せず、名前解決（`core.rs` の
//! `with_search_path_lookup_src`）が引いたキーだけを [`NonTableProbe`] で write txn へ点照会する（Issue #3633）。
//! 窓口は文の経路が `probe_of`（または発火元のトリガ窓口）で渡し、渡されない経路は固定文言の `0A000`（fail-closed）。
//! 走査が残るのは `view_definition` 用（writer を受け取れない）だけ。
//! ビュー・matview の定義は、Tx が作成・置き換えたキー（版表の差分）だけを write txn から読んで重ね、
//! 文の解析の区間を [`with_view_reads`] で開いたときに限り読み取り源にする（Issue #3769）。開かない区間は
//! 従来どおりビューの展開を固定文言の `0A000` で拒否する。
//! 安全性: 重ね見は張った `Storage`（永続側）にだけ効く（`Storage` の同一性をアドレスで照合する。
//! 一時表用の別 `Storage` へは効かない）。autocommit・DDL を積んでいない Tx では張らないため従来どおり。
//! 現スレッド専用で、RAII の drop で元へ戻す（大域状態ではない）。

use crate::catalog::{ColumnDef, TableSchema, ViewDef};
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::SessionState;
use crate::sql::transaction::SessionTransaction;
use crate::storage::Storage;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

/// 張った重ね見（対象の `Storage` のアドレスと、Tx が変更した表のスキーマ。`None` は同じ Tx で DROP 済み）。
struct Overlay {
    storage_addr: usize,
    schemas: HashMap<String, Option<TableSchema>>,
    /// write txn 上のビュー・matview のキー。`non_table_scanned` が真のときだけ埋める
    /// （`overlay_view_absent` 専用。未修飾名の存在判定は [`NonTableProbe`] の点照会で行い、この集合を使わない。Issue #3633）。
    non_table_relations: HashSet<String>,
    /// `non_table_relations` を write txn から読んだか。結線済みの DROP を積んだ Tx（`dropped`）や、`removed` で
    /// `search_path` の解決が走りうる Tx の、関係を参照しうる文だけで読む（Issue #3549。消えたビューの判定用）。
    /// 偽のとき `overlay_view_absent` は常に偽（従来どおり `0A000`。fail-closed）。
    non_table_scanned: bool,
    /// Tx が作成・置き換えたビューの定義（`None` は write txn にビューとして無い）。確定済みと同じキーは載せない。
    views: HashMap<String, Option<ViewDef>>,
    /// Tx が作成・置き換えた matview の列定義（`None` は write txn に matview として無い）。
    matviews: HashMap<String, Option<Vec<ColumnDef>>>,
    /// `views`・`matviews` が完全か。差分が上限を超えたときは偽で、ビュー読み取りを開かない（fail-closed）。
    views_complete: bool,
    /// `views` が不完全なときだけ持つ、write txn のビューのキー（[`overlay_view_in_txn`] 用）。
    unlisted_views: HashSet<String>,
    /// ビューが消えうる Tx（`dropped`、または `removed` かつ `search_path` 解決あり）か。
    may_lose_views: bool,
    /// [`with_view_reads`] の区間か。
    view_reads_open: bool,
    /// 開いた区間でビュー・matview の定義を実際に返したか（形の判定が使う）。
    view_expanded: bool,
    /// この Tx の状態で、トリガ関数の本体からのビュー書き込みを受理してよいか（[`view_write_after_ddl_allowed`]）。
    /// 簡易クエリの通常の文の入口だけが真にしうる。他の入口は偽（閉じる側）。
    body_view_writes: bool,
    /// この Tx の状態で、トリガ関数の本体からのビュー読み取りを受理してよいか（`body_view_writes` と同じ状態条件。
    /// 重ね見を張るすべての入口で決まる）。
    body_view_reads: bool,
}

/// ビュー読み取りを開いた区間でのビュー定義の引き方。
pub(crate) enum ViewRead {
    /// 重ね見が無い・別の `Storage`: 確定済みカタログを従来どおり読む。
    NotActive,
    /// 重ね見はあるが区間が開いていない（または差分が不完全）: 展開を拒否する。
    Closed,
    /// Tx が作成・置き換え・削除したキー。
    Overlay(Option<ViewDef>),
    /// Tx が触っていないキー: 確定済みの内容が write txn と一致する。
    Confirmed,
}

/// write txn 上の非表の関係（ビュー・matview・SEQUENCE）の有無を、キー 1 件ごとに点照会する窓口（Issue #3633）。
/// 重ね見の存在判定（`core.rs::with_search_path_lookup_src` の `exists`）が、解決器の渡したキーだけを引くために使う。
/// 実装は共有 write txn（`redb::WriteTransaction`）と、トリガ本体の実行が借りる書き込みの窓口
/// （`trigger::write_handle::TriggerWriteHandle`。write txn そのものは公開しない）。
pub(crate) trait NonTableProbe {
    /// 内部表（ビュー・matview・SEQUENCE）の作成済みの有無（一覧の走査 1 回）。
    fn internal_tables(&self) -> crate::catalog::Result<crate::catalog::InternalTables>;

    /// 存在確認済みの内部表 `tables` に対する `key` の有無（`get` のみ。一覧を走査しない）。
    fn non_table_presence_with(
        &self,
        tables: crate::catalog::InternalTables,
        key: &str,
    ) -> crate::catalog::Result<crate::catalog::NonTablePresence>;

    /// `key`（裸の名前または `#<schema_id>.<name>`）の有無。中断（`57014`）・読み取り失敗は `Err`。
    fn non_table_presence(
        &self,
        key: &str,
    ) -> crate::catalog::Result<crate::catalog::NonTablePresence> {
        let tables = self.internal_tables()?;
        self.non_table_presence_with(tables, key)
    }

    /// `key` が write txn の索引カタログに在るかの点照会（Issue #3721 のエラー経路の種別判定と、Issue #3725 の
    /// 未修飾の索引名の解決〔[`overlay_index`]〕が使う。呼ぶのは解決器が渡した 1 キーだけで、全走査しない）。
    fn index_presence(&self, key: &str) -> crate::catalog::Result<bool>;

    /// 空の SCHEMA を足しただけの Tx（`schema_added` のみ）が、修飾名 `schema.name` の SCHEMA 解決の読み取り源として
    /// 渡す共有 write txn（Issue #3748。SQL-80・TABLE-27 のポインタ）。拡張クエリの Parse・再 Parse が、同じ Tx で足した
    /// SCHEMA を確定済みカタログの `3F000` にしないために使う。既定は `None`（確定済みカタログで解決する。
    /// 他の Tx・トリガ本体の窓口は変えない）。未修飾名の `search_path` の読み取り源には影響しない。
    fn qualified_schema_writer(&self) -> Option<&redb::WriteTransaction> {
        None
    }
}

impl NonTableProbe for SessionTransaction<'_> {
    fn index_presence(&self, key: &str) -> crate::catalog::Result<bool> {
        match self.write_txn() {
            Some(w) => w.index_presence(key),
            None => Err(crate::catalog::CatalogError::CorruptSchema(String::new())),
        }
    }

    fn internal_tables(&self) -> crate::catalog::Result<crate::catalog::InternalTables> {
        match self.write_txn() {
            Some(w) => w.internal_tables(),
            None => Err(crate::catalog::CatalogError::CorruptSchema(String::new())),
        }
    }

    fn non_table_presence_with(
        &self,
        tables: crate::catalog::InternalTables,
        key: &str,
    ) -> crate::catalog::Result<crate::catalog::NonTablePresence> {
        match self.write_txn() {
            Some(w) => w.non_table_presence_with(tables, key),
            None => Err(crate::catalog::CatalogError::CorruptSchema(String::new())),
        }
    }

    fn qualified_schema_writer(&self) -> Option<&redb::WriteTransaction> {
        if self.ddl_schema_empty_changes_only() {
            self.write_txn()
        } else {
            None
        }
    }
}

impl NonTableProbe for redb::WriteTransaction {
    fn index_presence(&self, key: &str) -> crate::catalog::Result<bool> {
        crate::catalog::index_exists_in_source(self, key)
    }

    fn internal_tables(&self) -> crate::catalog::Result<crate::catalog::InternalTables> {
        crate::catalog::internal_tables_in(self)
    }

    fn non_table_presence_with(
        &self,
        tables: crate::catalog::InternalTables,
        key: &str,
    ) -> crate::catalog::Result<crate::catalog::NonTablePresence> {
        crate::catalog::non_table_relation_presence_with(self, tables, key)
    }
}

/// 1 回の名前解決の呼び出しの中で、内部表の存在確認（一覧の走査）を最初の点照会で 1 回だけ行って共有する窓口。
/// 候補キーの数・`search_path` の要素数によらず走査は高々 1 回になる。
/// 呼び出しをまたいで持ち越さない（同じ Tx の DDL で答えが変わるため）。
pub(crate) struct CachedProbe<'a> {
    inner: &'a dyn NonTableProbe,
    tables: std::cell::Cell<Option<crate::catalog::InternalTables>>,
}

impl<'a> CachedProbe<'a> {
    /// `inner` を包む。まだ走査しない。
    pub(crate) fn new(inner: &'a dyn NonTableProbe) -> Self {
        Self {
            inner,
            tables: std::cell::Cell::new(None),
        }
    }
}

impl NonTableProbe for CachedProbe<'_> {
    fn internal_tables(&self) -> crate::catalog::Result<crate::catalog::InternalTables> {
        if let Some(t) = self.tables.get() {
            return Ok(t);
        }
        let t = self.inner.internal_tables()?;
        self.tables.set(Some(t));
        Ok(t)
    }

    fn non_table_presence_with(
        &self,
        tables: crate::catalog::InternalTables,
        key: &str,
    ) -> crate::catalog::Result<crate::catalog::NonTablePresence> {
        self.inner.non_table_presence_with(tables, key)
    }

    fn index_presence(&self, key: &str) -> crate::catalog::Result<bool> {
        self.inner.index_presence(key)
    }

    fn qualified_schema_writer(&self) -> Option<&redb::WriteTransaction> {
        self.inner.qualified_schema_writer()
    }
}

/// `txn` が DDL を積んでいれば、その共有 write txn を [`NonTableProbe`] として返す（重ね見が張られる区間と同じ条件。
/// 積んでいなければ `None`。重ね見が無いので点照会は要らない）。DDL 済みの Tx の文の経路が、名前解決へ渡す窓口を作る。
pub(crate) fn probe_of<'t>(txn: &'t SessionTransaction<'_>) -> Option<&'t dyn NonTableProbe> {
    if !txn.has_ddl() {
        return None;
    }
    // 共有 write txn が無い Tx は `None`（`SessionTransaction` の窓口は write txn へ委譲するため）。
    txn.write_txn().map(|_| txn as &dyn NonTableProbe)
}

/// [`overlay_relation`] の判定結果。
pub(crate) enum OverlayRelation {
    /// 重ね見が無い・別の `Storage`: 確定済みカタログで判定する。
    Unknown,
    /// 同じ Tx で作った（または write txn に在る）関係。
    Present,
    /// 表の重ね見にも write txn のビュー・matview・SEQUENCE にも無い。確定済みカタログに
    /// 残るビュー・SEQUENCE は同じ Tx で削除済みなので、呼び出し元は確定済みカタログの**表だけ**を引く。
    AbsentFromWriteTxn,
    /// 表の重ね見が「同じ Tx で DROP 済み」（`Some(None)`）かつ write txn のビュー・matview・
    /// SEQUENCE にも無い（Issue #3549）。確定済みカタログに表が残っていても「在る」としてはならず、呼び出し元は
    /// 存在なしとして後順位の SCHEMA の同名の関係へ解決を進める。
    DroppedInWriteTxn,
}

thread_local! {
    static OVERLAY: RefCell<Option<Overlay>> = const { RefCell::new(None) };
}

/// [`Storage`] の同一性（アドレス）。重ね見の照合専用で、参照として使い直さない。
fn addr_of(storage: &Storage) -> usize {
    std::ptr::from_ref(storage) as usize
}

/// 文が関係を修飾の有無を問わず参照しうるか（Issue #3549。DROP 済みの Tx の非表キー走査の要否）。字句解析に失敗する文は真。
fn statement_may_reference_relations(sql: &str) -> bool {
    match crate::sql::lexer::tokenize_marked(sql) {
        Ok(tokens) => crate::sql::search_path::may_reference_relations(&tokens),
        Err(_) => true,
    }
}

/// 重ね見の RAII ガード（drop で元の重ね見へ戻す）。
pub(crate) struct TxnCatalogOverlayScope {
    prev: Option<Overlay>,
}

impl TxnCatalogOverlayScope {
    /// `txn` が DDL を積んでいれば、変更した表（dirty）のスキーマを write txn から読んで現スレッドへ張る。
    /// 積んでいなければ `None`（何もしない）。読み取りの失敗は固定文言の内部エラー（fail-closed）。
    /// 非表の関係の存在判定は張る時点では読まず、名前解決が実際に引いたキーだけを点照会する（Issue #3633）。
    pub(crate) fn enter(
        storage: &Storage,
        txn: &SessionTransaction<'_>,
        session: &SessionState,
        sql: &str,
    ) -> Result<Option<Self>, SqlSurfaceError> {
        let mut scope = Self::enter_with(storage, txn, path_active_of(session), true, || {
            statement_may_reference_relations(sql)
        })?;
        if scope.is_some() {
            let allowed = view_write_after_ddl_allowed(txn);
            OVERLAY.with(|cell| {
                if let Some(o) = cell.borrow_mut().as_mut() {
                    o.body_view_writes = allowed;
                }
            });
        }
        Ok(scope.take())
    }

    /// COPY FROM の確定（CopyDone 後の書き込み区間。Issue #3719）用の版。確定処理はセッションを受け取らないため、
    /// `search_path` の状態が分からない前提で安全側（走査が要る側）の真を渡す。`removed` の Tx の COPY は
    /// 開始時に拒否済み。`dropped` の Tx の `COPY FROM` は Issue #3773 で受理するため、`may_lose_views` が真になり、
    /// commit 区間ごとに非表の関係のキーの走査が 1 回走る（応答は変わらず、差は走査コストと中断の確認点の数だけ）。
    /// DDL を積んでいない Tx では `None`（挙動不変）。
    pub(crate) fn enter_for_copy_commit(
        storage: &Storage,
        txn: &SessionTransaction<'_>,
    ) -> Result<Option<Self>, SqlSurfaceError> {
        Self::enter_with(storage, txn, true, false, || true)
    }

    /// [`Self::enter`] の、SQL テキストを持たない入口用の版（拡張クエリの Bind・Describe・Execute。Issue #3551）。
    /// `base_tokens` は準備済み文の `search_path` 書き換え前のトークン列（無ければ `None`。安全側で真と見なす）。
    /// 修飾名だけの文でも消えたビューを判定する走査（`view_definition` 用。writer を通せない）の要否にだけ使う。
    pub(crate) fn enter_for_prepared(
        storage: &Storage,
        txn: &SessionTransaction<'_>,
        session: &SessionState,
        base_tokens: Option<&[crate::sql::lexer::Token]>,
    ) -> Result<Option<Self>, SqlSurfaceError> {
        Self::enter_with(
            storage,
            txn,
            path_active_of(session),
            true,
            || match base_tokens {
                Some(tokens) => crate::sql::search_path::may_reference_relations(tokens),
                None => true,
            },
        )
    }

    /// 重ね見を張る本体。`may_reference_relations` は文が関係を参照しうるか（`view_definition` 用の走査の要否。
    /// 走査が要る Tx でだけ評価する）。
    fn enter_with(
        storage: &Storage,
        txn: &SessionTransaction<'_>,
        path_active: bool,
        with_views: bool,
        may_reference_relations: impl FnOnce() -> bool,
    ) -> Result<Option<Self>, SqlSurfaceError> {
        let internal = || SqlSurfaceError::Internal {
            detail: "internal error".to_string(),
        };
        if !txn.has_ddl() {
            return Ok(None);
        }
        let write_txn = txn.write_txn().ok_or_else(internal)?;
        let mut schemas: HashMap<String, Option<TableSchema>> = HashMap::new();
        for name in txn.dirty_tables()? {
            let entry = match crate::catalog::get_table_schema_in_txn(write_txn, &name) {
                Ok(schema) => Some(schema),
                Err(crate::catalog::CatalogError::TableNotFound(_)) => None,
                Err(_) => return Err(internal()),
            };
            schemas.insert(name, entry);
        }
        // Issue #3549: ビュー・matview が write txn から消えうる Tx（`dropped`、または `removed` かつ `search_path` の解決が
        // 走りうるセッション）は、消えたビューを `view_definition` が判定できるよう、関係を参照しうる文で非表の関係の
        // キーを読む。`view_definition` は writer を受け取れないため点照会にできず、キーの反復だけが残る
        // （受け皿は #3533）。内部表 3 つの存在確認は `list_tables` 1 回に共有する（Issue #3706）。名前解決の存在判定は走査せず、`exists` が [`NonTableProbe`] で点照会する（Issue #3633）。
        let may_lose_views = txn.ddl_dropped() || (txn.ddl_removed() && path_active);
        let refs = (may_lose_views || with_views) && may_reference_relations();
        let non_table_scanned = may_lose_views && refs;
        let non_table_relations = if non_table_scanned {
            // SEQUENCE のキーは含めない。同名の確定済みビューが消えて SEQUENCE が名前を取った形で、旧ビューを
            // 「在る」と誤判定しないため。
            let (rels, _sequences) =
                crate::catalog::non_table_relation_keys_split_in_txn(write_txn)
                    .map_err(crate::catalog::table_lookup_error)?;
            rels
        } else {
            HashSet::new()
        };
        let (views, matviews, views_complete) = if with_views && refs {
            changed_view_definitions(storage, write_txn)?
        } else {
            (HashMap::new(), HashMap::new(), false)
        };
        let unlisted_views = if with_views && refs && !views_complete {
            crate::catalog::view_keys_in_write_txn(write_txn)
                .map_err(crate::catalog::table_lookup_error)?
        } else {
            HashSet::new()
        };
        let prev = OVERLAY.with(|cell| {
            cell.borrow_mut().replace(Overlay {
                storage_addr: addr_of(storage),
                schemas,
                non_table_relations,
                non_table_scanned,
                views,
                matviews,
                views_complete,
                unlisted_views,
                may_lose_views,
                view_reads_open: false,
                view_expanded: false,
                body_view_writes: false,
                body_view_reads: view_write_after_ddl_allowed(txn),
            })
        });
        Ok(Some(Self { prev }))
    }
}

/// Tx が作成・置き換えたビュー・matview の定義を write txn から読む（版表の差分のキーだけを点引きする。
/// 世代キャッシュには載せない）。差分が `MAX_IDENTITY_RELATIONS` を超えたときは `complete = false`
/// （呼び出し元はビュー読み取りを開かない）。
#[allow(clippy::type_complexity)]
fn changed_view_definitions(
    storage: &Storage,
    write_txn: &redb::WriteTransaction,
) -> Result<
    (
        HashMap<String, Option<ViewDef>>,
        HashMap<String, Option<Vec<ColumnDef>>>,
        bool,
    ),
    SqlSurfaceError,
> {
    use redb::ReadableDatabase;
    let internal = || SqlSurfaceError::Internal {
        detail: "internal error".to_string(),
    };
    let committed = storage.db().begin_read().map_err(|_| internal())?;
    let keys = crate::catalog::changed_relation_revisions(
        write_txn,
        &committed,
        crate::catalog::privilege::MAX_IDENTITY_RELATIONS,
    )
    .map_err(crate::catalog::table_lookup_error)?;
    let Some(keys) = keys else {
        return Ok((HashMap::new(), HashMap::new(), false));
    };
    let mut views = HashMap::new();
    let mut matviews = HashMap::new();
    for key in keys {
        let view = crate::catalog::view_definition_in(write_txn, &key)
            .map_err(crate::catalog::table_lookup_error)?;
        let matview = Storage::materialized_view_definition_in(write_txn, &key)
            .map_err(crate::catalog::table_lookup_error)?;
        views.insert(key.clone(), view);
        matviews.insert(key, matview.map(|d| d.columns));
    }
    Ok((views, matviews, true))
}

/// DDL を積んだ Tx で、トリガ関数の本体からのビュー書き込みを受理してよいか。簡易クエリの
/// ビュー書き込み（`core/txn_ddl.rs` の `check_post_ddl_statement`）が受理する Tx の状態より狭い側に固定する
/// （名前を消す DDL・SCHEMA の DDL・保護対象 DDL の印のどれかがあれば偽。fail-closed）。
fn view_write_after_ddl_allowed(txn: &SessionTransaction<'_>) -> bool {
    !txn.ddl_removed() && !txn.ddl_schema_changed() && txn.guarded_marks().is_empty()
}

/// 重ね見の区間（DDL を積んだ Tx の文）で、トリガ関数の本体からのビュー書き込みを受理してよいか。
/// 重ね見が無い（autocommit・DDL なしの Tx）ときは真（制約は無い）。
pub(crate) fn body_view_writes_allowed(storage: &Storage) -> bool {
    OVERLAY.with(|cell| match cell.borrow().as_ref() {
        Some(o) if o.storage_addr == addr_of(storage) => o.body_view_writes,
        _ => true,
    })
}

/// 重ね見の区間（DDL を積んだ Tx の文）で、トリガ関数の本体からのビュー読み取りを受理してよいか。
/// 重ね見が無い（autocommit・DDL なしの Tx）ときは真（制約は無い）。
pub(crate) fn body_view_reads_allowed(storage: &Storage) -> bool {
    OVERLAY.with(|cell| match cell.borrow().as_ref() {
        Some(o) if o.storage_addr == addr_of(storage) => o.body_view_reads,
        _ => true,
    })
}

/// セッションの `search_path` が SCHEMA の解決を走らせうるか（非表の関係の走査の要否の判定材料）。
fn path_active_of(session: &SessionState) -> bool {
    session.search_path_may_hold_tenant_schema() || session.search_path_hides_public()
}

impl Drop for TxnCatalogOverlayScope {
    fn drop(&mut self) {
        let prev = self.prev.take();
        OVERLAY.with(|cell| *cell.borrow_mut() = prev);
    }
}

/// 重ね見に `name` の情報があれば返す（`Some(Some)` は存在・スキーマ、`Some(None)` は同じ Tx で DROP 済み）。
/// 重ね見が張られていない・`storage` が張った `Storage` と異なる・`name` を含まなければ `None`
/// （呼び出し元は確定済みカタログを読む）。
pub(crate) fn overlay_schema(storage: &Storage, name: &str) -> Option<Option<TableSchema>> {
    OVERLAY.with(|cell| {
        let guard = cell.borrow();
        let overlay = guard.as_ref()?;
        if overlay.storage_addr != addr_of(storage) {
            return None;
        }
        overlay.schemas.get(name).cloned()
    })
}

/// 重ね見が張られた区間で writer を渡されずに存在判定が呼ばれたときの固定文言の `0A000`（fail-closed。名前を含めない）。
/// 黙って確定済みカタログへ倒すと、先順位の SCHEMA の同名の関係を飛ばして別の表へ解決しうる。
fn probe_unavailable() -> SqlSurfaceError {
    SqlSurfaceError::transaction_feature_not_supported(
        "name resolution after DDL inside a transaction block is not supported on this path yet",
    )
}

/// 点照会の失敗（中断・読み取り失敗）を SQL 表層の契約へ写す。
fn probe_failed(e: crate::catalog::CatalogError) -> SqlSurfaceError {
    crate::catalog::table_lookup_error(e)
}

/// 未修飾名の解決が引く関係 `name` を、重ね見がどう見ているか（表はスキーマあり、ビュー・matview・SEQUENCE は
/// write txn への点照会。Issue #3546・#3633。`core.rs::with_search_path_lookup_src` の存在判定が使う）。
/// 重ね見が張られた `Storage` に対して `probe` が無ければ固定文言の `0A000`（fail-closed）。
pub(crate) fn overlay_relation(
    storage: &Storage,
    name: &str,
    probe: Option<&dyn NonTableProbe>,
) -> Result<OverlayRelation, SqlSurfaceError> {
    // 点照会は借用の外で行う（必要な状態だけ先に取り出す）。
    let table_state = OVERLAY.with(|cell| {
        let guard = cell.borrow();
        let overlay = guard.as_ref()?;
        if overlay.storage_addr != addr_of(storage) {
            return None;
        }
        Some(match overlay.schemas.get(name) {
            Some(Some(_)) => Some(true),
            Some(None) => Some(false),
            None => None,
        })
    });
    let Some(table_state) = table_state else {
        return Ok(OverlayRelation::Unknown);
    };
    if table_state == Some(true) {
        return Ok(OverlayRelation::Present);
    }
    let probe = probe.ok_or_else(probe_unavailable)?;
    let presence = probe.non_table_presence(name).map_err(probe_failed)?;
    Ok(if presence.view || presence.sequence {
        OverlayRelation::Present
    } else if table_state == Some(false) {
        OverlayRelation::DroppedInWriteTxn
    } else {
        OverlayRelation::AbsentFromWriteTxn
    })
}

/// 未修飾名の SEQUENCE の解決が引く `name`（`public` の裸の名前または内部キー `#<schema_id>.<name>`）が、write txn の
/// SEQUENCE として在るか（Issue #3608・#3702）。表・ビュー・matview は SEQUENCE ではないため見ない（確定済みカタログ側の
/// `sequence_exists_in` と同じ「SEQUENCE のみ」の判定にそろえる）。重ね見が張られた区間は write txn を正とし、在れば
/// `Present`、無ければ `DroppedInWriteTxn`（確定済みカタログへ落とさない。同じ Tx で作った `public` の SEQUENCE が先順位の
/// とき後順位の確定済み SCHEMA の同名 SEQUENCE へ解決しないため、また同じ Tx で消した SEQUENCE が残らないため）。
/// 重ね見が張られていない区間は `Unknown`。重ね見が張られた `Storage` に対して `probe` が無ければ固定文言の
/// `0A000`（fail-closed）。
pub(crate) fn overlay_sequence(
    storage: &Storage,
    name: &str,
    probe: Option<&dyn NonTableProbe>,
) -> Result<OverlayRelation, SqlSurfaceError> {
    if !overlay_active(storage) {
        return Ok(OverlayRelation::Unknown);
    }
    let probe = probe.ok_or_else(probe_unavailable)?;
    let presence = probe.non_table_presence(name).map_err(probe_failed)?;
    Ok(if presence.sequence {
        OverlayRelation::Present
    } else {
        OverlayRelation::DroppedInWriteTxn
    })
}

/// 未修飾の索引名の解決が引く `name`（`public` の裸の名前または内部キー `#<schema_id>.<name>`）が、write txn の索引として
/// 在るか（Issue #3725）。重ね見が張られた区間（DDL を積んだ Tx）は write txn を正とする。確定済みカタログだけを見ると、
/// 同じ Tx で作った SCHEMA 配下の索引を飛ばして `public` の同名の索引へ解決し、逆順の `search_path` では同じ Tx で作った
/// `public` の索引を飛ばして確定済みの SCHEMA 側の索引へ解決して、別の索引を消す。重ね見が張られていない区間は `None`
/// （呼び出し元は確定済みカタログを読む）。重ね見が張られた `Storage` に対して `probe` が無ければ固定文言の `0A000`
/// （fail-closed）。
pub(crate) fn overlay_index(
    storage: &Storage,
    name: &str,
    probe: Option<&dyn NonTableProbe>,
) -> Result<Option<bool>, SqlSurfaceError> {
    if !overlay_active(storage) {
        return Ok(None);
    }
    let probe = probe.ok_or_else(probe_unavailable)?;
    probe.index_presence(name).map(Some).map_err(probe_failed)
}

/// 確定済みカタログに在るビュー `name` が、同じ Tx で削除済みか（Issue #3549。`TableLookup::view_definition` が使う）。
/// 非表の関係のキーを走査済みで、write txn にその名前が無いときだけ真（write txn は確定済みの内容を土台にするため、
/// 無ければ同じ Tx で消えている）。走査していなければ偽（呼び出し元は従来どおり `0A000` にする）。
pub(crate) fn overlay_view_absent(storage: &Storage, name: &str) -> bool {
    OVERLAY.with(|cell| {
        let guard = cell.borrow();
        let Some(overlay) = guard.as_ref() else {
            return false;
        };
        overlay.storage_addr == addr_of(storage)
            && overlay.non_table_scanned
            && !overlay.non_table_relations.contains(name)
    })
}

/// Tx が作成・置き換え・削除したキー `name` が、write txn に matview として無いか。重ね見が無い・差分を読んで
/// いないキーは偽（呼び出し元は確定済みカタログを読む）。
pub(crate) fn overlay_matview_absent(storage: &Storage, name: &str) -> bool {
    OVERLAY.with(|cell| {
        cell.borrow().as_ref().is_some_and(|o| {
            o.storage_addr == addr_of(storage) && matches!(o.matviews.get(name), Some(None))
        })
    })
}

/// `storage` に対して重ね見が張られているか（DDL を積んだ Tx の文の区間か）。ビュー本体は確定済み
/// カタログからしか読めず Tx 内の表の形と食い違いうるため、張られている間はビュー展開を拒否する判定に使う。
pub(crate) fn overlay_active(storage: &Storage) -> bool {
    OVERLAY.with(|cell| {
        cell.borrow()
            .as_ref()
            .is_some_and(|o| o.storage_addr == addr_of(storage))
    })
}

/// `name` の表スキーマを、重ね見があればそれ、無ければ確定済みカタログから引く
/// （`impl TableLookup for Storage` と INSERT のスキーマ取得が共有する）。
pub(crate) fn table_schema_overlaid(
    storage: &Storage,
    name: &str,
) -> crate::catalog::Result<TableSchema> {
    match overlay_schema(storage, name) {
        Some(Some(schema)) => Ok(schema),
        Some(None) => Err(crate::catalog::CatalogError::TableNotFound(
            name.to_string(),
        )),
        None => storage.get_table_schema(name),
    }
}

/// この `Storage` の重ね見があり、ビュー読み取りの区間が開いているか（差分が不完全なら偽）。
pub(crate) fn view_reads_open(storage: &Storage) -> bool {
    OVERLAY.with(|cell| {
        cell.borrow().as_ref().is_some_and(|o| {
            o.storage_addr == addr_of(storage) && o.views_complete && o.view_reads_open
        })
    })
}

/// ビュー読み取りを開いた区間で `f`（文の解析）を実行し、区間でビュー・matview の定義を返したかを併せて返す。
/// 重ね見が無い・差分が不完全な区間では開かない（`f` は従来どおり、ビュー展開が `0A000` になる）。
/// 入れ子では内側の区間の印だけを返し、外側の印へも引き継ぐ。区間の外へ状態を残さない。
pub(crate) fn with_view_reads<T>(storage: &Storage, f: impl FnOnce() -> T) -> (T, bool) {
    let saved = OVERLAY.with(|cell| {
        let mut guard = cell.borrow_mut();
        match guard.as_mut() {
            Some(o) if o.storage_addr == addr_of(storage) && o.views_complete => {
                let prev = (o.view_reads_open, std::mem::take(&mut o.view_expanded));
                o.view_reads_open = true;
                Some(prev)
            }
            _ => None,
        }
    });
    let out = f();
    let Some((was_open, outer_expanded)) = saved else {
        return (out, false);
    };
    let expanded = OVERLAY.with(|cell| {
        cell.borrow_mut().as_mut().is_some_and(|o| {
            o.view_reads_open = was_open;
            let inner = std::mem::replace(&mut o.view_expanded, outer_expanded);
            o.view_expanded |= inner;
            inner
        })
    });
    (out, expanded)
}

/// [`with_view_reads`] の、名前を集めるだけの解析（権限の検査の対象の収集）用。`f` がビューの定義を引いても、文そのものが
/// ビューを展開した印を残さない（印は、文の形を受け付けるかの判定に使うため。その判定は文そのものの解析が行う）。
pub(crate) fn with_unmarked_view_reads<T>(storage: &Storage, f: impl FnOnce() -> T) -> T {
    let expanded = || {
        OVERLAY.with(|cell| {
            cell.borrow()
                .as_ref()
                .is_some_and(|o| o.storage_addr == addr_of(storage) && o.view_expanded)
        })
    };
    let before = expanded();
    let (out, _) = with_view_reads(storage, f);
    if !before && expanded() {
        OVERLAY.with(|cell| {
            if let Some(o) = cell.borrow_mut().as_mut() {
                o.view_expanded = false;
            }
        });
    }
    out
}

/// 文の解析を伴わない列の導出（Describe）の区間だけビュー読み取りを開く RAII ガード。形の判定は解析の入口が済ませている。
pub(crate) struct ViewReadsOpen {
    opened: bool,
}

impl ViewReadsOpen {
    pub(crate) fn enter(storage: &Storage) -> Self {
        let opened = OVERLAY.with(|cell| {
            cell.borrow_mut()
                .as_mut()
                .filter(|o| o.storage_addr == addr_of(storage) && o.views_complete)
                .is_some_and(|o| !std::mem::replace(&mut o.view_reads_open, true))
        });
        Self { opened }
    }
}

impl Drop for ViewReadsOpen {
    fn drop(&mut self) {
        if self.opened {
            OVERLAY.with(|cell| {
                if let Some(o) = cell.borrow_mut().as_mut() {
                    o.view_reads_open = false;
                }
            });
        }
    }
}

/// ビュー `name` の定義を、重ね見がどう見ているか（`TableLookup::view_definition` が使う）。
pub(crate) fn overlay_view_read(storage: &Storage, name: &str) -> ViewRead {
    OVERLAY.with(|cell| {
        let guard = cell.borrow();
        let Some(o) = guard
            .as_ref()
            .filter(|o| o.storage_addr == addr_of(storage))
        else {
            return ViewRead::NotActive;
        };
        if !o.view_reads_open {
            return ViewRead::Closed;
        }
        match o.views.get(name) {
            Some(v) => ViewRead::Overlay(v.clone()),
            None => ViewRead::Confirmed,
        }
    })
}

/// 開いた区間で確定済みのビュー定義を返してよいか。ビューが消えうる Tx で、消えたかを判定できない
/// （非表のキーを走査していない）形は偽（呼び出し元は従来どおり拒否する）。
pub(crate) fn confirmed_view_readable(storage: &Storage) -> bool {
    OVERLAY.with(|cell| {
        let guard = cell.borrow();
        guard
            .as_ref()
            .filter(|o| o.storage_addr == addr_of(storage))
            .is_some_and(|o| !o.may_lose_views || o.non_table_scanned)
    })
}

/// 開いた区間で定義を返した印を立てる。
pub(crate) fn mark_view_expanded(storage: &Storage) {
    OVERLAY.with(|cell| {
        if let Some(o) = cell
            .borrow_mut()
            .as_mut()
            .filter(|o| o.storage_addr == addr_of(storage))
        {
            o.view_expanded = true;
        }
    });
}

/// 区間の開閉に依らず、Tx が作成・置き換え・削除したビューの有無を返す（`Some(true)` は在る、`Some(false)` は無い）。
/// Tx が触っていない・差分が不完全なときは `None`（呼び出し元が確定済みカタログを引く）。解析の区間の外で行う
/// 挿入先がビューかの判定（`check_view_read_shape` の `is_view`）が使う。
pub(crate) fn overlay_view_exists(storage: &Storage, name: &str) -> Option<bool> {
    OVERLAY.with(|cell| {
        let guard = cell.borrow();
        let o = guard
            .as_ref()
            .filter(|o| o.storage_addr == addr_of(storage) && o.views_complete)?;
        o.views.get(name).map(Option::is_some)
    })
}

/// 確定済みカタログに無いビュー名 `name` が、この Tx の write txn に在るか。差分が上限を超えて定義を持てない
/// ときはキーの有無で答える（[`overlay_view_exists`] と違い `None` にしない）。重ね見が無ければ偽。
pub(crate) fn overlay_view_in_txn(storage: &Storage, name: &str) -> bool {
    OVERLAY.with(|cell| {
        cell.borrow().as_ref().is_some_and(|o| {
            o.storage_addr == addr_of(storage)
                && (o.views.get(name).is_some_and(Option::is_some)
                    || o.unlisted_views.contains(name))
        })
    })
}

/// 差分が上限を超えて定義を持てない区間で、ビュー名 `name` が write txn に在るか。それ以外は偽。
pub(crate) fn overlay_view_unlisted(storage: &Storage, name: &str) -> bool {
    OVERLAY.with(|cell| {
        cell.borrow()
            .as_ref()
            .is_some_and(|o| o.storage_addr == addr_of(storage) && o.unlisted_views.contains(name))
    })
}

/// 開いた区間での matview の列定義の重ね見（`Some(None)` は write txn に matview として無い）。
/// 区間が開いていない・Tx が触っていないキーは `None`（確定済みカタログを読む）。
pub(crate) fn overlay_matview_columns(
    storage: &Storage,
    name: &str,
) -> Option<Option<Vec<ColumnDef>>> {
    OVERLAY.with(|cell| {
        let guard = cell.borrow();
        let o = guard
            .as_ref()
            .filter(|o| o.storage_addr == addr_of(storage) && o.view_reads_open)?;
        o.matviews.get(name).cloned()
    })
}
