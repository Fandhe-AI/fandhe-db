//! セッション単位の一時カタログと、一時表を永続表より先に解決する名前解決層
//! （TABLE-44・Issue #1681。親 #1680 の TEMP TABLE 系列の土台）。
//!
//! - `SessionTempCatalog`: 接続ごとの一時表のスキーマ台帳。[`crate::sql::mode::SessionState`] が
//!   保持するため、他接続・他テナントへ漏れる経路は構造上存在しない。永続化しない。行データは
//!   持たない（行は `temp_rows` の行ストアが持つ）。
//! - `SessionRelationLookup`: 修飾なしの名前を「一時カタログ → 永続カタログ」の順に解決する。
//!   `sql::allowlist::TableLookup` を包むラッパーで、trait 自体は変更しない。呼び出し元は
//!   `core.rs` の `EngineCore::parse_tokens_in`。
//! - `tokens_reference_temp`: トークン列が一時表の名前を参照しうるかの保守的な判定。カタログを
//!   引かない文（DROP・ALTER・CREATE INDEX 等）や永続ビュー本文の再検証も覆う。
//!
//! 一時表だけを参照する文（`INSERT`／`UPDATE`／`DELETE`／`TRUNCATE`／読み取り系／索引 DDL）は
//! 一時コア（`sql::temp_rows`）で実行する。一時表と永続の関係（表・ビュー）を 1 文で混ぜる文、
//! および振り分け対象外の文種で一時表の名前が現れる文は `0A000` で拒否する（fail-closed。同名の
//! **永続表**へ黙って作用しないため）。一時カタログが空のセッションでは何もしない。判定は
//! `core/temp_route.rs`。`pg_temp.<名前>` の修飾名は未結線で、一時表は `search_path` に関わらず
//! 先頭で解決する。

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::catalog::TableSchema;
use crate::sql::allowlist::{SqlSurfaceError, TableLookup, TempOnCommit};
use crate::sql::lexer::Token;
use crate::sql::temp_oid::{OidBlock, SessionOidAllocator};

/// 1 セッションに登録できる一時表の数の既定上限（TABLE-44 (6)）。スキーマ 1 件は小さいが、
/// `SessionState` は BEGIN／メッセージ単位で `clone` されるため無制限にはしない。
/// 通常の利用（作業用の数表）には十分で、暴走したクライアントによる確保を抑える値とする。
#[cfg(test)]
pub(crate) const DEFAULT_MAX_TEMP_TABLES_PER_SESSION: usize = 64;

/// 一時表のプロセス内で一意な識別子。永続化しない（再起動で採番し直す）。
/// 同名の再作成を区別するために登録ごとに採番する。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct TempRelationId(u64);

static NEXT_TEMP_RELATION_ID: AtomicU64 = AtomicU64::new(1);

/// 一時カタログの変更ごとに進むプロセス全体で単調なカタログ世代
/// （[`SessionTempCatalog::epoch`]）の採番元。0 は採番されない（「未設定」の予約値）。
static NEXT_TEMP_CATALOG_EPOCH: AtomicU64 = AtomicU64::new(1);

/// 次のカタログ世代を採番する。`u64` が尽きた場合は `None`。
fn next_catalog_epoch() -> Option<u64> {
    NEXT_TEMP_CATALOG_EPOCH
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
        .ok()
}

/// 次の識別子を採番する。`u64` が尽きた場合は `Internal`（fail-closed。到達しない想定）。
fn next_temp_relation_id() -> Result<TempRelationId, SqlSurfaceError> {
    let id = NEXT_TEMP_RELATION_ID
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
        .map_err(|_| SqlSurfaceError::Internal {
            detail: "temporary relation id space exhausted".to_string(),
        })?;
    Ok(TempRelationId(id))
}

/// 一時表とその従属物のセッション内 OID（`sql::temp_oid`）。行型・配列型は作らないため持たない。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TempRelationOids {
    pub(crate) relation: u32,
    /// 制約名と OID（PRIMARY KEY、UNIQUE（宣言順）、CHECK（宣言順）の順）。
    pub(crate) constraints: Vec<(String, u32)>,
    /// PRIMARY KEY・UNIQUE を裏付ける索引の OID（制約ごとに 1 つ。制約と同じ順）。
    pub(crate) constraint_indexes: Vec<(String, u32)>,
    /// `DEFAULT` を持つ列の（列名, OID）（列順）。
    pub(crate) defaults: Vec<(String, u32)>,
    /// 明示の `CREATE INDEX` で作った索引（索引名 → OID）。
    pub(crate) indexes: BTreeMap<String, u32>,
}

