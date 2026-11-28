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
//! 安全性: 重ね見は張った `Storage`（永続側）にだけ効く（`Storage` の同一性をアドレスで照合する。
//! 一時表用の別 `Storage` へは効かない）。autocommit・DDL を積んでいない Tx では張らないため従来どおり。
//! 現スレッド専用で、RAII の drop で元へ戻す（大域状態ではない）。

use crate::catalog::TableSchema;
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
    /// write txn 上のビュー・matview・SEQUENCE のキー（Issue #3546。未修飾名の解決が、同じ Tx で作った
    /// 先順位の非表の関係を飛ばして後順位の同名表へ落ちないよう、存在判定だけに使う）。
    non_table_relations: HashSet<String>,
    /// `non_table_relations` のうち SEQUENCE のキーだけ（Issue #3608。SEQUENCE の未修飾名解決が、同名のビュー・
    /// matview・表を SEQUENCE と取り違えないための種別付きの集合）。
    sequences: HashSet<String>,
    /// `non_table_relations` を write txn から読んだか（未読なら存在判定は確定済みカタログへ任せる）。
    relations_scanned: bool,
    /// `sequences` を write txn から読んだか（Issue #3608）。関係名の位置が無い文（`SELECT nextval('t_id_seq')`・完全修飾
    /// `INSERT` の `nextval` 等）でも SEQUENCE の文字列引数の名前解決は走るため、`relations_scanned` とは独立に判定する。
    sequences_scanned: bool,
    /// `non_table_relations` を write txn から読んだか。`relations_scanned`（`search_path` の存在判定用）に加え、
    /// 結線済みの DROP を積んだ Tx（`dropped`）の名前を解決しうる文でも読む（Issue #3549。消えたビューの判定用）。
    /// 偽のとき `overlay_view_absent` は常に偽（従来どおり `0A000`。fail-closed）。
    non_table_scanned: bool,
}

/// [`overlay_relation`] の判定結果。
pub(crate) enum OverlayRelation {
    /// 重ね見が無い・別の `Storage`・関係の走査を省いた文: 確定済みカタログで判定する。
    Unknown,
    /// 同じ Tx で作った（または write txn に在る）関係。
    Present,
    /// 走査済みで、表の重ね見にも write txn のビュー・matview・SEQUENCE にも無い。確定済みカタログに
    /// 残るビュー・SEQUENCE は同じ Tx で削除済みなので、呼び出し元は確定済みカタログの**表だけ**を引く。
    AbsentFromWriteTxn,
    /// 走査済みで、表の重ね見が「同じ Tx で DROP 済み」（`Some(None)`）かつ write txn のビュー・matview・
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

/// 文が関係名の存在判定を引きうるか。名前解決（`search_path::resolve_path_refs`）と同じ字句解析（`tokenize_marked`）と
/// 同じ位置・名前の判定（`search_path::may_probe_relation_names`）を使い、自前の条件を持たない。字句解析に失敗する文は
/// 真（走査する側）。偽は、解決側が照会する関係名が 0 件と言い切れる文（Tx 制御・`SET`/`SHOW`・`SELECT 1`・完全修飾名だけの
/// 文など。先頭コメント・空白・大文字小文字は字句解析で吸収される）だけ。
pub(crate) fn statement_may_resolve_names(sql: &str) -> bool {
    match crate::sql::lexer::tokenize_marked(sql) {
        Ok(tokens) => crate::sql::search_path::may_probe_relation_names(&tokens),
        Err(_) => true,
    }
}

/// 文が関係を修飾の有無を問わず参照しうるか（Issue #3549。DROP 済みの Tx の非表キー走査の要否）。字句解析に失敗する文は真。
fn statement_may_reference_relations(sql: &str) -> bool {
    match crate::sql::lexer::tokenize_marked(sql) {
        Ok(tokens) => crate::sql::search_path::may_reference_relations(&tokens),
        Err(_) => true,
    }
}

/// 文が SEQUENCE の名前（`nextval`・`currval`・`setval` の文字列引数）を解決しうるか（Issue #3608）。
/// 字句を厳密に見ず、関数名の部分文字列（大文字小文字を無視）で安全側（偽陽性は走査が増えるだけ）に判定する。
fn statement_may_resolve_sequence_names(sql: &str) -> bool {
    let lower = sql.to_ascii_lowercase();
    lower.contains("nextval") || lower.contains("currval") || lower.contains("setval")
}

/// 重ね見の RAII ガード（drop で元の重ね見へ戻す）。
pub(crate) struct TxnCatalogOverlayScope {
    prev: Option<Overlay>,
}

impl TxnCatalogOverlayScope {
    /// `txn` が DDL を積んでいれば、変更した表（dirty）のスキーマを write txn から読んで現スレッドへ張る。
    /// 積んでいなければ `None`（何もしない）。読み取りの失敗は固定文言の内部エラー（fail-closed）。
    pub(crate) fn enter(
        storage: &Storage,
        txn: &SessionTransaction<'_>,
        session: &SessionState,
        sql: &str,
    ) -> Result<Option<Self>, SqlSurfaceError> {
        Self::enter_with(
            storage,
            txn,
            session,
            statement_may_resolve_names(sql),
            statement_may_reference_relations(sql),
            statement_may_resolve_sequence_names(sql),
        )
    }

