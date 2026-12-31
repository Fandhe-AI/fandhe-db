//! MATERIALIZED VIEW のカタログ定義と文脈単位の実体ストア（TABLE-42 (2)）。
//!
//! 役割: matview を、通常のビュー（`VIEWS_TABLE`）とは別の専用カタログ表 [`MATERIALIZED_VIEWS_TABLE`] に
//! 保持し、問い合わせ結果の実体を文脈（[`PolicyContext`]）ごとに redb 上へ確保する。PostgreSQL は 1 つの
//! 実体を全読者へ返すが、本 DB は行単位のテナント境界を保つため、実体を文脈キー（[`ContextKey`]）で分ける。
//!
//! 世代と版: 定義 blob（形式 v2）は実体の系列の識別子（世代）と世代の中の更新番号（版）を固定位置に持つ（[`lineage`]。
//! Issue #3936）。値は利用者へ返さず、`MaterializedViewDef` にも載せない。実体（メタ・行表）の置き場所は
//! 世代で決まり（[`entity_location`]。Issue #3937）、読み取りは定義の現行の世代のキーだけを読む。`populated` が偽・
//! 世代が違う・世代 0（旧形式）の実体は、物理的に残っていても読まない。
//!
//! 専用表の理由: `VIEWS_TABLE` の読み手は「その場で展開できるビュー」を前提にするため、混ぜると未実体化の
//! matview がビューとして展開される。専用表なら既存の読み手には存在しない名前（`42P01`）に見え fail-closed を
//! 保てる。名前空間の衝突検査は呼び出し元（`catalog.rs` の各 DDL）が [`Storage`] の write txn 内で併記する。
//!
//! 索引: matview への `CREATE [UNIQUE] INDEX` は `INDEX_CATALOG_TABLE` へ `IndexDef { table: <matview 名> }` として
//! 宣言するだけで物理構造は持たない（読み取りは実体全体を外側処理に渡すため結果は変わらない）。UNIQUE は文脈
//! （[`ContextKey`]）ごとに強制する（NULL は distinct）。強制箇所は `CREATE UNIQUE INDEX` 時の既存実体の走査と
//! 書き込みプリミティブ（[`write_entities_in_txn`]・[`write_context_entity_in_txn`]）の 2 つ。重複時の
//! `UniqueConstraintViolation` はテナント・値・件数を含まない固定文言。
//!
//! 一意性の有効性: 索引宣言は全文脈で共有するが実体は文脈ごとなので、「文脈 × UNIQUE 索引」ごとの有効／無効は
//! 別表の永続状態として持つ（[`unique_validity`]。Issue #3858）。メタの全削除・文脈単位の実体の書き込み・DROP INDEX が
//! 同じ txn で消去し、状態が実体・宣言より長生きしない。欠落・破損はすべて無効と読む（fail-closed）。
//!
//! 実体化待ちの印: 他文脈の実体化ジョブの起点になる耐久的な記録を、別表の永続状態として持つ
//! （[`materialization_marks`]。Issue #3939）。読み取り（[`read_materialized_view_in`]）は印を参照しない。
//!
//! 掃除要求: DROP・`WITH NO DATA` が無効にした（名前・世代）を、実体を消さずに残す耐久的な記録を別表に持つ
//! （[`cleanup_requests`]。Issue #3946）。整合検査は要求のある世代の実体・印を孤児として報告しない。
//!
//! テナント境界（P0）: 実体の読み取りは、渡された `&PolicyContext` から導いたキーに完全一致する実体だけを返す。
//! 「全文脈を読む」API は作らない。キーには許可可視性の集合も含め、`Public` のみの文脈が `Private` 込みで評価された
//! 実体を読む経路を塞ぐ。実体のない文脈は `Ok(None)` で、他テナントの有無・件数は観測できない。
//! 破損（件数不一致・ヘッダのテナント不一致など）は行を 1 件も返さず `CorruptSchema`。

use crate::schema_limits::ObjectCountLimits;
use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::writer_use::WriterUse;
use redb::{ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition};

use super::{
    bump_table_generation_in_txn, decode_index_def, decode_schema_with_resolver, encode_schema,
    is_declarable_scalar_index_type, validate_identifier, validate_index_columns,
    validate_relation_key, CascadedObject, CatalogError, ColumnDef, ColumnType, DropBehavior,
    IndexDef, IndexKind, Result, Storage, TableSchema, INDEX_CATALOG_TABLE, MAX_COLUMN_COUNT,
    MAX_IDENTIFIER_LEN, MAX_INDEX_COUNT, MAX_LIST_TABLES, MAX_UNIQUE_CONSTRAINTS,
    MAX_VIEW_BODY_BYTES,
};
use crate::policy::PolicyContext;
use crate::result_limits::MAX_RESULT_ROWS_HARD_CAP;
use crate::row_codec::{self, Value};
use crate::storage::read_source::ReadSource;
use crate::storage::Visibility;

pub(crate) mod cleanup_job;
pub(crate) mod cleanup_requests;
pub(crate) mod context_sweep;
pub(crate) mod entity_location;
pub(crate) mod lineage;
pub(crate) mod materialization_marks;
pub(crate) mod migration;
pub(crate) mod orphan_generations;
pub(crate) mod unique_validity;

#[cfg(test)]
pub(crate) mod test_support;

use entity_location::{
    current_generation_in, legacy_rows_table_name, resolve_for_write, resolve_in, resolved_of,
    Resolved, GENERATION_ENTITY_META_TABLE, LEGACY_ENTITY_META_TABLE,
};

use lineage::{MatviewLineage, FORMAT_V1, FORMAT_V2};

/// matview 定義を格納する専用カタログ表。キーは matview 名（表・ビュー・索引と名前空間を
/// 共有する）、値は [`encode_materialized_view_def`] の blob。
pub(crate) const MATERIALIZED_VIEWS_TABLE: TableDefinition<&str, &[u8]> =
    TableDefinition::new("materialized_views");

/// 実体の行表の定義。キーは ([`ContextKey`] のバイト列, 結果内の順序 0..n)。
type MatviewRowsDef<'a> = TableDefinition<'a, (&'static [u8], u64), &'static [u8]>;

/// 登録可能な matview 数の上限（本リポの実装既定値。DoS 対策）。
pub(super) const MAX_MATERIALIZED_VIEWS: usize = MAX_LIST_TABLES;

/// 1 回の全置換で扱える文脈数の上限（本リポの実装既定値。DoS 対策）。
pub(crate) const MAX_MATVIEW_CONTEXTS: usize = MAX_LIST_TABLES;

/// matview が直接参照できるリレーション数の上限（JOIN に備えた複数参照用。実装既定値）。
const MAX_MATVIEW_BASE_RELATIONS: usize = 64;

/// 定義 blob の現行の版（v2。世代・版を固定位置に持つ。[`lineage`]）。旧形式 v1 も decode できる。
const DEF_FORMAT_VERSION: u8 = FORMAT_V2;
/// 文脈キーの版。
const CONTEXT_KEY_VERSION: u8 = 1;
/// 埋め込むスキーマ blob のバイト数上限（カタログ値の上限と同じ 2 MiB）。
const MAX_SCHEMA_BLOB_BYTES: usize = 2 * 1024 * 1024;

/// 内部キー `#<schema_id>.<name>`（[`RelationKey`](super::namespace::RelationKey)）を収める
/// relation 名の長さの上限（`#` + `u64` の 10 進最大 20 桁 + `.` + 名前部の上限。Issue #3287）。
/// 定義の decode が基表名を読む際の上限で、超過は破損（`CorruptSchema`）として扱う。
const MAX_RELATION_KEY_LEN: usize = 1 + 20 + 1 + MAX_IDENTIFIER_LEN;

/// 文脈ごとの実体を識別するキー。`PolicyContext` から決定的に導出し、テナント ID だけでなく
/// 許可可視性の集合も含めて完全一致で照合する（`Public` のみの文脈と `Public + Private` の
/// 文脈は別キー）。バイト列は `[版][可視性フラグ（bit0 = Public, bit1 = Private）][tenant_id]`。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ContextKey(Vec<u8>);

impl ContextKey {
    /// `ctx` から導出する。判定パスは増やさず、`PolicyContext` の読み取り専用 accessor だけを使う。
    pub(crate) fn from_context(ctx: &PolicyContext) -> Self {
        Self::from_parts(
            ctx.tenant_id(),
            u8::from(ctx.allows_public()) | (u8::from(ctx.allows_private()) << 1),
        )
    }

    /// テナントと可視性フラグ（bit0 = Public, bit1 = Private）から組み立てる唯一の点
    /// （[`Self::from_context`] と [`tenant_has_entity_in`] が形式を共有する）。
    fn from_parts(tenant: &str, flags: u8) -> Self {
        let tenant = tenant.as_bytes();
        let mut bytes = Vec::with_capacity(2usize.saturating_add(tenant.len()));
        bytes.push(CONTEXT_KEY_VERSION);
        bytes.push(flags);
        bytes.extend_from_slice(tenant);
        Self(bytes)
    }

    fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// 永続状態（実体化待ちの印の鍵）に保存したバイト列から、形式だけを検査して復元する。
    /// 版・可視性フラグ（0〜3）・長さの上限を確かめ、バイト列を保持するだけで `PolicyContext` へは変換しない
    /// （印の鍵から文脈を作る部品は作らない。Issue #3939）。
    fn from_stored_bytes(bytes: &[u8]) -> Option<Self> {
        let (&version, rest) = bytes.split_first()?;
        let (&flags, _tenant) = rest.split_first()?;
        let max = 2usize.saturating_add(usize::from(crate::storage::MAX_TENANT_ID_LEN));
        (version == CONTEXT_KEY_VERSION && flags <= 3 && bytes.len() <= max)
            .then(|| Self(bytes.to_vec()))
    }
}

/// `tenant` 自身の文脈（可視性集合の 4 通りのいずれか）で `name` の現行の世代の実体が 1 つでもあるか
/// （論理ダンプが REFRESH を出すかの判定用。Issue #3097）。取りうる文脈キーへの点 `get` だけで引き、
/// 範囲走査はしないため、他テナントの実体のキーには触れない。定義側の共有フラグ `populated` は
/// 他テナントの操作でも変わるので判定には使わない。世代 0（未帰属）は実体なし扱い（読み取りと一致。Issue #3937）。
pub(crate) fn tenant_has_entity_in(
    read_txn: &redb::ReadTransaction,
    name: &str,
    tenant: &str,
) -> Result<bool> {
    let resolved = resolve_in(read_txn, name)?;
    for flags in 0u8..=3 {
        let key = ContextKey::from_parts(tenant, flags);
        let present = match resolved {
            Resolved::At(loc, _) => entity_location::meta_exists_in(read_txn, name, loc, &key)?,
            // 世代 0（移行前の v1）は旧レイアウトを読み取り専用で見る（Issue #3938）。
            Resolved::Unattributed => {
                entity_location::unattributed_meta_exists_in(read_txn, name, &key)?
            }
            Resolved::NoDefinition => false,
        };
        if present {
            return Ok(true);
        }
    }
    Ok(false)
}

/// [`audit_matview_rows`] の件数（整合検査 `storage::integrity` 向け。キー・値・テナントは含めない）。
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct MatviewRowsAudit {
    /// 走査した行数。
    pub(crate) rows: u64,
    /// 実体の列で復号できない行数。
    pub(crate) undecodable: u64,
    /// 文脈キーのテナントと行ヘッダのテナントが一致しない行数。
    pub(crate) tenant_mismatch: u64,
    /// 実体の行表に対応する matview の定義が無い。
    pub(crate) orphan: bool,
    /// 実体の行表の物理キー形式が現行と合わない（`user_rows`・`rows` の形式違いと同じ扱い）。
    pub(crate) format_mismatch: bool,
}

/// 行表 `matview_rows/{table_suffix}` を読み取り専用で全件走査し、行の復号と文脈キーの
/// テナント一致を検査する（整合検査 `storage::integrity`。RECOVER-13 のポインタ）。メモリは行数に非依存。
/// `table_suffix` は `matview_rows/` の後ろ（旧レイアウトは `{名前}`、世代つきは `{名前}/{世代}`）。
/// 孤児（`orphan`）は、定義が無い・世代が現行と違う・世代が 10 進の正規形でないもののうち、掃除要求
/// （[`cleanup_requests`]。Issue #3946）に覆われないもの。定義の世代より古い（または定義の無い）世代は、decode できる
/// 要求があれば孤児にせず行の監査もしない。定義の世代より新しい世代・正規形でない世代は要求で覆わない。
/// 旧レイアウトは定義があれば監査する（帰属待ち。Issue #3937）。帰属の記録の世代に要求があるときだけ覆う。
/// 定義の復号失敗・読み取り失敗は `Err`。
pub(crate) fn audit_matview_rows(
    read_txn: &redb::ReadTransaction,
    table_suffix: &str,
) -> Result<MatviewRowsAudit> {
    use entity_location::{split_rows_table_suffix, RowsTableLayout};
    let mut audit = MatviewRowsAudit::default();
    let (name, layout) = split_rows_table_suffix(table_suffix);
    let def = match read_txn.open_table(MATERIALIZED_VIEWS_TABLE) {
        Ok(t) => match t.get(name)? {
            Some(g) => Some((
                decode_materialized_view_def(name, g.value())?,
                lineage::lineage_of_bytes(g.value())?,
            )),
            None => None,
        },
        Err(redb::TableError::TableDoesNotExist(_)) => None,
        Err(e) => return Err(e.into()),
    };
    let covered = |g: u64| cleanup_requests::cleanup_request_covers_in(read_txn, name, g);
    // 旧レイアウトは、帰属の記録の世代に要求があるときだけ覆う。
    let legacy_covered = || -> Result<bool> {
        match entity_location::recorded_attribution_in(read_txn, name)? {
            Some(g) => covered(g),
            None => Ok(false),
        }
    };
    let Some((def, lineage)) = def else {
        audit.orphan = match layout {
            RowsTableLayout::Generation(g) => !covered(g)?,
            RowsTableLayout::Legacy => !legacy_covered()?,
            RowsTableLayout::InvalidGeneration => true,
        };
        return Ok(audit);
    };
    match layout {
        RowsTableLayout::InvalidGeneration => {
            audit.orphan = true;
            return Ok(audit);
        }
        RowsTableLayout::Generation(g) if g != lineage.generation => {
            audit.orphan = !(g < lineage.generation && covered(g)?);
            return Ok(audit);
        }
        // 旧レイアウトは、世代 0（帰属待ち）か、定義の世代へ帰属済み（#3938 の記録と一致）か、記録は無いが帰属待ちの
        // 状態（変更ログ有効の DB を `enable_change_log` なしで開いた場合）のときだけ監査する。どれでもない（再作成・世代の更新の後に残った）旧レイアウトは、
        // 帰属の記録の世代に掃除要求があれば覆い、無ければ孤児（起動時の掃除〔Issue #3950。`orphan_generations`〕が要求を書いて回収する）。
        RowsTableLayout::Legacy
            if lineage.generation != 0
                && !entity_location::legacy_readable_in(read_txn, name, lineage.generation)? =>
        {
            audit.orphan = !legacy_covered()?;
            return Ok(audit);
        }
        RowsTableLayout::Generation(_) | RowsTableLayout::Legacy => {}
    }
    let schema = TableSchema::new(name.to_string(), def.columns.clone());
    let rows_table_name = format!("{}{table_suffix}", entity_location::ROWS_TABLE_PREFIX);
    let rows_def: MatviewRowsDef = TableDefinition::new(&rows_table_name);
    let rows_table = match read_txn.open_table(rows_def) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(audit),
        Err(redb::TableError::TableTypeMismatch { .. }) => {
            audit.format_mismatch = true;
            return Ok(audit);
        }
        Err(e) => return Err(e.into()),
    };
    for entry in rows_table.iter()? {
        let (k, v) = entry?;
        audit.rows = audit.rows.saturating_add(1);
        match row_codec::decode_row(&schema, v.value()) {
            Ok(decoded) => {
                // 文脈キー `[版][可視性フラグ][tenant_id]` のテナントと行ヘッダのテナントが一致すること。
                let key_tenant = k.value().0.get(2..);
                if key_tenant != Some(decoded.tenant_id.as_bytes()) {
                    audit.tenant_mismatch = audit.tenant_mismatch.saturating_add(1);
                }
            }
            Err(_) => audit.undecodable = audit.undecodable.saturating_add(1),
        }
    }
    Ok(audit)
}