/// 1 回の `CREATE TEMP TABLE` が払い出す OID の数（表 + 制約・裏付け索引・既定値）。
/// 範囲外に溢れる場合は固定文言の `54000`。
pub(crate) fn oid_demand(schema: &TableSchema) -> Result<u32, SqlSurfaceError> {
    let pk = u32::from(schema.primary_key().is_some());
    let uniques = schema.unique_constraints().len();
    let checks = schema.checks().len();
    let defaults = schema
        .columns
        .iter()
        .filter(|c| c.default_expr.is_some())
        .count();
    let total = (pk + pk)
        .checked_add(u32::try_from(uniques.saturating_mul(2)).unwrap_or(u32::MAX))
        .and_then(|n| n.checked_add(u32::try_from(checks).unwrap_or(u32::MAX)))
        .and_then(|n| n.checked_add(u32::try_from(defaults).unwrap_or(u32::MAX)))
        .and_then(|n| n.checked_add(1));
    total.ok_or_else(|| {
        SqlSurfaceError::payload_too_large(crate::sql::temp_oid::SESSION_OID_EXHAUSTED)
    })
}

/// 確保済みのブロックから、[`oid_demand`] と同じ並びで OID を割り当てる。
fn assign_oids(
    schema: &TableSchema,
    mut block: OidBlock,
) -> Result<TempRelationOids, SqlSurfaceError> {
    let mut oids = TempRelationOids {
        relation: block.take()?,
        ..TempRelationOids::default()
    };
    if let Some(name) = schema.primary_key_constraint_name_effective() {
        oids.constraints.push((name.clone(), block.take()?));
        oids.constraint_indexes.push((name, block.take()?));
    }
    for u in schema.unique_constraints() {
        oids.constraints.push((u.name().to_string(), block.take()?));
        oids.constraint_indexes
            .push((u.name().to_string(), block.take()?));
    }
    for c in schema.checks() {
        oids.constraints.push((c.name.clone(), block.take()?));
    }
    for col in schema.columns.iter().filter(|c| c.default_expr.is_some()) {
        oids.defaults.push((col.name.clone(), block.take()?));
    }
    Ok(oids)
}

/// 一時カタログの 1 エントリ。スキーマは `Arc` 共有（`SessionState` の `clone` を安く保つ）。
#[derive(Debug, Clone)]
pub(crate) struct TempTableEntry {
    pub(crate) id: TempRelationId,
    pub(crate) schema: Arc<TableSchema>,
    /// `ON COMMIT` の動作（TABLE-44・Issue #1683）。commit フック
    /// （`SessionState::apply_temp_on_commit`）が読む。
    pub(crate) on_commit: TempOnCommit,
    /// 表と従属物のセッション内 OID。エントリと一緒に消えるが、払い出した値は再利用しない。
    pub(crate) oids: TempRelationOids,
}

/// セッション単位の一時カタログ（モジュールドキュメント参照）。
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionTempCatalog {
    tables: BTreeMap<String, TempTableEntry>,
    /// 変更（登録・削除・索引 DDL）のたびにプロセス全体で単調に増える採番から新しい値を取る。
    /// ROLLBACK によるカタログの復元では値も一緒に戻るため、値が等しいことはカタログの状態が
    /// 同じであることを意味する。準備済み文の陳腐化検出（`ParsedSql::SessionRouted`）が使う。
    epoch: u64,
    /// セッション内 OID の払い出し器。`Clone` で共有するため、BEGIN・SAVEPOINT の複製や
    /// ROLLBACK の復元で値が戻らない（`sql::temp_oid`）。
    oids: SessionOidAllocator,
}

impl SessionTempCatalog {
    /// 払い出し器を差し替える（枯渇の試験用）。
    #[cfg(test)]
    pub(crate) fn set_oid_allocator_for_test(&mut self, oids: SessionOidAllocator) {
        self.oids = oids;
    }