    /// [`Self::enter`] の、SQL テキストを持たない入口用の版（拡張クエリの Bind・Describe・Execute。Issue #3551）。
    /// 文の字句を見て走査を省く判定ができないため、`search_path` の解決が走りうるセッションでは常に非表の関係の
    /// キーを走査する（安全側。走査量は write txn のカタログ規模に比例する）。
    pub(crate) fn enter_for_prepared(
        storage: &Storage,
        txn: &SessionTransaction<'_>,
        session: &SessionState,
    ) -> Result<Option<Self>, SqlSurfaceError> {
        Self::enter_with(storage, txn, session, true, true, true)
    }

    /// 重ね見を張る本体。`may_resolve_names` は文が関係名の存在判定を引きうるか
    /// （偽なら `search_path` 由来の非表の関係の走査を省く。[`statement_may_resolve_names`]）、
    /// `may_reference_relations` は文が関係を参照しうるか（DROP 済みの Tx の走査の要否。
    /// [`statement_may_reference_relations`]）。
    fn enter_with(
        storage: &Storage,
        txn: &SessionTransaction<'_>,
        session: &SessionState,
        may_resolve_names: bool,
        may_reference_relations: bool,
        may_resolve_sequences: bool,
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
        // 非表（ビュー・matview・SEQUENCE）の関係キーの収集は、カタログ規模に比例する。未修飾名の `search_path` 解決
        // （`core.rs::with_search_path_lookup`）が走りうるセッションの、名前を解決しうる文（Tx 制御・`SET`/`SHOW` 等
        // 以外）だけで行う。関係名ごとの点引きにするには write txn を解析経路の全呼び出しへ通す必要があり、受け皿は #3633。
        let relations_scanned = (session.search_path_may_hold_tenant_schema()
            || session.search_path_hides_public())
            && may_resolve_names;
        // Issue #3549: 結線済みの DROP を積んだ Tx は、消えたビューを `view_definition` が判定できるよう、名前を解決しうる
        // 文で非表の関係のキーも読む（走査の規模の点引き化は #3633）。
        let non_table_scanned = relations_scanned || (txn.ddl_dropped() && may_reference_relations);
        // Issue #3608: SEQUENCE の名前解決は関係名の有無と独立に走る。`search_path` の解決が走りうるセッションで、
        // SEQUENCE 名を解決しうる文なら SEQUENCE のキーも読む。
        let sequences_scanned = (session.search_path_may_hold_tenant_schema()
            || session.search_path_hides_public())
            && may_resolve_sequences;
        let (non_table_relations, sequences) = if non_table_scanned || sequences_scanned {
            let (mut rels, seqs) = crate::catalog::non_table_relation_keys_split_in(write_txn)
                .map_err(crate::catalog::table_lookup_error)?;
            rels.extend(seqs.iter().cloned());
            (rels, seqs)
        } else {
            (HashSet::new(), HashSet::new())
        };
        let prev = OVERLAY.with(|cell| {
            cell.borrow_mut().replace(Overlay {
                storage_addr: addr_of(storage),
                schemas,
                non_table_relations,
                sequences,
                relations_scanned,
                sequences_scanned,
                non_table_scanned,
            })
        });
        Ok(Some(Self { prev }))
    }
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

/// 未修飾名の解決が引く関係 `name` を、重ね見がどう見ているか（表はスキーマあり、ビュー・matview・SEQUENCE は
/// write txn のキーの有無。Issue #3546。`core.rs::with_search_path_lookup` の存在判定が使う）。
pub(crate) fn overlay_relation(storage: &Storage, name: &str) -> OverlayRelation {
    OVERLAY.with(|cell| {
        let guard = cell.borrow();
        let Some(overlay) = guard.as_ref() else {
            return OverlayRelation::Unknown;
        };
        if overlay.storage_addr != addr_of(storage) || !overlay.relations_scanned {
            return OverlayRelation::Unknown;
        }
        if matches!(overlay.schemas.get(name), Some(Some(_)))
            || overlay.non_table_relations.contains(name)
        {
            OverlayRelation::Present
        } else if matches!(overlay.schemas.get(name), Some(None)) {
            OverlayRelation::DroppedInWriteTxn
        } else {
            OverlayRelation::AbsentFromWriteTxn
        }
    })
}

/// 未修飾名の SEQUENCE の解決が引く `name` が、write txn の SEQUENCE として在るか（Issue #3608）。
/// 表・ビュー・matview は SEQUENCE ではないため見ない（確定済みカタログ側の `sequence_exists_in` と同じ
/// 「SEQUENCE のみ」の判定にそろえる）。在るときだけ `Present`、それ以外は `Unknown`（確定済みカタログへ任せる）。
pub(crate) fn overlay_sequence(storage: &Storage, name: &str) -> OverlayRelation {
    OVERLAY.with(|cell| {
        let guard = cell.borrow();
        match guard.as_ref() {
            Some(o)
                if o.storage_addr == addr_of(storage)
                    && o.sequences_scanned
                    && o.sequences.contains(name) =>
            {
                OverlayRelation::Present
            }
            _ => OverlayRelation::Unknown,
        }
    })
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
            && !matches!(overlay.schemas.get(name), Some(Some(_)))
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
