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
    /// `non_table_relations` を write txn から読んだか（未読なら存在判定は確定済みカタログへ任せる）。
    relations_scanned: bool,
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
}

thread_local! {
    static OVERLAY: RefCell<Option<Overlay>> = const { RefCell::new(None) };
}

/// [`Storage`] の同一性（アドレス）。重ね見の照合専用で、参照として使い直さない。
fn addr_of(storage: &Storage) -> usize {
    std::ptr::from_ref(storage) as usize
}

/// 文が未修飾の関係名を解決しうるか（字句解析の結果で判定する。先頭の語・コメント・空白・大文字小文字に依存しない）。
/// テーブル参照位置（`relation_name::relation_positions`。名前解決の存在判定が引く対象と同じ位置判定）に未修飾の識別子が
/// 1 つも無い文（Tx 制御・`SET`/`SHOW`・`SELECT 1`・完全修飾名だけの文）は偽で、非表の関係キーの収集を省く。
/// 字句解析に失敗する・判定できない形・`regclass` 等の型名を含む文は真（走査する側。名前解決の結果を変えない）。
pub(crate) fn statement_may_resolve_names(sql: &str) -> bool {
    use crate::sql::lexer::{tokenize, Token};
    let Ok(tokens) = tokenize(sql) else {
        return true;
    };
    let has_regtype = tokens
        .iter()
        .any(|t| matches!(t, Token::Ident(n) if n.to_ascii_lowercase().starts_with("reg")));
    if has_regtype {
        return true;
    }
    crate::sql::relation_name::relation_positions(&tokens)
        .positions
        .iter()
        .any(|p| matches!(tokens.get(p.index), Some(Token::Ident(_))))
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
        resolves_names: bool,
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
        let relations_scanned = resolves_names
            && (session.search_path_may_hold_tenant_schema() || session.search_path_hides_public());
        let non_table_relations = if relations_scanned {
            crate::catalog::non_table_relation_keys_in(write_txn)
                .map_err(crate::catalog::table_lookup_error)?
        } else {
            HashSet::new()
        };
        let prev = OVERLAY.with(|cell| {
            cell.borrow_mut().replace(Overlay {
                storage_addr: addr_of(storage),
                schemas,
                non_table_relations,
                relations_scanned,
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
        } else {
            OverlayRelation::AbsentFromWriteTxn
        }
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