    /// セッション内 OID の払い出し器。
    pub(crate) fn oid_allocator(&self) -> &SessionOidAllocator {
        &self.oids
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.tables.len()
    }

    /// 現在のカタログ世代（構造体ドキュメント参照）。
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// カタログの内容は変えずに世代だけを進める（一時表の索引 DDL など、既存の準備済み文の
    /// 前提が変わる変更の後に呼ぶ）。
    pub(crate) fn bump_epoch(&mut self) -> Result<(), SqlSurfaceError> {
        self.epoch = next_catalog_epoch().ok_or_else(|| SqlSurfaceError::Internal {
            detail: "temporary catalog epoch space exhausted".to_string(),
        })?;
        Ok(())
    }

    pub(crate) fn get(&self, name: &str) -> Option<&TempTableEntry> {
        self.tables.get(name)
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.tables.contains_key(name)
    }

    /// 登録名を決定的な（辞書）順で返す。
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.tables.keys().map(String::as_str)
    }

    /// 一時表を登録する。OID は内部で払い出す（[`Self::register_with_oids`] の薄い包み）。
    #[cfg(test)]
    pub(crate) fn register(
        &mut self,
        schema: TableSchema,
        on_commit: TempOnCommit,
        max_tables: usize,
    ) -> Result<TempRelationId, SqlSurfaceError> {
        self.check_registrable(&schema, max_tables)?;
        let block = self.oids.reserve(oid_demand(&schema)?)?;
        self.insert_entry(schema, on_commit, block)
    }

    /// 払い出し済みの OID ブロック（[`oid_demand`] の個数）で一時表を登録する。
    pub(crate) fn register_with_oids(
        &mut self,
        schema: TableSchema,
        on_commit: TempOnCommit,
        max_tables: usize,
        block: OidBlock,
    ) -> Result<TempRelationId, SqlSurfaceError> {
        self.check_registrable(&schema, max_tables)?;
        self.insert_entry(schema, on_commit, block)
    }

    /// 識別子は永続の `CREATE TABLE` と同じ検証（`validate_identifier`）、同名の重複は
    /// `42P07`、上限超過は `54000`（確保の前に拒否する）。
    fn check_registrable(
        &self,
        schema: &TableSchema,
        max_tables: usize,
    ) -> Result<(), SqlSurfaceError> {
        crate::catalog::validate_identifier(&schema.name)
            .map_err(crate::catalog::table_lookup_error)?;
        if self.tables.contains_key(&schema.name) {
            return Err(SqlSurfaceError::duplicate_table(schema.name.clone()));
        }
        if self.tables.len() >= max_tables {
            return Err(SqlSurfaceError::payload_too_large(
                "too many temporary tables in this session",
            ));
        }
        Ok(())
    }

    fn insert_entry(
        &mut self,
        schema: TableSchema,
        on_commit: TempOnCommit,
        block: OidBlock,
    ) -> Result<TempRelationId, SqlSurfaceError> {
        let oids = assign_oids(&schema, block)?;
        let id = next_temp_relation_id()?;
        self.bump_epoch()?;
        let name = schema.name.clone();
        self.tables.insert(
            name,
            TempTableEntry {
                id,
                schema: Arc::new(schema),
                on_commit,
                oids,
            },
        );
        Ok(id)
    }

    /// 明示の `CREATE INDEX` で払い出した索引の OID を表のエントリへ記録する。
    /// 一意索引が UNIQUE 制約へ展開される場合は、同名の制約の OID（`constraint_oid`）も記録する。
    /// 表が見つからないときは `Internal`（fail-closed。黙って捨てない）。
    pub(crate) fn attach_index_oid(
        &mut self,
        table: &str,
        index: &str,
        oid: u32,
        constraint_oid: Option<u32>,
    ) -> Result<(), SqlSurfaceError> {
        let entry = self
            .tables
            .get_mut(table)
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "temporary table entry missing while recording index oid".to_string(),
            })?;
        entry.oids.indexes.insert(index.to_string(), oid);
        if let Some(c) = constraint_oid {
            entry.oids.constraints.push((index.to_string(), c));
        }
        Ok(())
    }

    /// `DROP INDEX` された索引の記録（展開された同名の UNIQUE 制約の記録を含む）を外す
    /// （払い出した値は戻さない）。
    pub(crate) fn detach_index_oid(&mut self, index: &str) {
        for entry in self.tables.values_mut() {
            if entry.oids.indexes.remove(index).is_some() {
                entry.oids.constraints.retain(|(n, _)| n != index);
            }
        }
    }

    /// `CREATE INDEX` の `table` に対する記録済みの表があるか。
    pub(crate) fn has_table(&self, table: &str) -> bool {
        self.tables.contains_key(table)
    }

    /// 全エントリを取り除く（`DISCARD ALL`。Issue #3545）。1 件でもあれば世代を進める（尽きたら 0 にして
    /// 陳腐化側＝fail-closed に倒す。[`Self::remove`] と同じ）。OID の払い出し器は維持する（値を再利用しない）。
    /// 呼び出し元は先に行ストアの実体を消しておく。
    pub(crate) fn clear_all(&mut self) {
        if !self.tables.is_empty() {
            self.tables.clear();
            self.epoch = next_catalog_epoch().unwrap_or(0);
        }
    }

    /// 一時表を取り除き、その識別子を返す（無ければ `None`）。呼び出し元（#1683 の DROP）は
    /// 返った識別子で行ストアの `drop_relation` を呼び、行領域を解放する。
    pub(crate) fn remove(&mut self, name: &str) -> Option<TempRelationId> {
        let removed = self.tables.remove(name).map(|e| e.id);
        if removed.is_some() {
            // 世代が尽きた場合は 0 にする（0 は採番されないため、どの準備済み文の世代とも
            // 一致せず陳腐化として拒否される側＝fail-closed）。
            self.epoch = next_catalog_epoch().unwrap_or(0);
        }
        removed
    }
}