/// 定義の `after` より後ろの最小の matview 名を返す（`None` は先頭から。整合検査が定義を件数に
/// 比例したメモリを使わず順に辿るための読み取り専用の入口）。
pub(crate) fn next_matview_name_after(
    read_txn: &redb::ReadTransaction,
    after: Option<&str>,
) -> Result<Option<String>> {
    next_matview_name_after_in(read_txn, after)
}

/// [`next_matview_name_after`] の読み取り元を問わない版（起動時の掃除〔Issue #3950〕が write txn の中で定義を順に辿る）。
pub(crate) fn next_matview_name_after_in<S: ReadSource>(
    src: &S,
    after: Option<&str>,
) -> Result<Option<String>> {
    let table = match src.open_table(MATERIALIZED_VIEWS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let lower = match after {
        Some(a) => std::ops::Bound::Excluded(a),
        None => std::ops::Bound::Unbounded,
    };
    let mut iter = table.range::<&str>((lower, std::ops::Bound::Unbounded))?;
    let found = match iter.next() {
        Some(entry) => Some(entry?.0.value().to_string()),
        None => None,
    };
    drop(iter);
    Ok(found)
}

/// matview `name` の実体の行表が消えているか（整合検査。RECOVER-13 のポインタ）。実体を書く経路は
/// 文脈ごとのメタ行と行表を同じ Tx で作り（行表は行が 0 件でも開く）、メタ行がある限り行表も存在する。
/// そのため「メタ行が 1 件でもあるのに行表が無い」ことは、一度も populate されていないビュー
/// （メタ行が無い）と区別できる確定的な欠落である。現行の世代の組と旧レイアウトの組のそれぞれで確かめる
/// （Issue #3937）。
pub(crate) fn matview_rows_table_missing(
    read_txn: &redb::ReadTransaction,
    name: &str,
) -> Result<bool> {
    if let Resolved::At(loc, _) = resolve_in(read_txn, name)? {
        if meta_range_nonempty(
            read_txn,
            GENERATION_ENTITY_META_TABLE,
            name,
            Some(loc.generation()),
        )? && rows_table_missing(read_txn, &loc.rows_table_name())?
        {
            return Ok(true);
        }
    }
    Ok(
        meta_range_nonempty(read_txn, LEGACY_ENTITY_META_TABLE, name, None)?
            && rows_table_missing(read_txn, &legacy_rows_table_name(name))?,
    )
}

/// メタ表の (名前[, 世代]) の範囲に 1 件でもあるか。
fn meta_range_nonempty(
    read_txn: &redb::ReadTransaction,
    def: TableDefinition<(&str, &[u8]), &[u8]>,
    name: &str,
    generation: Option<u64>,
) -> Result<bool> {
    let table = match read_txn.open_table(def) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let prefix = generation.map(u64::to_be_bytes);
    let lower: &[u8] = match &prefix {
        Some(p) => p.as_slice(),
        None => &[],
    };
    match table.range::<(&str, &[u8])>((name, lower)..)?.next() {
        Some(entry) => {
            let (key, _) = entry?;
            let (n, ctx) = key.value();
            Ok(n == name && ctx.starts_with(lower))
        }
        None => Ok(false),
    }
}

fn rows_table_missing(read_txn: &redb::ReadTransaction, table_name: &str) -> Result<bool> {
    let rows_def: MatviewRowsDef = TableDefinition::new(table_name);
    match read_txn.open_table(rows_def) {
        Ok(_) => Ok(false),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(true),
        // 型違いは行表が「ある」状態（形式の不一致は `audit_matview_rows` が報告する）。
        Err(redb::TableError::TableTypeMismatch { .. }) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// matview の定義（カタログ値）。`FROM` 解決や SQL の意味論には踏み込まず、後続 Issue が
/// 検証・正規化した値を運ぶだけの入れ物。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MaterializedViewDef {
    /// matview 名（表・ビュー・索引と名前空間を共有）。
    pub name: String,
    /// 直接参照する表・ビュー・matview（重複なし、名前順）。
    pub base_relations: Vec<String>,
    /// 後続 Issue が正規化して渡す再パース可能な本文。
    pub body_sql: String,
    /// 列別名リスト（空なら別名なし）。
    pub column_aliases: Vec<String>,
    /// 結果の列。型は後続 Issue が確定させて渡す（ENUM 列は本 Issue では受け付けない）。
    pub columns: Vec<ColumnDef>,
    /// `WITH NO DATA` のままなら false。`REFRESH ... CONCURRENTLY` の可否判定に使われる。
    pub populated: bool,
}

/// 1 文脈ぶんの書き込み入力（文脈と、その文脈で評価した結果行）。
pub(crate) type ContextEntity = (PolicyContext, Vec<Vec<Value>>);

/// 1 文脈ぶんの実体。行は書き込んだ順（結果内の順序キーの昇順）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MaterializedViewEntity {
    pub columns: Vec<ColumnDef>,
    pub rows: Vec<Vec<Value>>,
}

fn corrupt(msg: &str) -> CatalogError {
    CatalogError::CorruptSchema(msg.to_string())
}

fn push_str(out: &mut Vec<u8>, s: &str) -> Result<()> {
    let len = u32::try_from(s.len())
        .map_err(|_| CatalogError::Invalid("materialized view part too long".to_string()))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn push_count(out: &mut Vec<u8>, n: usize) -> Result<()> {
    let n = u32::try_from(n)
        .map_err(|_| CatalogError::Invalid("too many materialized view items".to_string()))?;
    out.extend_from_slice(&n.to_le_bytes());
    Ok(())
}

/// 定義 blob のカーソル。範囲外・長さ超過・不正 UTF-8 はすべて `CorruptSchema`。
struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .offset
            .checked_add(n)
            .ok_or_else(|| corrupt("materialized view definition offset overflow"))?;
        let slice = self
            .bytes
            .get(self.offset..end)
            .ok_or_else(|| corrupt("materialized view definition truncated"))?;
        self.offset = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8> {
        self.take(1)?
            .first()
            .copied()
            .ok_or_else(|| corrupt("materialized view definition truncated"))
    }

    fn u32(&mut self) -> Result<u32> {
        let raw: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| corrupt("materialized view definition truncated"))?;
        Ok(u32::from_le_bytes(raw))
    }

    /// 件数を読む。確保の前に `max` で検査する。
    fn count(&mut self, max: usize) -> Result<usize> {
        let n = self.u32()? as usize;
        if n > max {
            return Err(corrupt("materialized view definition count out of range"));
        }
        Ok(n)
    }

    fn string(&mut self, max: usize) -> Result<String> {
        let len = self.u32()? as usize;
        if len > max {
            return Err(corrupt("materialized view definition part too large"));
        }
        let raw = self.take(len)?;
        std::str::from_utf8(raw)
            .map(str::to_string)
            .map_err(|_| corrupt("materialized view definition part is not valid UTF-8"))
    }
}

/// 作成前の形状検証（名前・件数・長さ・列型）。write txn に入る前に呼ぶ。
fn validate_def_shape(def: &MaterializedViewDef) -> Result<()> {
    validate_relation_key(&def.name)?;
    if def.body_sql.len() > MAX_VIEW_BODY_BYTES {
        return Err(CatalogError::ViewLimitExceeded(
            "materialized view body too large".to_string(),
        ));
    }
    if def.base_relations.is_empty() || def.base_relations.len() > MAX_MATVIEW_BASE_RELATIONS {
        return Err(CatalogError::Invalid(
            "materialized view base relation count out of range".to_string(),
        ));
    }
    for (i, rel) in def.base_relations.iter().enumerate() {
        validate_relation_key(rel)?;
        if def.base_relations.iter().take(i).any(|r| r == rel) {
            return Err(CatalogError::Invalid(
                "duplicate materialized view base relation".to_string(),
            ));
        }
    }
    if def.column_aliases.len() > MAX_COLUMN_COUNT {
        return Err(CatalogError::Invalid(
            "too many materialized view column aliases".to_string(),
        ));
    }
    for alias in &def.column_aliases {
        validate_identifier(alias)?;
    }
    if def.columns.is_empty() || def.columns.len() > MAX_COLUMN_COUNT {
        return Err(CatalogError::Invalid(
            "materialized view column count out of range".to_string(),
        ));
    }
    // ENUM 列・ENUM 配列列は decode 時に型の解決が要るため、列型の確定を担う後続 Issue（#1664）まで拒否する。
    if def.columns.iter().any(|c| match &c.ty {
        ColumnType::Enum(_) => true,
        // ENUM 配列（多次元を含む。次元数は ArrayType 内で保持される）も語彙解決が要る。
        ColumnType::Array(a) => a.enum_def().is_some(),
        _ => false,
    }) {
        return Err(CatalogError::Invalid(
            "ENUM columns are not supported in materialized views".to_string(),
        ));
    }
    Ok(())
}

/// [`MaterializedViewDef`] の blob 化（現行の v2。世代・版は 1 以上）。名前はキーが持つため含めない。
/// 保存する blob を作るのは [`insert_def_in_txn`] だけ。
pub(crate) fn encode_materialized_view_def(
    def: &MaterializedViewDef,
    lineage: MatviewLineage,
) -> Result<Vec<u8>> {
    let header = lineage::encode_v2_header(def.populated, lineage)?;
    let v1 = validate_encode_def_v1_layout(def)?;
    let body = v1
        .get(lineage::V1_HEADER_LEN..)
        .ok_or_else(|| corrupt("truncated materialized view definition"))?;
    let mut out = header;
    out.extend_from_slice(body);
    Ok(out)
}

/// 形状検証・スキーマ検証・上限の検査を掛けつつ、世代・版を含まない v1 レイアウトへ符号化する。
/// 世代・版に依存しない検査の唯一の実装で、CREATE の書き込み前の検証と [`store_populated_in_txn`] の
/// 掛け直しが使う（旧形式を復号した世代 0 でも `Err` にならない。結果のバイト列は捨てる）。
pub(super) fn validate_encode_def_v1_layout(def: &MaterializedViewDef) -> Result<Vec<u8>> {
    validate_def_shape(def)?;
    let schema_blob = encode_schema(&TableSchema::new(def.name.clone(), def.columns.clone()))?;
    if schema_blob.len() > MAX_SCHEMA_BLOB_BYTES {
        return Err(CatalogError::Invalid(
            "materialized view columns too large".to_string(),
        ));
    }
    let mut out = vec![FORMAT_V1, u8::from(def.populated)];
    push_str(&mut out, &def.body_sql)?;
    push_count(&mut out, def.base_relations.len())?;
    for rel in &def.base_relations {
        push_str(&mut out, rel)?;
    }
    push_count(&mut out, def.column_aliases.len())?;
    for alias in &def.column_aliases {
        push_str(&mut out, alias)?;
    }
    push_count(&mut out, schema_blob.len())?;
    out.extend_from_slice(&schema_blob);
    Ok(out)
}