/// parse 中に引かれた永続の関係 1 つ。
#[derive(Debug)]
pub(crate) struct RecordedRelation {
    name: String,
    /// 外側の文が直接解決したか（ビューの展開中に引かれただけなら偽）。
    direct: bool,
    /// ビューなら、解析が展開した定義。明示 Tx の解析は最新と `BEGIN` の時点の両方で展開しうるので、違う定義は全部残す。
    views: Vec<crate::catalog::ViewDef>,
}

/// 解析が展開したビュー（内側のビューを含む）の名前と定義。権限ゲートが、カタログの今の定義と違えば両方を判定するために使う。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExpandedView {
    pub(crate) name: String,
    pub(crate) def: crate::catalog::ViewDef,
}

/// parse 中に引かれた関係の種類の記録（[`SessionRelationLookup`] の記録先）。一時表に当たったか、
/// 永続の関係（表・ビュー）に当たったかを別々に持つ。
#[derive(Debug, Default)]
pub(crate) struct RelationHits {
    temp: Cell<bool>,
    persistent: Cell<bool>,
    /// parse 中に永続カタログで実在すると確認できた relation 名（表・ビューの照会が肯定で返った名前）。
    /// 読み取り権限ゲート（`sql::privilege_gate::read`）が、ACL 照会の時点で見つからない名前を
    /// 「解析後に消えた参照先」として拒否する根拠に使う（重複なし。件数は実在する relation 数で抑えられる）。
    names: RefCell<Vec<RecordedRelation>>,
    /// 解析が関係のカタログを 1 度でも引いたか（見つからなかった照会・一時表への照会も含む）。偽のまま失敗した解析の誤りは、
    /// 文の字句だけで決まる（`core::failed_parse_gate` が構文の誤りを見分けるために使う）。
    consulted: Cell<bool>,
    /// 実行しない本文の定義（[`Self::supersede_views`]）。
    superseded: RefCell<Vec<ExpandedView>>,
}

impl RelationHits {
    /// 関係のカタログを引いたか。
    pub(crate) fn consulted(&self) -> bool {
        self.consulted.get()
    }

    /// この記録を渡さずに関係を引く処理の前に呼び、「引いた」側へ倒す（引いていないと誤って判定させない）。
    pub(crate) fn mark_consulted(&self) {
        self.consulted.set(true);
    }

    /// 外側の文が直接解決した relation 名の複製（ビューの展開中に引かれた基底表などは含めない）。権限検査の
    /// 対象はこれだけで、展開中の relation はビューの所有者の権限で判定する（`sql::privilege_gate::view_body`）。
    pub(crate) fn recorded_names(&self) -> Vec<String> {
        self.names
            .borrow()
            .iter()
            .filter(|r| r.direct)
            .map(|r| r.name.clone())
            .collect()
    }

    /// 解析が展開したビュー（直接参照したものと、その内側のもの）。権限の判定に使い、実行しない本文の定義も含む。
    pub(crate) fn expanded_views(&self) -> Vec<ExpandedView> {
        let mut views = self.runnable_views();
        for v in self.superseded.borrow().iter() {
            if !views.contains(v) {
                views.push(v.clone());
            }
        }
        views
    }

    /// 実行する本文の定義。同じビューを違う定義で展開していれば全部返す（占有の後の照合は、全部が今の定義と
    /// 一致するときだけ通す）。
    pub(crate) fn runnable_views(&self) -> Vec<ExpandedView> {
        self.names
            .borrow()
            .iter()
            .flat_map(|r| {
                r.views.iter().map(|def| ExpandedView {
                    name: r.name.clone(),
                    def: def.clone(),
                })
            })
            .collect()
    }

    /// 実行しない本文の定義（[`Self::supersede_views`] が移したもの）。
    pub(crate) fn superseded_views(&self) -> Vec<ExpandedView> {
        self.superseded.borrow().clone()
    }

    /// 別に取った記録 `other` の、永続の関係に当たった印と名前・展開したビューの定義を引き継ぐ（一時表に当たった印は
    /// 引き継がない）。
    pub(crate) fn absorb_persistent(&self, other: &Self) {
        self.persistent
            .set(self.persistent.get() || other.persistent.get());
        for r in other.names.borrow().iter() {
            self.record(&r.name, r.direct, &r.views);
        }
        self.superseded
            .borrow_mut()
            .extend(other.superseded.borrow().iter().cloned());
    }

    /// 永続の関係 `name` を記録する。`views` は、解析が展開したビューの定義。
    fn record(&self, name: &str, direct: bool, views: &[crate::catalog::ViewDef]) {
        let mut names = self.names.borrow_mut();
        match names.iter_mut().find(|r| r.name == name) {
            Some(entry) => {
                // 直接参照でも引かれた名前は、展開中にも引かれていても直接参照として扱う。
                entry.direct |= direct;
                for def in views {
                    if !entry.views.contains(def) {
                        entry.views.push(def.clone());
                    }
                }
            }
            None => names.push(RecordedRelation {
                name: name.to_string(),
                direct,
                views: views.to_vec(),
            }),
        }
    }

    /// 記録した定義を、実行しない本文のものに移す。
    pub(crate) fn supersede_views(&self) {
        let mut superseded = self.superseded.borrow_mut();
        for r in self.names.borrow_mut().iter_mut() {
            for def in std::mem::take(&mut r.views) {
                let name = r.name.clone();
                superseded.push(ExpandedView { name, def });
            }
        }
    }

    pub(crate) fn temp_hit(&self) -> bool {
        self.temp.get()
    }

    pub(crate) fn persistent_hit(&self) -> bool {
        self.persistent.get()
    }

    pub(crate) fn temp_cell(&self) -> &Cell<bool> {
        &self.temp
    }

    pub(crate) fn persistent_cell(&self) -> &Cell<bool> {
        &self.persistent
    }
}

/// 内側の照会口を持つ。関係を引くための取り出しは、必ず引いた印を付ける。
mod recorded {
    use super::{RelationHits, TableLookup};

    pub(super) struct RecordedCatalog<'a, L: ?Sized> {
        inner: &'a L,
        record: Option<&'a RelationHits>,
    }

    impl<'a, L: TableLookup + ?Sized> RecordedCatalog<'a, L> {
        pub(super) fn new(inner: &'a L) -> Self {
            Self {
                inner,
                record: None,
            }
        }

        pub(super) fn record_into(&mut self, record: &'a RelationHits) {
            self.record = Some(record);
        }

        pub(super) fn record(&self) -> Option<&'a RelationHits> {
            self.record
        }

        /// 関係を引くための照会口。取り出した時点で「引いた」と記録する。
        pub(super) fn catalog(&self) -> &'a L {
            if let Some(record) = self.record {
                record.mark_consulted();
            }
            self.inner
        }

        /// ビューの展開の深さの受け渡しだけに使う照会口（関係は引かない）。
        pub(super) fn depth_only(&self) -> &'a L {
            self.inner
        }
    }
}