/// [`encode_materialized_view_def`] の逆変換。破損は `CorruptSchema`（格納値の破損として
/// 扱い、本文のリテラルをエラー文言へ含めない）。
pub(crate) fn decode_materialized_view_def(
    name: &str,
    bytes: &[u8],
) -> Result<MaterializedViewDef> {
    let mut r = Reader { bytes, offset: 0 };
    let format = r.u8()?;
    if format != FORMAT_V1 && format != FORMAT_V2 {
        return Err(corrupt("unknown materialized view definition version"));
    }
    let populated = match r.u8()? {
        0 => false,
        1 => true,
        _ => return Err(corrupt("invalid materialized view populated flag")),
    };
    // v2 の世代・版は形だけ検証する（0 は範囲外）。値は構造体へ載せず、読む側は [`lineage`] の API を使う。
    if format == FORMAT_V2 {
        lineage::decode_v2_fields(r.take(16)?)?;
    }
    let body_sql = r.string(MAX_VIEW_BODY_BYTES)?;
    let base_count = r.count(MAX_MATVIEW_BASE_RELATIONS)?;
    let mut base_relations = Vec::new();
    base_relations
        .try_reserve_exact(base_count)
        .map_err(|_| corrupt("materialized view allocation failed"))?;
    for _ in 0..base_count {
        let rel = r.string(MAX_RELATION_KEY_LEN)?;
        validate_relation_key(&rel).map_err(|_| corrupt("invalid base relation identifier"))?;
        base_relations.push(rel);
    }
    let alias_count = r.count(MAX_COLUMN_COUNT)?;
    let mut column_aliases = Vec::new();
    column_aliases
        .try_reserve_exact(alias_count)
        .map_err(|_| corrupt("materialized view allocation failed"))?;
    for _ in 0..alias_count {
        column_aliases.push(r.string(MAX_IDENTIFIER_LEN)?);
    }
    let schema_len = r.count(MAX_SCHEMA_BLOB_BYTES)?;
    let schema_bytes = r.take(schema_len)?;
    if r.offset != bytes.len() {
        return Err(corrupt("materialized view definition has trailing bytes"));
    }
    let mut no_enum = |_: &str| -> Result<std::sync::Arc<super::EnumTypeDef>> {
        Err(corrupt(
            "ENUM columns are not supported in materialized views",
        ))
    };
    let schema = decode_schema_with_resolver(name, schema_bytes, &mut no_enum)?;
    Ok(MaterializedViewDef {
        name: name.to_string(),
        base_relations,
        body_sql,
        column_aliases,
        columns: schema.columns,
        populated,
    })
}

/// `name` を参照元とする matview の定義を write txn 内で取得する（表が未作成なら `None`）。
pub(crate) fn load_def_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
) -> Result<Option<MaterializedViewDef>> {
    let table = match write_txn.open_table_logged(MATERIALIZED_VIEWS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let guard = table.get(name)?;
    match guard {
        Some(g) => Ok(Some(decode_materialized_view_def(name, g.value())?)),
        None => Ok(None),
    }
}

/// 定義の `populated` だけを書き戻す（`REFRESH`・実体の書き込み・`WITH NO DATA` の各経路が呼ぶ）。
/// 格納済みのバイト列の `populated` のバイト（v1・v2 のどちらも先頭が `[版, populated, ...]` の固定位置）だけを差し替え、
/// 形式は変えず（v1 を v2 へ勝手に上げない）世代・版も保つ。
/// 再符号化した結果は書かない。再符号化すると、旧形式の列定義（例: VECTOR 列の旧フラグ）が新形式へ
/// 書き換わり、意味の変わらない `REFRESH` で `WITH HOLD` カーソルの定義の指紋（Issue #3581）が変わってしまう。
/// 一方で従来の再符号化が暗黙に掛けていた検査（[`validate_def_shape`]・列定義のスキーマ検証・上限）は、
/// 復号した定義を [`validate_encode_def_v1_layout`] へ通して同じ関数で掛け直す（2 重管理にしない。結果のバイト列は捨てる）。
/// 不正な保存済み定義は `Err` となり、呼び出し元の Tx が破棄されて実体の削除などは確定しない。
/// 定義が無い・版が不明・短すぎる値も fail-closed で `Err`。
pub(super) fn store_populated_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    populated: bool,
) -> Result<()> {
    let mut table = write_txn.open_table_logged(MATERIALIZED_VIEWS_TABLE)?;
    let mut bytes = match table.get(name)? {
        Some(g) => g.value().to_vec(),
        None => return Err(CatalogError::ViewNotFound(name.to_string())),
    };
    if !matches!(bytes.first(), Some(&FORMAT_V1) | Some(&FORMAT_V2)) {
        return Err(corrupt("unknown materialized view definition version"));
    }
    validate_encode_def_v1_layout(&decode_materialized_view_def(name, &bytes)?)?;
    match bytes.get_mut(1) {
        Some(flag) => *flag = u8::from(populated),
        None => return Err(corrupt("truncated materialized view definition")),
    }
    table.insert(name, bytes.as_slice())?;
    Ok(())
}

/// matview `name` のメタ（全文脈ぶん。現行の世代 `generation` と旧レイアウト）を削除する。`generation` は
/// 定義から引いた現行の世代（未帰属・定義なしは 0）。表が未作成なら何もしない。
fn delete_all_meta_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    generation: u64,
) -> Result<()> {
    delete_all_meta_with(write_txn, name, generation)
}

/// [`delete_all_meta_in_txn`] の本体。DROP 系は全文脈の実体メタを走査せず掃除要求を書くので
/// （[`drop_materialized_view_with`]。Issue #3947）、ここを通るのは REFRESH・clear・CREATE の非中断の経路だけ。
fn delete_all_meta_with(
    write_txn: &redb::WriteTransaction,
    name: &str,
    generation: u64,
) -> Result<()> {
    // 文脈ごとの一意性の有効性は実体メタと同じ寿命（Issue #3858）。メタを消すこの 1 点で一括して消す
    // （CREATE〔populated〕・REFRESH・WITH NO DATA・全置換・DROP・連鎖削除・DROP SCHEMA CASCADE が通る）。
    unique_validity::remove_all_unique_validity_with(write_txn, name, false)?;
    if generation != 0 {
        remove_meta_entries(
            write_txn,
            GENERATION_ENTITY_META_TABLE,
            name,
            Some(generation),
        )?;
    }
    // 別世代へ帰属済みの旧レイアウトは掃除要求の持ち物なので消さない（文脈数に比例する削除を CREATE・REFRESH へ
    // 移さない。Issue #3947）。帰属の記録も要求の実体と同じ寿命で残す。
    if legacy_owned_by_cleanup_request(write_txn, name, generation)? {
        return Ok(());
    }
    // 旧レイアウト（世代の導入前）も同じ txn で消す（同名で作り直したときの復活を防ぐ。Issue #3937）。
    remove_meta_entries(write_txn, LEGACY_ENTITY_META_TABLE, name, None)?;
    // 旧レイアウトの帰属の記録は、旧レイアウトのメタと同じ寿命（実体より長く残さない。Issue #3938）。
    entity_location::remove_legacy_attribution_in_txn(write_txn, name)
}

/// 旧レイアウトが現行の世代 `generation` とは別の世代へ帰属済み（= DROP 系が書いた掃除要求の持ち物）か。
/// 帰属の記録の点検査だけで決める。
fn legacy_owned_by_cleanup_request(
    write_txn: &redb::WriteTransaction,
    name: &str,
    generation: u64,
) -> Result<bool> {
    // 帰属の記録だけでは持ち主を決めない。その世代の有効な掃除要求が実在するときだけ要求の持ち物とする
    // （要求の無い世代不一致は誰も回収しない残骸なので、従来どおり消す）。
    match entity_location::recorded_attribution_in(write_txn, name)? {
        Some(recorded) if recorded != generation => {
            cleanup_requests::cleanup_request_covers_in(write_txn, name, recorded)
        }
        _ => Ok(false),
    }
}

/// メタ表 `def` の (名前[, 世代]) の範囲のエントリを消す。表が無ければ何もしない（作らない）。
fn remove_meta_entries(
    write_txn: &redb::WriteTransaction,
    def: TableDefinition<(&str, &[u8]), &[u8]>,
    name: &str,
    generation: Option<u64>,
) -> Result<()> {
    let keys = {
        let table = match ReadSource::open_table(write_txn, def) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        entity_location::collect_meta_keys(&table, name, generation, || Ok(()))?
    };
    if keys.is_empty() {
        return Ok(());
    }
    let mut table = write_txn.open_table_logged(def)?;
    for ctx in &keys {
        table.remove((name, ctx.as_slice()))?;
    }
    Ok(())
}

/// matview `name` の行表（現行の世代 `generation` と旧レイアウト）を削除する（無ければ何もしない）。
fn delete_rows_table_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    generation: u64,
) -> Result<()> {
    if let Some(loc) = entity_location::EntityLocation::at(name, generation) {
        let table_name = loc.rows_table_name();
        let def: MatviewRowsDef = TableDefinition::new(&table_name);
        write_txn.delete_table_logged(def)?;
    }
    // 掃除要求の持ち物の旧行表は消さない（Issue #3947）。
    if legacy_owned_by_cleanup_request(write_txn, name, generation)? {
        return Ok(());
    }
    let legacy_name = legacy_rows_table_name(name);
    let legacy: MatviewRowsDef = TableDefinition::new(&legacy_name);
    write_txn.delete_table_logged(legacy)?;
    Ok(())
}

/// `relation` を直接の参照元とする matview 名を列挙する（暫定ガード用。上限付き・
/// decode 失敗は `Err`）。`DROP`／`RENAME` が参照元の matview を黙って壊さないために使う。
pub(crate) fn materialized_views_referencing_in_txn(
    write_txn: &redb::WriteTransaction,
    relation: &str,
) -> Result<Vec<String>> {
    materialized_views_referencing_with(write_txn, relation, false)
}