/// `TableLookup` を一時カタログ優先で包むラッパー。一時表の名前は永続の表・ビューを
/// 隠す。一時カタログが空なら完全な素通し。一時表に当たったことを `hit` に、永続の関係
/// （表・ビュー）に当たったことを `persistent_hit`（[`Self::with_persistent_hit`] で指定した
/// 場合）に記録する。両方が立った文は一時表と永続の関係を混ぜており、`0A000` で拒否する
/// （2 つのストアを 1 つの読み取り元で扱えないため）。
pub(crate) struct SessionRelationLookup<'a, L: TableLookup + ?Sized> {
    inner: recorded::RecordedCatalog<'a, L>,
    temp: &'a SessionTempCatalog,
    hit: &'a Cell<bool>,
    persistent_hit: Option<&'a Cell<bool>>,
    /// ビューの展開中の深さ（0 が外側の文の直接参照）。
    expansion_depth: Cell<usize>,
}

impl<'a, L: TableLookup + ?Sized> SessionRelationLookup<'a, L> {
    pub(crate) fn new(inner: &'a L, temp: &'a SessionTempCatalog, hit: &'a Cell<bool>) -> Self {
        Self {
            inner: recorded::RecordedCatalog::new(inner),
            temp,
            hit,
            persistent_hit: None,
            expansion_depth: Cell::new(0),
        }
    }

    /// 永続の関係に当たったことの記録先を指定する。
    #[must_use]
    pub(crate) fn with_persistent_hit(mut self, persistent_hit: &'a Cell<bool>) -> Self {
        self.persistent_hit = Some(persistent_hit);
        self
    }

    /// 永続の関係の名前と、カタログを引いた印の記録先を指定する（権限ゲートの「解析後に消えた参照先」の検出と、
    /// 失敗した解析の判定用）。
    #[must_use]
    pub(crate) fn with_recorded_names(mut self, record: &'a RelationHits) -> Self {
        self.inner.record_into(record);
        self
    }

    fn note_persistent(&self, name: &str) {
        self.note(name, &[]);
    }

    fn note(&self, name: &str, views: &[crate::catalog::ViewDef]) {
        if let Some(cell) = self.persistent_hit {
            cell.set(true);
        }
        if let Some(record) = self.inner.record() {
            record.record(name, self.expansion_depth.get() == 0, views);
        }
    }

    /// 一時表の照会。見つかれば永続のカタログは引かないので、引いた印はここでも付ける。
    fn temp_entry(&self, name: &str) -> Option<&'a TempTableEntry> {
        if let Some(record) = self.inner.record() {
            record.mark_consulted();
        }
        let entry = self.temp.get(name)?;
        self.hit.set(true);
        Some(entry)
    }
}

impl<L: TableLookup + ?Sized> TableLookup for SessionRelationLookup<'_, L> {
    fn table_exists(&self, name: &str) -> Result<bool, SqlSurfaceError> {
        if self.temp_entry(name).is_some() {
            return Ok(true);
        }
        let exists = self.inner.catalog().table_exists(name)?;
        if exists {
            self.note_persistent(name);
        }
        Ok(exists)
    }

    fn view_definition(
        &self,
        name: &str,
    ) -> Result<Option<crate::catalog::ViewDef>, SqlSurfaceError> {
        if self.temp_entry(name).is_some() {
            // 一時表は同名の永続ビューを隠す。
            return Ok(None);
        }
        let view = self.inner.catalog().view_definition(name)?;
        if let Some(def) = &view {
            // 永続ビューの本文は、この一時カタログ優先の lookup で再検証される。本文が一時表と
            // 同名の永続表を指していると一時表に解決されうるため、ビューに当たった時点で
            // 「永続の関係に当たった」と記録し、本文が一時表を引いた場合は混在として拒否させる
            // （永続ビューが一時表を読む fail-open を作らない）。
            self.note(name, std::slice::from_ref(def));
        }
        Ok(view)
    }

    fn table_columns(&self, name: &str) -> Result<Option<Vec<String>>, SqlSurfaceError> {
        if let Some(entry) = self.temp_entry(name) {
            return Ok(Some(crate::catalog::lookup_columns_of(&entry.schema)));
        }
        let columns = self.inner.catalog().table_columns(name)?;
        if columns.is_some() {
            self.note_persistent(name);
        }
        Ok(columns)
    }

    fn table_star_columns(&self, name: &str) -> Result<Option<Vec<String>>, SqlSurfaceError> {
        if let Some(entry) = self.temp_entry(name) {
            return Ok(Some(crate::catalog::lookup_star_columns_of(&entry.schema)));
        }
        let columns = self.inner.catalog().table_star_columns(name)?;
        if columns.is_some() {
            self.note_persistent(name);
        }
        Ok(columns)
    }

    fn table_is_allocated(&self, name: &str) -> Result<bool, SqlSurfaceError> {
        if let Some(entry) = self.temp_entry(name) {
            return Ok(entry.schema.is_allocated());
        }
        let allocated = self.inner.catalog().table_is_allocated(name)?;
        if allocated {
            self.note_persistent(name);
        }
        Ok(allocated)
    }

    fn table_has_non_byte_collation(&self, name: &str) -> Result<bool, SqlSurfaceError> {
        if let Some(entry) = self.temp_entry(name) {
            return Ok(crate::catalog::schema_has_non_byte_collation(&entry.schema));
        }
        self.inner.catalog().table_has_non_byte_collation(name)
    }

    fn table_materialization_hazards(
        &self,
        name: &str,
    ) -> Result<crate::catalog::TableMaterializationHazards, SqlSurfaceError> {
        // 具体化 CTE の外側解決（Issue #1860）が VECTOR/ARRAY 列・実 id 併存のフォールバックを
        // 判定できるよう、一時表は自身のスキーマから、それ以外は内側 lookup へ委譲する。
        if let Some(entry) = self.temp_entry(name) {
            return Ok(crate::catalog::schema_materialization_hazards(
                &entry.schema,
            ));
        }
        self.inner.catalog().table_materialization_hazards(name)
    }

    fn buffered_depth(&self) -> usize {
        self.inner.depth_only().buffered_depth()
    }

    fn enter_view_expansion(&self) {
        self.expansion_depth
            .set(self.expansion_depth.get().saturating_add(1));
        self.inner.depth_only().enter_view_expansion();
    }

    fn leave_view_expansion(&self) {
        self.expansion_depth
            .set(self.expansion_depth.get().saturating_sub(1));
        self.inner.depth_only().leave_view_expansion();
    }

    fn materialized_view_columns(
        &self,
        name: &str,
    ) -> Result<Option<Vec<crate::catalog::ColumnDef>>, SqlSurfaceError> {
        if self.temp_entry(name).is_some() {
            // 一時表は同名の永続 matview を隠す。
            return Ok(None);
        }
        let columns = self.inner.catalog().materialized_view_columns(name)?;
        if columns.is_some() {
            // matview も表・ビューと同じく実在を確認した参照先として記録する（Parse 後に DROP された
            // matview を権限ゲートが「誤分類」として読み飛ばさない。Issue #1967）。
            self.note_persistent(name);
        }
        Ok(columns)
    }
}

/// `SET`／`RESET`／`SHOW` の対象が `search_path` か（先頭 3 トークンの構造だけで判定する）。
fn is_search_path_statement(tokens: &[Token]) -> bool {
    let word = |i: usize, k: &str| matches!(tokens.get(i), Some(Token::Ident(w)) if w.eq_ignore_ascii_case(k));
    (word(0, "SET") || word(0, "RESET") || word(0, "SHOW"))
        && (word(1, "search_path")
            || ((word(1, "SESSION") || word(1, "LOCAL")) && word(2, "search_path")))
}