/// [`materialized_views_referencing_in_txn`] の本体。`interruptible` が真なら全 matview の走査で文の期限・
/// 切断検出を確認する（Issue #3552。表改名・列改名・型変更のガードが真で呼ぶ。DROP 系は偽）。
pub(crate) fn materialized_views_referencing_with(
    write_txn: &redb::WriteTransaction,
    relation: &str,
    interruptible: bool,
) -> Result<Vec<String>> {
    let table = match write_txn.open_table_logged(MATERIALIZED_VIEWS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    let mut seen = 0usize;
    for entry in table.iter()? {
        seen += 1;
        if seen > MAX_MATERIALIZED_VIEWS {
            return Err(corrupt("too many materialized views"));
        }
        if interruptible {
            crate::interrupt::check_reason_at("matview_scan_1")
                .map_err(CatalogError::Interrupted)?;
        }
        let (key, value) = entry?;
        let def = decode_materialized_view_def(key.value(), value.value())?;
        if def.base_relations.iter().any(|r| r == relation) {
            out.push(def.name);
        }
    }
    Ok(out)
}

/// 全 matview の `(名前, 直接の参照元)` を名前順に 1 回だけ読む（DROP の依存列挙層
/// `dependency` が使う。読み取り専用で、欠落した表を作らない）。件数は
/// [`MAX_MATERIALIZED_VIEWS`] で頭打ちにし、超過・decode 失敗は `Err`（fail-closed）。
pub(crate) fn load_materialized_view_bases_in_txn(
    write_txn: &redb::WriteTransaction,
) -> Result<Vec<(String, Vec<String>)>> {
    let table = match ReadSource::open_table(write_txn, MATERIALIZED_VIEWS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for entry in table.iter()? {
        if out.len() >= MAX_MATERIALIZED_VIEWS {
            return Err(corrupt("too many materialized views"));
        }
        let (key, value) = entry?;
        let def = decode_materialized_view_def(key.value(), value.value())?;
        out.push((def.name, def.base_relations));
    }
    Ok(out)
}

/// 旧レイアウトの実体（メタ・行表のどちらか）が物理的にあるか。メタは先頭 1 件の点検査で、文脈数に依存しない。
fn legacy_layout_present_in(write_txn: &redb::WriteTransaction, name: &str) -> Result<bool> {
    if entity_location::meta_present_in(write_txn, LEGACY_ENTITY_META_TABLE, name, None)? {
        return Ok(true);
    }
    let legacy_rows = legacy_rows_table_name(name);
    let legacy_rows_def: MatviewRowsDef = TableDefinition::new(&legacy_rows);
    rows_table_exists_in(write_txn, legacy_rows_def)
}

/// 行表 `def` が存在するか（表を作らない。型が合わない表は存在するとみなして消せるようにする）。
fn rows_table_exists_in(write_txn: &redb::WriteTransaction, def: MatviewRowsDef) -> Result<bool> {
    match ReadSource::open_table(write_txn, def) {
        Ok(_) => Ok(true),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(false),
        Err(redb::TableError::TableTypeMismatch { .. }) => Ok(true),
        Err(e) => Err(e.into()),
    }
}

/// 定義 1 件の挿入（write txn 内）。判定順は名前の衝突（`TableAlreadyExists`）→ 参照先の存在
/// （`TableNotFound`）→ 件数上限（`ViewLimitExceeded`）→ 世代の払い出し → v2 の符号化・保存。
/// 払い出しは検査の後に置く（`IF NOT EXISTS` の skip・`42P07` で終わる文がカウンタ表を作らないため）。
/// 形状検証は呼び出し元が write txn の前に済ませる。表単位の世代の bump も呼び出し元が行う。
fn insert_def_in_txn(
    write_txn: &redb::WriteTransaction,
    def: &MaterializedViewDef,
    limits: ObjectCountLimits,
) -> Result<()> {
    if super::table_exists_in_txn(write_txn, &def.name)?
        || super::view_exists_in_txn(write_txn, &def.name)?
        || super::index_name_exists_in_txn(write_txn, &def.name)?
        || super::materialized_view_exists_in_txn(write_txn, &def.name)?
        || super::sequence::sequence_exists_in_txn(write_txn, &def.name)?
    {
        return Err(CatalogError::TableAlreadyExists(def.name.clone()));
    }
    for rel in &def.base_relations {
        if !(super::table_exists_in_txn(write_txn, rel)?
            || super::view_exists_in_txn(write_txn, rel)?
            || super::materialized_view_exists_in_txn(write_txn, rel)?)
        {
            return Err(CatalogError::TableNotFound(rel.clone()));
        }
    }
    let mut table = write_txn.open_table_logged(MATERIALIZED_VIEWS_TABLE)?;
    if table.len()? >= MAX_MATERIALIZED_VIEWS as u64
        || super::object_count::relation_limit_reached(write_txn, &def.name, limits, &table)?
    {
        return Err(CatalogError::ViewLimitExceeded(
            "too many materialized views".to_string(),
        ));
    }
    let lineage = MatviewLineage {
        generation: lineage::stamp_matview_generation_in_txn(write_txn)?,
        version: lineage::INITIAL_VERSION,
    };
    let encoded = encode_materialized_view_def(def, lineage)?;
    table.insert(def.name.as_str(), encoded.as_slice())?;
    drop(table);
    // 新しい定義は旧レイアウトを持たない。同名の旧レイアウト（定義の無いまま残った孤児）を同じ txn で消し、
    // 読み取りのフォールバックが孤児を新しい定義の実体として読まないようにする（Issue #3938。正常な経路では
    // DROP が同じ txn で消すので、あるのは破損時だけ。量は孤児の文脈数に比例し、走査は上限つき）。
    // DROP は旧レイアウトを消さず、帰属の記録と掃除要求で覆う（Issue #3947）。記録があるときは、その旧レイアウトは
    // 記録の世代の要求が持ち主で新しい世代と一致せず読まれないので、ここで消さない（他の実行者の DROP が
    // 残した文脈数に比例する削除を CREATE へ移さない）。記録が無い孤児だけを従来どおり消す。
    unique_validity::remove_all_unique_validity_with(write_txn, &def.name, false)?;
    if !legacy_owned_by_cleanup_request(write_txn, &def.name, lineage.generation)? {
        remove_meta_entries(write_txn, LEGACY_ENTITY_META_TABLE, &def.name, None)?;
        entity_location::remove_legacy_attribution_in_txn(write_txn, &def.name)?;
        let legacy_rows = legacy_rows_table_name(&def.name);
        let legacy_rows_def: MatviewRowsDef = TableDefinition::new(&legacy_rows);
        // 無いのが通常なので、存在を確かめてから消す（CREATE のたびに変更ログへ削除を積まない）。
        if rows_table_exists_in(write_txn, legacy_rows_def)? {
            write_txn.delete_table_logged(legacy_rows_def)?;
        }
    }
    // 定義の版（Issue #3581）。REFRESH は `store_populated_in_txn` で `populated` のバイトだけを変えるため進めない。
    super::relation_revision::stamp_relation_revision_in_txn(write_txn, def.name.as_str())?;
    // 新規作成（同名があれば上で拒否済み）した matview の所有者として、予約された作成者を同じ txn に書く
    // （Issue #2236。作成の全経路がこの関数を通る）。
    super::privilege::owner::apply_pending_relation_owner_in_txn(write_txn, &def.name)?;
    super::oid_ddl::register_created_in_txn(
        write_txn,
        super::oid_ledger::OidObjectKind::MaterializedView,
        &def.name,
    )?;
    Ok(())
}

/// matview `name` の UNIQUE 索引宣言の列リストを同一 write txn 内で返す（索引名順）。
/// 索引カタログ未作成は空（表を作らない）。走査は [`MAX_INDEX_COUNT`] で打ち切り、超過・decode
/// 失敗は `Err`（fail-closed）。`create_matview_index_in_txn` の件数上限の検査で使う。
/// `REFRESH ... CONCURRENTLY` の適格判定には使わない（[`concurrent_refresh_eligible_in_txn`] を通す）。
pub(crate) fn unique_index_columns_for_matview_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
) -> Result<Vec<Vec<String>>> {
    Ok(matview_unique_index_defs_in_txn(write_txn, name)?
        .into_iter()
        .map(|def| def.columns)
        .collect())
}

/// matview `name` の強制対象の UNIQUE 索引宣言（UNIQUE・述語なし）を同一 write txn 内で返す。
/// 一意性の検査と、有効性の記録（Issue #3862）が同じ 1 回の走査結果から導けるよう、列リストだけでなく
/// 宣言そのものを返す。走査上限・decode 失敗・表未作成の扱いは
/// [`unique_index_columns_for_matview_in_txn`] と同じ。
fn matview_unique_index_defs_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
) -> Result<Vec<IndexDef>> {
    let table = match ReadSource::open_table(write_txn, INDEX_CATALOG_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for (scanned, entry) in table.iter()?.enumerate() {
        if scanned >= MAX_INDEX_COUNT {
            return Err(corrupt("index catalog exceeds its entry limit"));
        }
        let (key, value) = entry?;
        let def = decode_index_def(key.value(), value.value())?;
        // 述語付き（部分索引）は強制の対象にしない（fail-closed。INDEX-11、Issue #1654）。
        if def.unique && def.table == name && !def.has_predicate() {
            out.push(def);
        }
    }
    Ok(out)
}

/// `REFRESH ... CONCURRENTLY` の適格判定（TABLE-42 (4)・Issue #1666・#3864）。素の列だけ（空名＝式要素でない）の
/// UNIQUE 宣言のうち、`refresher`（実行者の文脈）で一意性の有効性が [`unique_validity::UniqueValidity::Valid`]
/// のものが 1 件以上あれば `true`。宣言は全文脈で共有されるが実体は文脈ごとなので、宣言の有無だけでは
/// 実行者の実体が一意とは言えない。
///
/// 読むのは実行者のキーへの点 `get`（[`unique_validity::read_unique_validity`]）と索引カタログの走査
/// （全体状態でテナントのデータに依存しない）だけで、他文脈の状態・有無・実体量は読まない（読むと成否や
/// 所要時間が別の観測経路になる）。無効・印なし・判定不能は `false`（fail-closed）。走査上限・宣言の
/// decode 失敗は `Err`。更新待ち・更新失敗の文脈も旧実体の時点の有効性で判定し、印は読まない（#4316）。
///
/// matview の UNIQUE 宣言を `ON CONFLICT` の裁定など他の一意性判断に読む変更を将来入れる場合は、
/// この関数（または同じ規則）を通すこと。現状そのような経路は無く、matview への書き込みは `42809` で拒否される。
/// 呼び出し元は `core/matview_exec.rs` の REFRESH 実行器だけ。
pub(crate) fn concurrent_refresh_eligible_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    refresher: &ContextKey,
) -> Result<bool> {
    for def in matview_unique_index_defs_in_txn(write_txn, name)? {
        let plain = !def.columns.is_empty() && def.columns.iter().all(|c| !c.is_empty());
        if plain
            && unique_validity::read_unique_validity(write_txn, &def, refresher)?
                == unique_validity::UniqueValidity::Valid
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// UNIQUE 索引宣言の列名を、matview の列位置の組へ解決する。宣言が列に解決できないのは
/// カタログ破損（`CorruptSchema`）。
fn unique_column_sets(defs: &[IndexDef], columns: &[ColumnDef]) -> Result<Vec<Vec<usize>>> {
    defs.iter()
        .map(|def| {
            def.columns
                .iter()
                .map(|col| {
                    columns
                        .iter()
                        .position(|c| &c.name == col)
                        .ok_or_else(|| corrupt("unique index references an unknown column"))
                })
                .collect()
        })
        .collect()
}

/// 1 文脈ぶんの行 `rows` が、各 UNIQUE 索引（列位置の組）で重複しないことを検査する。
/// NULL を含むキーは distinct として数えない（表の一意索引と同じ正準キー）。重複は
/// `UniqueConstraintViolation`（固定文言で、テナント・値・件数を含めない）。文脈をまたいだ
/// 比較はしない（呼び出し側が文脈ごとに呼ぶ）。
fn enforce_unique_rows(
    sets: &[Vec<usize>],
    rows: &[Vec<Value>],
    interruptible: bool,
) -> Result<()> {
    for set in sets {
        let mut seen: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
        for values in rows {
            if interruptible {
                crate::interrupt::check_reason().map_err(CatalogError::Interrupted)?;
            }
            match crate::constraint::unique_key_from_values(set, values) {
                Ok(Some(key)) => {
                    if !seen.insert(key) {
                        return Err(CatalogError::UniqueConstraintViolation);
                    }
                }
                Ok(None) => {}
                Err(_) => {
                    return Err(CatalogError::Invalid(
                        "materialized view row cannot be used as a unique key".to_string(),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// 実行者の文脈（`key`）の実体が、列位置 `set` の一意性に違反するか（`CREATE UNIQUE INDEX` 時の走査）。
/// 行表を実行者のキー範囲 `(key, 0)..=(key, u64::MAX)` だけで読み、他文脈の行・文脈数には触れない
/// （他テナントの実体の内容・量・破損を実行者の成否・所要時間に出さない。#3865）。
/// 行数は上限で頭打ちにし、超過・decode 失敗は `CorruptSchema`。
fn executor_entity_violates_unique_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    columns: &[ColumnDef],
    set: &[usize],
    key: &ContextKey,
) -> Result<bool> {
    let schema = TableSchema::new(name.to_string(), columns.to_vec());
    // 現行の世代の行表と旧レイアウトの行表のそれぞれを走査する（旧レイアウトは帰属の後も読める実体になるため。
    // 値は外へ返さない）。文脈数・行数の上限は表ごとに数える。
    // 世代つきの定義では、旧レイアウトは現行の定義から読み取れるときだけ走査する（DROP 済みの世代の旧行表が、
    // 同名で作り直した matview の検査に影響しない。Issue #3947）。世代 0（旧形式 v1）の定義は従来どおり走査する。
    let resolved = resolve_in(write_txn, name)?;
    if let Resolved::At(loc, _) = resolved {
        if rows_table_violates_unique(write_txn, &loc.rows_table_name(), &schema, set, key)? {
            return Ok(true);
        }
        if !entity_location::legacy_readable_in(write_txn, name, loc.generation())? {
            return Ok(false);
        }
    }
    rows_table_violates_unique(write_txn, &legacy_rows_table_name(name), &schema, set, key)
}

/// 行表 `table_name` の走査本体（[`executor_entity_violates_unique_in_txn`] が表ごとに呼ぶ。実行者の文脈のキー範囲だけを読む）。
fn rows_table_violates_unique(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    set: &[usize],
    key: &ContextKey,
) -> Result<bool> {
    let rows_def: MatviewRowsDef = TableDefinition::new(table_name);
    let rows_table = match ReadSource::open_table(write_txn, rows_def) {
        Ok(t) => t,
        // 行表が無い（WITH NO DATA か全文脈が空）なら違反しようがない。
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let mut in_context = 0usize;
    let mut seen: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
    let lo = (key.as_bytes(), 0u64);
    let hi = (key.as_bytes(), u64::MAX);
    for entry in rows_table.range::<(&[u8], u64)>(lo..=hi)? {
        // Issue #3314: 既存実体の走査中も文の期限・切断検出を確認する（commit 前の `Err`）。
        crate::interrupt::check_reason().map_err(CatalogError::Interrupted)?;
        let (_, v) = entry?;
        in_context += 1;
        if in_context > MAX_RESULT_ROWS_HARD_CAP {
            return Err(corrupt("materialized view entity row count out of range"));
        }
        let decoded = row_codec::decode_row(schema, v.value())
            .map_err(|_| corrupt("materialized view entity row is corrupt"))?;
        match crate::constraint::unique_key_from_values(set, &decoded.values) {
            Ok(Some(k)) => {
                if !seen.insert(k) {
                    return Ok(true);
                }
            }
            Ok(None) => {}
            Err(_) => return Err(corrupt("materialized view entity row is corrupt")),
        }
    }
    Ok(false)
}

/// matview への索引宣言 1 件を登録する（`CREATE [UNIQUE] INDEX ... ON <matview>`。TABLE-42 (5)(6)・
/// INDEX-7・INDEX-9、Issue #1667）。`Storage::create_index` が、索引名の名前空間衝突を判定し終えた
/// 後・同一 write txn 内で呼ぶ。commit と世代 bump（表単位・索引カタログ）は呼び出し元が行う。
///
/// 判定順（fail-closed。データに依存するのは最後の既存実体走査だけ）: HNSW は対象外
/// （`IndexKindMismatch`。TABLE-42 (6)）→ 列の存在（matview に暗黙の `id` 列は無い。
/// `ColumnNotFound`）→ スカラー索引化できる型（`IndexKindMismatch`）→ 照合の可否
/// （`IndexCollationNotSupported`）→ UNIQUE の列型（`IndexKindMismatch`）→ 件数上限
/// （`IndexLimitExceeded`）→ UNIQUE かつ `executor` ありなら実行者の文脈の実体だけの重複走査
/// （`UniqueConstraintViolation`）→ 保存 → 実行者の文脈の有効性の記録（Issue #3862・#3865）。
///
/// `executor` は実行者の文脈キー。他文脈の実体は読まず、有効性も書かない（欠落は「無効」と読まれ、
/// 次の実体化・REFRESH が判定する）。`None` は fail-closed で、走査も記録もせず宣言だけを保存する
/// （全文脈が無効のまま。一意性は以後の実体化・REFRESH が強制する）。
pub(crate) fn create_matview_index_in_txn(
    write_txn: &redb::WriteTransaction,
    def: &IndexDef,
    encoded: &[u8],
    executor: Option<&ContextKey>,
    limits: ObjectCountLimits,
) -> Result<()> {
    let mv = load_def_in_txn(write_txn, &def.table)?
        .ok_or_else(|| CatalogError::ViewNotFound(def.table.clone()))?;
    if matches!(def.kind, IndexKind::Hnsw(_)) {
        return Err(CatalogError::IndexKindMismatch(
            "USING hnsw is not supported on materialized views".to_string(),
        ));
    }
    // GIN 相当索引（Issue #2206・INDEX-8）も matview へは宣言しない（HNSW と同じ扱い）。
    if matches!(def.kind, IndexKind::Gin(_)) {
        return Err(CatalogError::IndexKindMismatch(
            "USING gin is not supported on materialized views".to_string(),
        ));
    }
    let mut positions = Vec::with_capacity(def.columns.len());
    for col in &def.columns {
        let (pos, column) = mv
            .columns
            .iter()
            .enumerate()
            .find(|(_, c)| &c.name == col)
            .ok_or_else(|| CatalogError::ColumnNotFound(col.clone()))?;
        if !is_declarable_scalar_index_type(&column.ty) {
            return Err(CatalogError::IndexKindMismatch(format!(
                "column {col} cannot be declared as a scalar index target"
            )));
        }
        positions.push(pos);
    }
    // 照合の可否（照合を持てない型への COLLATE は 42804）。列の存在・型は上で確認済み。
    validate_index_columns(def, &TableSchema::new(mv.name.clone(), mv.columns.clone()))?;
    if def.unique {
        for (col, &pos) in def.columns.iter().zip(&positions) {
            let allowed = mv
                .columns
                .get(pos)
                .is_some_and(|c| c.ty.is_unique_constraint_allowed());
            if !allowed {
                return Err(CatalogError::IndexKindMismatch(format!(
                    "column {col} cannot be used in a unique index"
                )));
            }
        }
        if unique_index_columns_for_matview_in_txn(write_txn, &def.table)?.len()
            >= MAX_UNIQUE_CONSTRAINTS
        {
            return Err(CatalogError::IndexLimitExceeded(
                "too many unique indexes on the materialized view".to_string(),
            ));
        }
    }
    {
        let table = write_txn.open_table_logged(INDEX_CATALOG_TABLE)?;
        if table.len()? >= MAX_INDEX_COUNT as u64
            || super::object_count::relation_limit_reached(write_txn, &def.name, limits, &table)?
        {
            return Err(CatalogError::IndexLimitExceeded(
                "too many indexes".to_string(),
            ));
        }
    }
    if let (true, Some(key)) = (def.unique, executor) {
        if executor_entity_violates_unique_in_txn(
            write_txn,
            &def.table,
            &mv.columns,
            &positions,
            key,
        )? {
            return Err(CatalogError::UniqueConstraintViolation);
        }
    }
    {
        let mut table = write_txn.open_table_logged(INDEX_CATALOG_TABLE)?;
        table.insert(def.name.as_str(), encoded)?;
    }
    super::oid_ddl::register_created_in_txn(
        write_txn,
        super::oid_ledger::OidObjectKind::Index,
        &def.name,
    )?;
    if let (true, Some(key)) = (def.unique, executor) {
        // 実行者の文脈の走査が成功した（違反なし）ので、その文脈だけでこの索引を有効にする。
        let current = matview_unique_index_defs_in_txn(write_txn, &def.table)?;
        unique_validity::mark_index_valid_for_context_in_txn(write_txn, def, &current, key)?;
    }
    Ok(())
}

/// 全文脈の実体の入力検査（文脈数上限・文脈キー重複・文脈ごとの行数上限）を行い、
/// 文脈キーを返す。確保・書き込みより前に呼ぶ。行数は文脈ごとに数え、合計では数えない。
fn check_entities(
    entities: &[(PolicyContext, Vec<Vec<Value>>)],
    max_rows_per_context: usize,
) -> Result<Vec<ContextKey>> {
    if entities.len() > MAX_MATVIEW_CONTEXTS {
        return Err(CatalogError::ViewLimitExceeded(
            "too many materialized view contexts".to_string(),
        ));
    }
    let row_limit = max_rows_per_context.min(MAX_RESULT_ROWS_HARD_CAP);
    let keys: Vec<ContextKey> = entities
        .iter()
        .map(|(ctx, _)| ContextKey::from_context(ctx))
        .collect();
    for (i, key) in keys.iter().enumerate() {
        if keys.iter().take(i).any(|k| k == key) {
            return Err(CatalogError::Invalid(
                "duplicate materialized view context".to_string(),
            ));
        }
    }
    if entities.iter().any(|(_, rows)| rows.len() > row_limit) {
        return Err(CatalogError::ViewLimitExceeded(
            "materialized view result exceeds row limit".to_string(),
        ));
    }
    Ok(keys)
}

/// matview `name` の既存実体（メタ・行表）を消して `entities` を書く（write txn 内）。
/// `keys` は [`check_entities`] が `entities` と同じ並びで返したもの。定義の `populated` と
/// 世代の更新は呼び出し元が行う。
fn write_entities_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    columns: &[ColumnDef],
    entities: &[(PolicyContext, Vec<Vec<Value>>)],
    keys: &[ContextKey],
) -> Result<()> {
    let schema = TableSchema::new(name.to_string(), columns.to_vec());
    // 置き場所は定義の現行の世代・版（同じ txn・同じ blob）から引く。世代 0（未帰属）へは実体を書かない
    // （確保・符号化・消去の前に拒否し、部分書き込みを残さない。Issue #3937）。
    let resolved = resolve_in(write_txn, name)?;
    let (target, generation) = match resolved {
        Resolved::At(loc, version) => (Some((loc, version)), loc.generation()),
        _ => (None, 0),
    };
    if !entities.is_empty() && target.is_none() {
        return Err(entity_location::unattributed());
    }
    // UNIQUE 索引宣言があれば、旧実体を消す前に文脈ごとの一意性を検査する（違反は呼び出し元が
    // txn ごと破棄するため旧実体が残る。1 行以下の文脈は重複しようがないので索引を読まない）。
    // 検査した宣言の集合から、記録する有効エントリも導く（Issue #3862。記録 ⊆ 検査済み）。
    let mut validity: Option<Vec<u8>> = None;
    if !entities.is_empty() {
        let defs = matview_unique_index_defs_in_txn(write_txn, name)?;
        let sets = unique_column_sets(&defs, columns)?;
        if entities.iter().any(|(_, rows)| rows.len() >= 2) {
            for (_, rows) in entities {
                enforce_unique_rows(&sets, rows, false)?;
            }
        }
        validity = unique_validity::encode_eligible_entries(&defs, generation)?;
    }
    delete_all_meta_in_txn(write_txn, name, generation)?;
    delete_rows_table_in_txn(write_txn, name, generation)?;
    let Some((loc, version)) = target else {
        return Ok(());
    };
    let table_name = loc.rows_table_name();
    let rows_def: MatviewRowsDef = TableDefinition::new(&table_name);
    let mut rows_table = write_txn.open_table_logged(rows_def)?;
    let mut meta_table = write_txn.open_table_logged(GENERATION_ENTITY_META_TABLE)?;
    for ((ctx, rows), key) in entities.iter().zip(keys) {
        for (i, values) in rows.iter().enumerate() {
            let encoded =
                row_codec::encode_row(&schema, ctx.tenant_id(), Visibility::Private, values)
                    .map_err(|_| {
                        CatalogError::Invalid(
                            "materialized view row does not match its columns".to_string(),
                        )
                    })?;
            rows_table.insert((key.as_bytes(), i as u64), encoded.as_slice())?;
        }
        meta_table.insert(
            (name, loc.meta_key(key).as_slice()),
            entity_location::encode_meta_v2(version, rows.len() as u64).as_slice(),
        )?;
        // 行・メタの書き込み後に失敗しうるのはストレージエラーだけ（論理エラーは上で確定済み）。
        unique_validity::set_context_unique_validity_in_txn(
            write_txn,
            name,
            key,
            validity.as_deref(),
        )?;
    }
    Ok(())
}

/// 定義の登録と（`entities` が `Some` なら）全文脈の実体の書き込みを、呼び出し元の write txn
/// 内で行う（`CREATE MATERIALIZED VIEW`。TABLE-42 (2)(3)・Issue #1664）。commit は呼び出し元が
/// 1 回だけ行う。`def.populated` は `entities.is_some()` で上書きする。入力の検査
/// （文脈キー重複は `Invalid`、文脈数・行数の超過は `ViewLimitExceeded`）と符号化のいずれかが失敗
/// したら `Err` を返す。呼び出し元は txn を破棄して副作用をゼロにする。世代も本関数内で bump する。
pub(crate) fn create_materialized_view_in_txn(
    write_txn: &redb::WriteTransaction,
    def: &MaterializedViewDef,
    entities: Option<&[ContextEntity]>,
    max_rows_per_context: usize,
) -> Result<()> {
    let mut def = def.clone();
    def.populated = entities.is_some();
    let keys = match entities {
        Some(e) => check_entities(e, max_rows_per_context)?,
        None => Vec::new(),
    };
    validate_encode_def_v1_layout(&def)?;
    super::namespace::ensure_key_schema_alive_in_txn(write_txn, &def.name)?;
    insert_def_in_txn(write_txn, &def, ObjectCountLimits::default())?;
    if let Some(e) = entities {
        write_entities_in_txn(write_txn, &def.name, &def.columns, e, &keys)?;
    }
    // commit 記録（SQL-38・Issue #2404）: スキーマ・カタログ・実体を変える書き込みは DDL として記録する。
    crate::storage::commit_log::note_ddl(write_txn, &def.name);
    bump_table_generation_in_txn(write_txn, &def.name)?;
    Ok(())
}

/// 文脈ごとに評価・保存する逐次書き込み用に、定義の登録と既存実体の消去だけを行う
/// （`CREATE MATERIALIZED VIEW ... WITH DATA` の第 1 段。Issue #1664）。
/// 続けて文脈ごとに [`write_context_entity_in_txn`] を呼び、最後に
/// [`finish_streamed_create_in_txn`] で世代を bump する。commit は呼び出し元が 1 回だけ行い、
/// 途中で失敗したら txn を破棄して副作用をゼロにする。
pub(crate) fn begin_streamed_create_in_txn(
    write_txn: &redb::WriteTransaction,
    def: &MaterializedViewDef,
    limits: ObjectCountLimits,
) -> Result<()> {
    validate_encode_def_v1_layout(def)?;
    // 解析と書き込みの間に SCHEMA が消えた場合の孤児を防ぐ（内部キーの作成先。Issue #3287）。
    super::namespace::ensure_key_schema_alive_in_txn(write_txn, &def.name)?;
    insert_def_in_txn(write_txn, def, limits)?;
    if def.populated {
        let generation = current_generation_in(write_txn, &def.name)?;
        delete_all_meta_in_txn(write_txn, &def.name, generation)?;
        delete_rows_table_in_txn(write_txn, &def.name, generation)?;
    }
    Ok(())
}

/// `REFRESH MATERIALIZED VIEW` の第 1 段の前半（TABLE-42・Issue #1665）。渡された読み取り源（書き込みの占有を取る前の
/// 確定済みスナップショットか、呼び出し元の write txn。Issue #4665）から定義だけを読んで返す（何も消さない）。`CONCURRENTLY` の適格判定は旧実体の有効性を読むため、
/// 消去（[`clear_entities_for_refresh_in_txn`]）より前に行う必要がある（Issue #3864）。
/// 定義が無ければ `ViewNotFound`（表・ビュー・索引の名前との区別は呼び出し元が行う）。
pub(crate) fn load_refresh_def_in_txn<R: ReadSource>(
    src: &R,
    name: &str,
) -> Result<MaterializedViewDef> {
    validate_relation_key(name)?;
    load_def_and_lineage_in(src, name).map(|(def, _)| def)
}

/// 世代 0（移行前の v1 定義）専用の同期削除。全文脈の旧実体（メタ・行表）を消す。世代 0 は世代を進められず
/// 掃除要求の鍵にもできない（0 は予約値）ため、`REFRESH ... WITH NO DATA` はこの経路に限り従来どおり同じ txn で
/// 消す（Issue #3948。v1 は open 時の移行〔#3938〕より前にしか存在しない過渡状態）。`WITH DATA` は全文脈を消さず、
/// 実行者の文脈を [`replace_context_entity_in_txn`] で入れ替え、他文脈は旧実体を残す（#3943）。
/// 同じ txn 内の変更なので、commit 前に失敗して txn を破棄すれば旧実体はそのまま残る。
fn clear_entities_for_refresh_in_txn(write_txn: &redb::WriteTransaction, name: &str) -> Result<()> {
    let generation = current_generation_in(write_txn, name)?;
    delete_all_meta_in_txn(write_txn, name, generation)?;
    delete_rows_table_in_txn(write_txn, name, generation)?;
    Ok(())
}

/// `REFRESH ... WITH NO DATA` の無効化（TABLE-42。Issue #3948。設計記録 `docs/design/matview-materialization-boundary.md`
/// の 3.8）。実行者の txn が書く物を「新しい世代・初期の版への定義の更新」と「旧世代の掃除要求 1 件」に限る
/// （帰属待ちの旧レイアウトがあれば、その帰属の記録 1 件を加える）。実体メタ・行表・印・一意性の有効性には触れないので、
/// 書き込み量は他テナントの実体量・文脈数に依存しない。旧世代の物理削除は掃除ジョブ（#3949）が行う。
/// `populated` と表単位の世代の bump は呼び出し元の [`finish_streamed_refresh_in_txn`] が担う。
///
/// 旧レイアウトは世代を進める前に旧世代へ結び付ける（`drop_materialized_view_with` と同じ点検査）。怠ると、
/// 新しい世代にメタが無いため「帰属待ち」と判定され、後の `WITH DATA` で旧データが他文脈へ復活する。
/// 世代 0 は世代を持てないため [`clear_entities_for_refresh_in_txn`] の同期削除にする。
/// 失敗（溢れ・破損・要求の拒否）は `Err` で、呼び出し元が txn を破棄する（旧状態が残る。fail-closed）。
pub(crate) fn retire_generation_for_no_data_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
) -> Result<()> {
    let current = lineage::read_lineage_in(write_txn, name)?
        .ok_or_else(|| CatalogError::ViewNotFound(name.to_string()))?;
    if current.generation == 0 {
        return clear_entities_for_refresh_in_txn(write_txn, name);
    }
    let recorded = entity_location::recorded_attribution_in(write_txn, name)?;
    let legacy_present = recorded.is_none() && legacy_layout_present_in(write_txn, name)?;
    if legacy_present {
        entity_location::record_legacy_attribution_in_txn(write_txn, name, current.generation)?;
    }
    let (retired, next) = lineage::advance_generation_in_txn(write_txn, name)?;
    cleanup_requests::record_cleanup_request_in_txn(write_txn, name, retired.generation)?;
    // 別の世代 r への帰属記録は、r の要求が通常は既にある。無ければ DROP と同じく書くが、現行以上の世代
    // （破損）の要求は作らない（生きた世代を掃除させない。整合検査の報告に任せる）。
    if let Some(r) = recorded.filter(|r| *r != retired.generation && *r < next.generation) {
        cleanup_requests::record_cleanup_request_in_txn(write_txn, name, r)?;
    }
    Ok(())
}

/// 第 1 段の合成（[`load_refresh_def_in_txn`] → [`clear_entities_for_refresh_in_txn`]）。本番の REFRESH は
/// 前提検査を挟むため 2 段を直接呼ぶ。単体テストが 1 呼び出しで第 1 段を行うために残す。
#[cfg(test)]
pub(crate) fn begin_streamed_refresh_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
) -> Result<MaterializedViewDef> {
    let def = load_refresh_def_in_txn(write_txn, name)?;
    clear_entities_for_refresh_in_txn(write_txn, name)?;
    Ok(def)
}

/// `REFRESH` の最終段。`populated` を定義へ書き戻し、表単位の世代を同じ txn 内で bump する
/// （commit は呼び出し元が 1 回だけ行う）。
pub(crate) fn finish_streamed_refresh_in_txn(
    write_txn: &redb::WriteTransaction,
    def: &MaterializedViewDef,
    populated: bool,
) -> Result<()> {
    store_populated_in_txn(write_txn, &def.name, populated)?;
    // commit 記録（SQL-38・Issue #2404）: スキーマ・カタログ・実体を変える書き込みは DDL として記録する。
    crate::storage::commit_log::note_ddl(write_txn, &def.name);
    bump_table_generation_in_txn(write_txn, &def.name)?;
    Ok(())
}

/// `write_context_entity_in_txn` の失敗が「その文脈だけの検証・符号化失敗」（書き込み前に確定し、
/// txn に何も残さない）かを返す。真なら呼び出し元は他文脈の失敗として隠してよい。偽（ストレージ
/// エラー等）は部分書き込みが txn に残りうるため、呼び出し元は txn 全体を破棄して返す（fail-closed）。
pub(crate) fn is_context_local_failure(e: &CatalogError) -> bool {
    matches!(
        e,
        CatalogError::Invalid(_)
            | CatalogError::ViewLimitExceeded(_)
            | CatalogError::UniqueConstraintViolation
    )
}

/// 1 文脈分の実体を write txn へ書く。評価結果の行値を呼び出し元が即座に解放できるよう、
/// 文脈ごとに検査（文脈数上限・キー重複・行数上限）と符号化を済ませる。`seen` は書き込み済みの
/// 文脈キーで、重複検出と文脈数上限の判定に使う。
///
/// `interruptible` は Tx 内の `CREATE MATERIALIZED VIEW` だけが真にする（符号化・一意性検査・挿入の各行ループで、
/// 間引き付きの期限・切断の確認をする。検出した中断は [`CatalogError::Interrupted`] で返り、
/// [`is_context_local_failure`] には落ちず、文脈によらず呼び出し元が `57014`〔Tx の持続時間なら `54000`〕で
/// 伝播する）。autocommit・REFRESH は偽で、確認を足さず main と同じ。
pub(crate) fn write_context_entity_in_txn(
    write_txn: &redb::WriteTransaction,
    def: &MaterializedViewDef,
    ctx: &PolicyContext,
    rows: &[Vec<Value>],
    seen: &mut Vec<ContextKey>,
    max_rows_per_context: usize,
    interruptible: bool,
) -> Result<()> {
    // 置き場所は同じ txn の定義の世代・版から引く。世代 0（未帰属）は固定文言の `CorruptSchema` で拒否し
    // （文脈ローカルの失敗ではないので隠されない。Issue #3937）、確保・符号化の前に判定する。
    let (loc, version) = resolve_for_write(write_txn, &def.name)?;
    if seen.len() >= MAX_MATVIEW_CONTEXTS {
        return Err(CatalogError::ViewLimitExceeded(
            "too many materialized view contexts".to_string(),
        ));
    }
    let key = ContextKey::from_context(ctx);
    if seen.contains(&key) {
        return Err(CatalogError::Invalid(
            "duplicate materialized view context".to_string(),
        ));
    }
    if rows.len() > max_rows_per_context.min(MAX_RESULT_ROWS_HARD_CAP) {
        return Err(CatalogError::ViewLimitExceeded(
            "materialized view result exceeds row limit".to_string(),
        ));
    }
    // UNIQUE 索引宣言を 1 回だけ読み、検査と有効性の記録（Issue #3862）の両方をこの結果から導く。
    let defs = matview_unique_index_defs_in_txn(write_txn, &def.name)?;
    let sets = unique_column_sets(&defs, &def.columns)?;
    if rows.len() >= 2 {
        // この文脈の行だけで一意性を検査する（他文脈とは比較しない）。
        enforce_unique_rows(&sets, rows, interruptible)?;
    }
    // 書き込み後に論理エラーを返す余地を残さないよう、記録する値は書き込み前に符号化しておく。
    let validity = unique_validity::encode_eligible_entries(&defs, loc.generation())?;
    // 符号化前提（テナント ID の非空・長さ上限）は行数に関係なく先に検査する。行ループ内だけで
    // 検査すると行 0 件の文脈で素通りし、行ありの文脈と成否が分かれる（空・非空の parity 崩れ）。
    if ctx.tenant_id().is_empty() || u8::try_from(ctx.tenant_id().len()).is_err() {
        return Err(CatalogError::Invalid(
            "materialized view row does not match its columns".to_string(),
        ));
    }
    let schema = TableSchema::new(def.name.clone(), def.columns.clone());
    // 符号化の失敗（テナント ID 長などの文脈依存の要因）で部分的な行を残さないよう、
    // 行表へ書く前に全行を符号化する。失敗時は何も書かない（呼び出し元が他文脈の失敗を隠せる）。
    let mut encoded_rows: Vec<Vec<u8>> = Vec::new();
    encoded_rows
        .try_reserve_exact(rows.len())
        .map_err(|_| CatalogError::Invalid("materialized view allocation failed".to_string()))?;
    for values in rows {
        if interruptible {
            crate::interrupt::check_reason().map_err(CatalogError::Interrupted)?;
        }
        let encoded = row_codec::encode_row(&schema, ctx.tenant_id(), Visibility::Private, values)
            .map_err(|_| {
                CatalogError::Invalid(
                    "materialized view row does not match its columns".to_string(),
                )
            })?;
        encoded_rows.push(encoded);
    }
    let table_name = loc.rows_table_name();
    let rows_def: MatviewRowsDef = TableDefinition::new(&table_name);
    let mut rows_table = write_txn.open_table_logged(rows_def)?;
    let mut meta_table = write_txn.open_table_logged(GENERATION_ENTITY_META_TABLE)?;
    for (i, encoded) in encoded_rows.iter().enumerate() {
        if interruptible {
            crate::interrupt::check_reason().map_err(CatalogError::Interrupted)?;
        }
        rows_table.insert((key.as_bytes(), i as u64), encoded.as_slice())?;
    }
    meta_table.insert(
        (def.name.as_str(), loc.meta_key(&key).as_slice()),
        entity_location::encode_meta_v2(version, rows.len() as u64).as_slice(),
    )?;
    // この文脈の実体が、適格な UNIQUE 索引すべてを満たすと確かめた結果を記録する（無ければ古い状態を消す。
    // 書き換えた文脈が古い「有効」を引き継がない多重防御を兼ねる）。ここから先はストレージエラーだけを返す
    // （文脈ローカルの失敗に分類される論理エラーを書き込み後に返すと、隠した文脈に行が残るため）。
    unique_validity::set_context_unique_validity_in_txn(
        write_txn,
        &def.name,
        &key,
        validity.as_deref(),
    )?;
    seen.push(key);
    Ok(())
}

/// 現行の世代 `generation` に対し、旧レイアウトの実体が「帰属待ちの状態」か（記録が無く、旧レイアウトのメタが
/// あり、世代つきのメタが 1 件も無い）。1 文脈のジョブ（#3940）が書く前に判定する。この状態で 1 文脈だけ世代つきの
/// メタを書くと判定が偽へ変わり、他の全文脈の旧実体が読めなくなる（`55000`）ため、ジョブは書かずに失敗にして
/// 移行（#3938）を待つ。世代 0 は偽。
pub(crate) fn legacy_layout_pending_in<S: ReadSource>(
    src: &S,
    name: &str,
    generation: u64,
) -> Result<bool> {
    entity_location::legacy_pending_in(src, name, generation)
}

/// 現行の世代の、文脈 `key` の世代つきメタの版（無ければ `None`）。1 文脈のジョブ（#3940）が、実体が自分の版より
/// 新しいかを判定する（TABLE-42 のポインタ）。他文脈のキーには触れない。形式の違反は `CorruptSchema`。
pub(crate) fn context_entity_version_in<S: ReadSource>(
    src: &S,
    name: &str,
    key: &ContextKey,
) -> Result<Option<u64>> {
    match resolve_in(src, name)? {
        Resolved::At(loc, _) => {
            entity_location::read_generation_meta_version_in(src, name, loc, key)
        }
        _ => Ok(None),
    }
}

/// 1 文脈の旧実体の行表の範囲（`(key, 0)..=(key, u64::MAX)`）を消す。範囲の件数は
/// [`MAX_RESULT_ROWS_HARD_CAP`] で有界にし、超過は `CorruptSchema`（他文脈の行には触れない）。表が無ければ何もしない。
fn remove_context_rows_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    key: &ContextKey,
) -> Result<()> {
    let rows_def: MatviewRowsDef = TableDefinition::new(table_name);
    let present = {
        let table = match ReadSource::open_table(write_txn, rows_def) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let mut n = 0usize;
        for item in table.range((key.as_bytes(), 0u64)..=(key.as_bytes(), u64::MAX))? {
            item?;
            n = n.saturating_add(1);
            if n > MAX_RESULT_ROWS_HARD_CAP {
                return Err(corrupt("materialized view entity row count out of range"));
            }
        }
        n > 0
    };
    if present {
        let mut table = write_txn.open_table_logged(rows_def)?;
        table.retain_in(
            (key.as_bytes(), 0u64)..=(key.as_bytes(), u64::MAX),
            |_, _| false,
        )?;
    }
    Ok(())
}

/// 文脈 `key` の現行の世代の旧実体（メタ・行・一意性の有効性。記録が現行の世代と一致するときは旧レイアウトの
/// 同じ文脈ぶんも）だけを消す。全文脈を消す [`delete_all_meta_in_txn`]・[`delete_rows_table_in_txn`] は呼ばない
/// （他文脈のメタ・行・有効性に触れない。TABLE-42・#3940）。削除量はこの文脈の旧実体の行数で、
/// [`MAX_RESULT_ROWS_HARD_CAP`] で有界。
fn delete_context_entity_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    loc: entity_location::EntityLocation<'_>,
    key: &ContextKey,
) -> Result<()> {
    unique_validity::remove_context_unique_validity_in_txn(write_txn, name, key)?;
    let meta_present = match ReadSource::open_table(write_txn, GENERATION_ENTITY_META_TABLE) {
        Ok(t) => t.get((name, loc.meta_key(key).as_slice()))?.is_some(),
        Err(redb::TableError::TableDoesNotExist(_)) => false,
        Err(e) => return Err(e.into()),
    };
    if meta_present {
        let mut meta = write_txn.open_table_logged(GENERATION_ENTITY_META_TABLE)?;
        meta.remove((name, loc.meta_key(key).as_slice()))?;
    }
    remove_context_rows_in_txn(write_txn, &loc.rows_table_name(), key)?;
    // 旧レイアウトが現行の世代へ帰属済みなら、同じ文脈の旧メタ・旧行も消す（世代つきのメタが先に勝つので
    // 読み取りは変わらないが、後で世代つきのメタだけが消えたときの旧実体の復活を防ぐ）。
    if entity_location::recorded_attribution_in(write_txn, name)? == Some(loc.generation()) {
        let legacy_present = match ReadSource::open_table(write_txn, LEGACY_ENTITY_META_TABLE) {
            Ok(t) => t.get((name, key.as_bytes()))?.is_some(),
            Err(redb::TableError::TableDoesNotExist(_)) => false,
            Err(e) => return Err(e.into()),
        };
        if legacy_present {
            let mut meta = write_txn.open_table_logged(LEGACY_ENTITY_META_TABLE)?;
            meta.remove((name, key.as_bytes()))?;
        }
        remove_context_rows_in_txn(write_txn, &legacy_rows_table_name(name), key)?;
        // 最後の文脈の旧メタを消した txn が、旧行表と帰属の記録を後始末する（REFRESH は他文脈の旧実体を残すので、
        // 全文脈を消す経路が無くなった。#3943）。範囲の先頭 1 件の点検と空に近い表の削除だけで、件数に依存しない。
        if !entity_location::meta_present_in(write_txn, LEGACY_ENTITY_META_TABLE, name, None)? {
            let legacy_name = legacy_rows_table_name(name);
            let legacy: MatviewRowsDef = TableDefinition::new(&legacy_name);
            write_txn.delete_table_logged(legacy)?;
            entity_location::remove_legacy_attribution_in_txn(write_txn, name)?;
        }
    }
    Ok(())
}

/// 1 文脈の実体を入れ替える（TABLE-42 のポインタ。#3940）。この文脈の現行の世代の旧実体だけを消してから、
/// 既存の [`write_context_entity_in_txn`] で新しい実体を書く（第 2 の書き込み経路を作らない。一意性の検査と
/// 有効性の記録も同じ txn で掛かる）。他文脈のメタ・行・有効性・印には触れない。呼び出し元（1 文脈のジョブと、
/// REFRESH ... WITH DATA の実行者の文脈。#3943）は、評価・再確認と同じ write txn で呼び、commit・破棄は呼び出し元が担う。
/// 旧レイアウトが「帰属待ちの状態」のとき（[`legacy_layout_pending_in`]）は、書かずに固定文言の `CorruptSchema`
/// （他の全文脈の旧実体を読めなくしない）。世代 0・定義なしも `CorruptSchema`（書く前に判定する）。
///
/// `interruptible` は Tx 内の REFRESH だけが真（行ループで期限・切断を確認する）。
///
/// 注意: `Err` を返した時点で、旧実体の削除が txn に残っていることがある（削除の後の検査・符号化・一意性の
/// 失敗）。呼び出し元は `Err` では必ず txn を破棄する。REFRESH の他文脈のように
/// [`is_context_local_failure`] を「飛ばしてよい」と扱って commit に進むと、旧実体の削除だけが確定する。
pub(crate) fn replace_context_entity_in_txn(
    write_txn: &redb::WriteTransaction,
    def: &MaterializedViewDef,
    ctx: &PolicyContext,
    rows: &[Vec<Value>],
    max_rows_per_context: usize,
    interruptible: bool,
) -> Result<()> {
    let (loc, _) = resolve_for_write(write_txn, &def.name)?;
    if entity_location::legacy_pending_in(write_txn, &def.name, loc.generation())? {
        return Err(corrupt(
            "materialized view entities are pending legacy attribution",
        ));
    }
    let key = ContextKey::from_context(ctx);
    delete_context_entity_in_txn(write_txn, &def.name, loc, &key)?;
    write_context_entity_in_txn(
        write_txn,
        def,
        ctx,
        rows,
        &mut Vec::new(),
        max_rows_per_context,
        interruptible,
    )
}

/// 逐次書き込みの最終段。表単位の世代を同じ txn 内で bump する。
pub(crate) fn finish_streamed_create_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
) -> Result<()> {
    // commit 記録（SQL-38・Issue #2404）: スキーマ・カタログ・実体を変える書き込みは DDL として記録する。
    crate::storage::commit_log::note_ddl(write_txn, name);
    bump_table_generation_in_txn(write_txn, name)?;
    Ok(())
}

/// 定義を 1 回だけ点 `get` し、同じ blob から定義の復号と世代・版を読む（世代の判定と定義が食い違わない）。
fn load_def_and_lineage_in<R: ReadSource>(
    read_txn: &R,
    name: &str,
) -> Result<(MaterializedViewDef, MatviewLineage)> {
    let table = match read_txn.open_table(MATERIALIZED_VIEWS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => {
            return Err(CatalogError::ViewNotFound(name.to_string()));
        }
        Err(e) => return Err(e.into()),
    };
    let guard = table
        .get(name)?
        .ok_or_else(|| CatalogError::ViewNotFound(name.to_string()))?;
    let lineage = lineage::lineage_of_bytes(guard.value())?;
    Ok((decode_materialized_view_def(name, guard.value())?, lineage))
}

/// 文脈 `key` の現行世代のメタを点読みする（世代つきを先に、無ければ帰属済みの旧レイアウト #3938。
/// 世代 0 は旧レイアウトのみ）。戻り値は（件数, 行表名）。他文脈のキーは読まない（旧レイアウトの
/// 帰属判定の先頭点検を除く）。
fn read_context_meta_in<R: ReadSource>(
    read_txn: &R,
    name: &str,
    lineage: MatviewLineage,
    key: &ContextKey,
) -> Result<Option<(u64, String)>> {
    match resolved_of(name, lineage) {
        Resolved::At(loc, definition_version) => {
            entity_location::read_meta_in(read_txn, name, loc, definition_version, key)
        }
        Resolved::Unattributed => entity_location::read_unattributed_meta_in(read_txn, name, key),
        Resolved::NoDefinition => Ok(None),
    }
}

/// 実行者の文脈 `ctx` が「実体化済み」か（`populated` 真かつ現行世代の自分のメタが読めて decode できる）。
/// `read_materialized_view_in` が `Some` を返す条件のうち行の読み出しを除いたものと同じ述語。
/// - 他文脈の状態は読まない。
/// - 破損・形式違反は `Ok(false)`（fail-closed）。`Err` は定義の欠如（`ViewNotFound`）と I/O エラーだけ。
pub(crate) fn context_materialized_in<R: ReadSource>(
    read_txn: &R,
    name: &str,
    ctx: &PolicyContext,
) -> Result<bool> {
    validate_relation_key(name)?;
    let (def, lineage) = match load_def_and_lineage_in(read_txn, name) {
        Ok(v) => v,
        Err(CatalogError::CorruptSchema(_)) => return Ok(false),
        Err(e) => return Err(e),
    };
    if !def.populated {
        return Ok(false);
    }
    let key = ContextKey::from_context(ctx);
    match read_context_meta_in(read_txn, name, lineage, &key) {
        Ok(found) => Ok(found.is_some()),
        Err(CatalogError::CorruptSchema(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// `ctx` に対応する実体を、呼び出し元の読み取り源 `read_txn` から読む。定義が無ければ
/// `Err(ViewNotFound)`、その文脈の実体が無ければ `Ok(None)`（未実体化）。確定済みスナップ
/// ショットでも明示トランザクション／実体化中の write txn でも同じコードで読めるよう
/// [`ReadSource`] を取る。破損（件数不一致・ヘッダのテナント／可視性不一致・decode 失敗）は
/// 行を返さず `CorruptSchema`（fail-closed）。
pub(crate) fn read_materialized_view_in<R: ReadSource>(
    read_txn: &R,
    name: &str,
    ctx: &PolicyContext,
) -> Result<Option<MaterializedViewEntity>> {
    validate_relation_key(name)?;
    let (def, resolved) = load_def_and_lineage_in(read_txn, name)?;
    // 未実体化（`populated` 偽）は、実体を見る前に全文脈で `Ok(None)`（`55000`）。世代が違う実体・
    // 世代 0（未帰属の v1）は旧レイアウトだけを読み取り専用で読む（Issue #3938）。世代が違う実体は読まない（Issue #3937）。
    if !def.populated {
        return Ok(None);
    }
    let key = ContextKey::from_context(ctx);
    let found = read_context_meta_in(read_txn, name, resolved, &key)?;
    let Some((row_count, rows_table_name)) = found else {
        return Ok(None);
    };
    let expected = row_count as usize;
    let schema = TableSchema::new(name.to_string(), def.columns.clone());
    let rows_def: MatviewRowsDef = TableDefinition::new(&rows_table_name);
    let rows_table = match read_txn.open_table(rows_def) {
        Ok(t) => Some(t),
        Err(redb::TableError::TableDoesNotExist(_)) => None,
        Err(e) => return Err(e.into()),
    };
    let mut rows: Vec<Vec<Value>> = Vec::new();
    rows.try_reserve_exact(expected)
        .map_err(|_| corrupt("materialized view allocation failed"))?;
    if let Some(rows_table) = rows_table {
        let lo = (key.as_bytes(), 0u64);
        let hi = (key.as_bytes(), u64::MAX);
        for entry in rows_table.range::<(&[u8], u64)>(lo..=hi)? {
            let (k, v) = entry?;
            if rows.len() >= expected || k.value().1 != rows.len() as u64 {
                return Err(corrupt("materialized view entity row count mismatch"));
            }
            let decoded = row_codec::decode_row(&schema, v.value())
                .map_err(|_| corrupt("materialized view entity row is corrupt"))?;
            if !ctx.is_owner(&decoded.tenant_id) || decoded.visibility != Visibility::Private {
                return Err(corrupt("materialized view entity header mismatch"));
            }
            rows.push(decoded.values);
        }
    }
    if rows.len() != expected {
        return Err(corrupt("materialized view entity row count mismatch"));
    }
    Ok(Some(MaterializedViewEntity {
        columns: def.columns,
        rows,
    }))
}

impl Storage {
    /// `name` が relation の名前空間（表・ビュー・索引・matview・SEQUENCE）で使用済みかを、**確定済みの
    /// スナップショット（read txn）の点引きだけ**で返す（何も作らず、書き込み用の表を開かない）。Tx 内の
    /// `CREATE MATERIALIZED VIEW [IF NOT EXISTS]` が、writer を取得した**後**に呼ぶ早期の存在確認専用
    /// （Issue #3555）。writer を保持している間は他の commit が無く、DDL を積む前の Tx ではスナップショットが write txn の起点と
    /// 一致する。DDL を積んだ後の CREATE は `core/txn_matview_ddl.rs` が write txn 上で確認する（Issue #4340）。
    /// 最終的な衝突判定（`42P07`・`IF NOT EXISTS` の skip）は `begin_streamed_create_in_txn` が write txn 上で行う。
    pub(crate) fn relation_name_taken_snapshot(&self, name: &str) -> Result<bool> {
        if self.relation_name_exists(name)? {
            return Ok(true);
        }
        let read_txn = self.db().begin_read()?;
        super::sequence::sequence_exists_in(&read_txn, name)
    }

    /// matview 定義を登録する（実体なし・`populated = false`）。判定順は同一 write txn 内で
    /// 名前の衝突（`TableAlreadyExists`）→ 参照先の存在（`TableNotFound`）→ 件数上限
    /// （`ViewLimitExceeded`）→ 保存。
    pub(crate) fn create_materialized_view(&self, def: &MaterializedViewDef) -> Result<()> {
        let mut def = def.clone();
        def.populated = false;
        validate_encode_def_v1_layout(&def)?;
        let write_txn = self
            .begin_write_txn_for(WriterUse::Statement)
            .map_err(super::convert_storage_error)?;
        insert_def_in_txn(&write_txn, &def, ObjectCountLimits::default())?;
        // commit 記録（SQL-38・Issue #2404）: スキーマ・カタログ・実体を変える書き込みは DDL として記録する。
        crate::storage::commit_log::note_ddl(&write_txn, &def.name);
        bump_table_generation_in_txn(&write_txn, &def.name)?;
        crate::recovery::commit_boundary::commit(write_txn).map_err(super::convert_storage_error)
    }

    /// matview 定義をスナップショット読み取りで取得する（無ければ `None`）。
    pub(crate) fn materialized_view_definition(
        &self,
        name: &str,
    ) -> Result<Option<MaterializedViewDef>> {
        validate_relation_key(name)?;
        let read_txn = self.db().begin_read()?;
        let table = match read_txn.open_table(MATERIALIZED_VIEWS_TABLE) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        match table.get(name)? {
            Some(g) => Ok(Some(decode_materialized_view_def(name, g.value())?)),
            None => Ok(None),
        }
    }

    /// matview 定義を既存の read txn（同一スナップショット）から取得する（無ければ `None`）。
    /// ビュー書き込みの書き換え（TABLE-43）が指紋と同じスナップショットで解決するために使う。
    pub(crate) fn materialized_view_definition_in(
        read_txn: &impl crate::storage::read_source::ReadSource,
        name: &str,
    ) -> Result<Option<MaterializedViewDef>> {
        validate_relation_key(name)?;
        let table = match read_txn.open_table(MATERIALIZED_VIEWS_TABLE) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let found = table.get(name)?;
        match found {
            Some(g) => Ok(Some(decode_materialized_view_def(name, g.value())?)),
            None => Ok(None),
        }
    }

    /// 全文脈の実体を 1 つの write txn で置き換える（`CREATE ... WITH DATA`〔#1664〕と
    /// `REFRESH`〔#1665〕が共用する原子的プリミティブ）。入力の検査（文脈キー重複は `Invalid`、
    /// 文脈数・文脈ごとの行数超過は `ViewLimitExceeded`）と行の符号化のいずれかが失敗したら
    /// txn を破棄し、旧実体をそのまま残す。行数は文脈ごとに数え、合計では数えない。
    pub(crate) fn replace_materialized_view_entities(
        &self,
        name: &str,
        entities: &[(PolicyContext, Vec<Vec<Value>>)],
        max_rows_per_context: usize,
    ) -> Result<()> {
        validate_relation_key(name)?;
        let keys = check_entities(entities, max_rows_per_context)?;
        let write_txn = self
            .begin_write_txn_for(WriterUse::Statement)
            .map_err(super::convert_storage_error)?;
        let def = load_def_in_txn(&write_txn, name)?
            .ok_or_else(|| CatalogError::ViewNotFound(name.to_string()))?;
        write_entities_in_txn(&write_txn, name, &def.columns, entities, &keys)?;
        store_populated_in_txn(&write_txn, name, true)?;
        // commit 記録（SQL-38・Issue #2404）: スキーマ・カタログ・実体を変える書き込みは DDL として記録する。
        crate::storage::commit_log::note_ddl(&write_txn, name);
        bump_table_generation_in_txn(&write_txn, name)?;
        crate::recovery::commit_boundary::commit(write_txn).map_err(super::convert_storage_error)
    }

    /// `WITH NO DATA` の記憶層の入口（テスト専用。本番の `REFRESH ... WITH NO DATA` は `core/matview_exec.rs` が
    /// 同じ [`retire_generation_for_no_data_in_txn`] ＋ [`finish_streamed_refresh_in_txn`] を 1 txn で呼ぶ）。
    /// 世代を進めて旧世代の掃除要求を書き、`populated = false` に戻す。旧実体の物理削除は掃除ジョブの仕事で、
    /// ここでは消さない（Issue #3948）。
    #[cfg(test)]
    pub(crate) fn clear_materialized_view_entities(&self, name: &str) -> Result<()> {
        validate_relation_key(name)?;
        let write_txn = self
            .begin_write_txn()
            .map_err(super::convert_storage_error)?;
        if load_def_in_txn(&write_txn, name)?.is_none() {
            return Err(CatalogError::ViewNotFound(name.to_string()));
        }
        retire_generation_for_no_data_in_txn(&write_txn, name)?;
        store_populated_in_txn(&write_txn, name, false)?;
        // commit 記録（SQL-38・Issue #2404）: スキーマ・カタログ・実体を変える書き込みは DDL として記録する。
        crate::storage::commit_log::note_ddl(&write_txn, name);
        bump_table_generation_in_txn(&write_txn, name)?;
        crate::recovery::commit_boundary::commit(write_txn).map_err(super::convert_storage_error)
    }

    /// `ctx` に対応する実体を読む。定義が無ければ `Err(ViewNotFound)`、その文脈の実体が無ければ
    /// `Ok(None)`（未実体化。SQL の `55000` への写像は呼び出し元 `core.rs`）。新しい read txn を
    /// 開いて [`read_materialized_view_in`] に委ねる薄いラッパー。
    #[cfg(test)]
    pub(crate) fn read_materialized_view(
        &self,
        name: &str,
        ctx: &PolicyContext,
    ) -> Result<Option<MaterializedViewEntity>> {
        let read_txn = self.db().begin_read()?;
        read_materialized_view_in(&read_txn, name, ctx)
    }

    /// matview 1 件を RESTRICT で削除する（[`Self::drop_materialized_views`] の薄いラッパー。
    /// 不在は `ViewNotFound`、matview を参照する別の matview があれば `DependentViewsExist`）。
    pub(crate) fn drop_materialized_view(&self, name: &str) -> Result<()> {
        self.drop_materialized_views(&[name.to_string()], false, DropBehavior::Restrict)
            .map(|_| ())
    }

    /// `DROP MATERIALIZED VIEW [IF EXISTS] n1[, n2 ...] [CASCADE | RESTRICT]`（TABLE-42 (5)・
    /// TABLE-37・TABLE-36 (4)、Issue #1667）。全体を 1 つの write txn・1 回の commit で適用し、
    /// 1 件でも失敗すれば何も削除しない（原子的）。`sql::ddl::execute_drop_materialized_view` が
    /// DDL 権限ゲートを通過した後に呼ぶ。
    ///
    /// 判定順: 識別子検証 → 解決（重複は除去。表・ビュー・索引の名前は `IF EXISTS` でも
    /// `WrongObjectKind`、不在は `IF EXISTS` なら skip、なければ `ViewNotFound`）→ 依存
    /// （`Restrict`: 同じ文に並べていない matview が参照元にしていれば `DependentViewsExist`。
    /// `Cascade`: 列挙層が返した依存 matview を依存する側から先に同じ txn で削除。依存を正確に
    /// 列挙できない場合は `DependentViewsExist`〔fail-closed〕）→ 削除。全件 skip なら commit せず
    /// 副作用ゼロ。報告・エラーには共有カタログの名前だけを含め、テナント・行の情報は含めない。
    pub(crate) fn drop_materialized_views(
        &self,
        names: &[String],
        if_exists: bool,
        behavior: DropBehavior,
    ) -> Result<DropMaterializedViewsReport> {
        for name in names {
            validate_relation_key(name)?;
        }
        let write_txn = self
            .begin_write_txn_for(WriterUse::Statement)
            .map_err(super::convert_storage_error)?;
        let report = drop_materialized_views_in_txn(&write_txn, names, if_exists, behavior, false)?;
        if report.dropped == 0 {
            // 副作用ゼロ。txn は commit せず破棄する。
            return Ok(report);
        }
        // 表単位の世代の bump は `drop_materialized_views_in_txn` が `bump_table_generation_in_txn` で済ませている。
        crate::recovery::commit_boundary::commit(write_txn)
            .map_err(super::convert_storage_error)?;
        Ok(report)
    }
}

/// [`Storage::drop_materialized_views`] の本体（commit はしない）。autocommit は専用 txn、Tx は共有 write txn で呼ぶ。
/// `interruptible` が真（Tx のみ）なら、解決・依存列挙・連鎖削除・実体の削除に間引き付きの確認点を置き、
/// DDL 印は最後の確認の後に 1 回だけ記録する（Issue #3707）。偽は従来どおり中断しない。
/// 全件 skip のときは何も書かず `dropped == 0` を返す。
pub(crate) fn drop_materialized_views_in_txn(
    write_txn: &redb::WriteTransaction,
    names: &[String],
    if_exists: bool,
    behavior: DropBehavior,
    interruptible: bool,
) -> Result<DropMaterializedViewsReport> {
    let mut targets: Vec<&str> = Vec::new();
    for name in names {
        validate_relation_key(name)?;
        if !targets.contains(&name.as_str()) {
            targets.push(name.as_str());
        }
    }
    let check = |site: &'static str| -> Result<()> {
        if interruptible {
            crate::interrupt::check_reason_at(site).map_err(CatalogError::Interrupted)?;
        }
        Ok(())
    };
    let mut existing: Vec<&str> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    for &name in &targets {
        check("matview_drop_resolve")?;
        if super::materialized_view_exists_in_txn(write_txn, name)? {
            existing.push(name);
        } else if super::table_exists_in_txn(write_txn, name)?
            || super::view_exists_in_txn(write_txn, name)?
            || super::index_name_exists_in_txn(write_txn, name)?
            || super::sequence::sequence_exists_in_txn(write_txn, name)?
        {
            return Err(CatalogError::WrongObjectKind(name.to_string()));
        } else if if_exists {
            skipped.push(name.to_string());
        } else {
            return Err(CatalogError::ViewNotFound(name.to_string()));
        }
    }
    if existing.is_empty() {
        return Ok(DropMaterializedViewsReport {
            dropped: 0,
            skipped,
            cascaded: Vec::new(),
        });
    }
    let mut cascaded: Vec<CascadedObject> = Vec::new();
    // DDL 印の候補（Issue #3707）。連鎖削除分と対象の matview を、最後にまとめて記録する。
    let mut notes: Vec<String> = Vec::new();
    match behavior {
        DropBehavior::Restrict => {
            for &name in &existing {
                check("matview_drop_restrict")?;
                let referencing =
                    materialized_views_referencing_with(write_txn, name, interruptible)?;
                if referencing.iter().any(|r| !existing.contains(&r.as_str())) {
                    return Err(CatalogError::DependentViewsExist(name.to_string()));
                }
            }
        }
        DropBehavior::Cascade => {
            check("matview_drop_enumerate")?;
            let roots: Vec<super::dependency::DropTarget> = existing
                .iter()
                .map(|n| super::dependency::DropTarget::MaterializedView((*n).to_string()))
                .collect();
            let closure = super::dependency::enumerate_drop_dependents_with(
                write_txn,
                &roots,
                interruptible,
            )?;
            if closure.conservative {
                let first = existing.first().copied().unwrap_or_default();
                return Err(CatalogError::DependentViewsExist(first.to_string()));
            }
            let (applied, cascade_notes) =
                super::apply_cascaded_objects_in_txn(write_txn, closure.objects, interruptible)?;
            cascaded = applied;
            notes.extend(cascade_notes);
        }
    }
    for &name in &existing {
        check("matview_drop_apply")?;
        drop_materialized_view_with(write_txn, name, interruptible)?;
        notes.push(name.to_string());
        bump_table_generation_in_txn(write_txn, name)?;
    }
    // commit 記録（SQL-38・Issue #2404）: 書き込みをすべて終えた後に 1 回だけ記録する（Issue #3707）。
    if interruptible {
        super::confirm_ddl_records_then_note(write_txn, &notes)?;
    } else {
        super::apply_ddl_records(write_txn, &notes);
    }
    Ok(DropMaterializedViewsReport {
        dropped: existing.len(),
        skipped,
        cascaded,
    })
}

/// [`Storage::drop_materialized_views`] の結果。名前以外のテナント固有の情報は持たない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DropMaterializedViewsReport {
    /// 実際に削除した matview の数（重複除去後、`CASCADE` で連鎖削除した分は含まない）。
    pub dropped: usize,
    /// `IF EXISTS` で不在のため skip した名前（記述順）。
    pub skipped: Vec<String>,
    /// `CASCADE` で連鎖削除したオブジェクト（適用順。依存する側が先）。
    pub cascaded: Vec<CascadedObject>,
}

/// matview 1 件を同一 write txn 内で削除する: 定義・全文脈のメタ・行表・索引宣言を消す。
/// 表単位の世代（`bump_table_generation_in_txn`）は呼び出し元が commit と同じ txn で進める。行表を残すと同名で作り直したときに旧データが復活し（Issue #179 の教訓）、索引
/// 宣言を残すと同名の再作成が古い宣言を引き継ぐため、必ず同じ txn で消す。依存の判定と commit は
/// 呼び出し元（[`Storage::drop_materialized_views`]）が行う。定義が無ければ `ViewNotFound`。
/// DDL 印・確認点は持たない（自動コミット用。連鎖削除の適用側は [`drop_materialized_view_with`]）。
pub(crate) fn drop_materialized_view_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
) -> Result<()> {
    drop_materialized_view_with(write_txn, name, false)
}

/// [`drop_materialized_view_in_txn`] の本体。`interruptible` が真なら、全テナント分のメタの収集・削除、
/// 索引宣言の走査、ACL・所有者の掃除で間引き付きの確認点が文の期限・切断検出を確認し、中断なら commit 前の
/// `CatalogError::Interrupted` を返す（Issue #3707。共有 write txn の `DROP TABLE ... CASCADE` の連鎖削除が使う）。
/// DDL 印（`note_ddl`）は本体では記録しない（呼び出し元が候補として集め、最後の確認の後に 1 回だけ記録する）。
pub(crate) fn drop_materialized_view_with(
    write_txn: &redb::WriteTransaction,
    name: &str,
    interruptible: bool,
) -> Result<()> {
    // 標準形の関数本体が参照する matview は削除できない（`2BP01`。Issue #2219）。
    super::reject_relation_with_function_dependents_in_txn(write_txn, name)?;
    // 定義を消す前に現行の世代を引く（要求の世代に使う。Issue #3937）。定義が壊れて世代を読めなくても DROP は
    // できるようにする（世代つきの実体が残っても読まれず、整合検査が孤児として報告する）。
    let generation = match current_generation_in(write_txn, name) {
        Ok(g) => g,
        Err(CatalogError::CorruptSchema(_)) => 0,
        Err(e) => return Err(e),
    };
    // 旧レイアウトの帰属は点検査だけで決める（先頭 1 件の確認。文脈数に依存しない）。
    let recorded = entity_location::recorded_attribution_in(write_txn, name)?;
    let legacy_present = recorded.is_none() && legacy_layout_present_in(write_txn, name)?;
    {
        let mut table = write_txn.open_table_logged(MATERIALIZED_VIEWS_TABLE)?;
        if table.remove(name)?.is_none() {
            return Err(CatalogError::ViewNotFound(name.to_string()));
        }
    }
    super::oid_ddl::forget_dropped_in_txn(
        write_txn,
        super::oid_ledger::OidObjectKind::MaterializedView,
        name,
    )?;
    super::relation_revision::remove_relation_revision_in_txn(write_txn, name)?;
    // 一意性の有効性は値に世代を持ち、読み取りも世代を照合する。多重防御として掃除要求に任せず同じ txn でも消す
    // （Issue #3858・#3947・#4315）。件数は UNIQUE 索引を持つ文脈数で、実体の行数には依存しない。
    unique_validity::remove_all_unique_validity_with(write_txn, name, interruptible)?;
    // 実体（世代つきのメタ・行表・印）は消さず、（名前・世代）の掃除要求を書く（TABLE-42。Issue #3947）。
    // 要求を起点にした削除は掃除ジョブ（#3949）が行う。読み取りは定義が無いので `42P01`、作り直しは新しい世代。
    // 旧レイアウトは帰属の記録を残して（無ければ書いて）要求の世代へ結び付け、作り直した定義から読まれない。
    let legacy_generation = match recorded {
        Some(g) => Some(g),
        None if legacy_present => {
            let g = if generation != 0 {
                generation
            } else {
                lineage::stamp_matview_generation_in_txn(write_txn)?
            };
            entity_location::record_legacy_attribution_in_txn(write_txn, name, g)?;
            Some(g)
        }
        None => None,
    };
    if generation != 0 {
        cleanup_requests::record_cleanup_request_in_txn(write_txn, name, generation)?;
    }
    if let Some(g) = legacy_generation.filter(|g| *g != generation) {
        cleanup_requests::record_cleanup_request_in_txn(write_txn, name, g)?;
    }
    super::retain_index_defs_with(
        write_txn,
        |def| def.table != name,
        interruptible.then_some(super::MATVIEW_DROP_RETAIN_SITES),
    )?;
    // matview の権限（ACL。全テナント分。SQL-40・Issue #1961）。同名再作成へ旧付与を引き継がせない。
    super::privilege::remove_relation_acl_with(write_txn, name, interruptible)?;
    super::privilege::owner::remove_relation_owners_with(write_txn, name, interruptible)?;
    Ok(())
}

#[cfg(test)]
mod tests;