/// トークン列に、一時表の名前と ASCII 大小無視で一致する識別子があるか。一時カタログが空なら常に `false`。
///
/// 過大一致がありうる。DDL 済みの Tx の `COPY`（`CopyTarget::of_sql`）は一致した文を一時表の経路へ通すため、
/// 後段の `begin_copy_temp` が一時コアで検証して永続表を拒否することに依存する。
pub(crate) fn tokens_reference_temp(tokens: &[Token], catalog: &SessionTempCatalog) -> bool {
    if catalog.is_empty() {
        return false;
    }
    // `SET`／`RESET`／`SHOW [SESSION|LOCAL] search_path` の値は SCHEMA 名で関係名ではない。
    // 一時表と同名の要素（や `set`・`to`）で誤って一時表参照と判定しない（TABLE-27・Issue #1715）。
    if is_search_path_statement(tokens) {
        return false;
    }
    tokens.iter().any(|t| match t {
        Token::Ident(s) | Token::QuotedBoolWord(s) | Token::QuotedNull(s) => {
            catalog.names().any(|n| n.eq_ignore_ascii_case(s))
        }
        _ => false,
    })
}

/// `public.<一時表の名前>` を含む文を拒否する（TABLE-27・Issue #1714）。`public.` で修飾した名前は
/// 永続側の関係を指すが、解決後は未修飾名と同一になり一時表（検索順で優先）に当たってしまう。
/// `DROP TABLE public.t` が一時表を落とす等の取り違えを避けるため、解決より前に固定の `0A000`
/// （[`temp_table_unsupported`]）で拒否する（fail-closed）。一時カタログが空なら常に `Ok`。
pub(crate) fn reject_public_qualified_temp(
    tokens: &[Token],
    catalog: &SessionTempCatalog,
) -> Result<(), SqlSurfaceError> {
    if catalog.is_empty() {
        return Ok(());
    }
    // 列修飾（`public.name` を別名 `public` の列参照として使う等）を誤って拒否しないよう、
    // 名前解決と同じ表参照位置の判定（`rewrite_relation_names`）で `public.<表名>` と確認できた
    // ものだけを照合する。解決エラーは後続の parse が同じ入力で返すため、ここでは拒否しない。
    let has_public = tokens.iter().any(|t| {
        matches!(t, Token::QualifiedIdent { qualifier, .. } if qualifier.eq_ignore_ascii_case("public"))
    });
    if !has_public {
        return Ok(());
    }
    let mut resolved = tokens.to_vec();
    let Ok(rewritten) = crate::sql::relation_name::rewrite_relation_names(&mut resolved, None)
    else {
        return Ok(());
    };
    let public_names = rewritten.public_names;
    let hit = public_names
        .iter()
        .any(|p| catalog.names().any(|n| n.eq_ignore_ascii_case(p)));
    if hit {
        return Err(temp_table_unsupported());
    }
    Ok(())
}

/// Parse 時に `public.` 修飾を解決済みの表名（[`crate::sql::relation_name::rewrite_relation_names`]
/// の戻り値）が、現在の一時表と衝突するなら固定の `0A000` で拒否する。準備済み文は Parse 後に
/// 同名の一時表が作られうるため、Bind・Describe の段で再検査する（fail-closed）。
pub(crate) fn reject_public_names_temp(
    public_names: &[String],
    catalog: &SessionTempCatalog,
) -> Result<(), SqlSurfaceError> {
    if public_names.is_empty() || catalog.is_empty() {
        return Ok(());
    }
    let hit = public_names
        .iter()
        .any(|p| catalog.names().any(|n| n.eq_ignore_ascii_case(p)));
    if hit {
        return Err(temp_table_unsupported());
    }
    Ok(())
}

/// 一時表を扱えない文（混在・対象外の文種）に返す固定の拒否（`0A000`）。永続側の表の存否を
/// 含まない固定文言で、存在オラクルにならない。
pub(crate) fn temp_table_unsupported() -> SqlSurfaceError {
    SqlSurfaceError::feature_not_supported("this statement is not supported on temporary tables")
}

/// 陳腐化した準備済み文（一時カタログが変わった後に実行された）に返す固定の拒否（`0A000`）。
pub(crate) fn temp_statement_stale() -> SqlSurfaceError {
    SqlSurfaceError::feature_not_supported(
        "the temporary table definitions changed since this statement was prepared",
    )
}
