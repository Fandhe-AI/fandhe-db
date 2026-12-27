//! 行スカラー値の「並べ替え・グルーピング用」比較値と比較規約（Issue #915・
//! Issue #1185・SQL-25・TASK-209）。
//!
//! 責務境界: [`crate::sql::scan`]（広域取得のスカラー `ORDER BY`）と
//! [`crate::sql::group_by`]（集計文のグループキー・`SELECT DISTINCT` の複数列／非
//! `TEXT` キー・集計文の `ORDER BY`）の双方が呼ぶ、型ごとの比較値
//! （[`OrderValue`]・借用版 [`ScalarKeyRef`]）と、NULL 位置・降順を含む比較器の
//! 唯一の実装。両経路で NULL 位置・NaN／±0 の扱いが食い違わないよう、比較規約は
//! ここに一本化する。RLS 適用は呼び出し元（可視行のみをここへ渡す）の責務で、
//! 本モジュールは行の可視性を一切判断しない。

use crate::catalog::{ColumnType, TableSchema};
use crate::row_codec;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::parser::{BoundOrderKey, BoundOrderTarget, OrderKind};
use std::cmp::Ordering;

/// 型不整合・実装バグの検出用（untrusted 入力起因ではないため `XX000`）。
fn scan_bug(detail: &str) -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: format!("scan tier/projection mismatch: {detail}"),
    }
}

/// スカラー ORDER BY 1 キー分の実行時比較値（`sql::group_by` の NULL 規約とは
/// 異なる NULL 位置規約〔既定は ASC 末尾・DESC 先頭。[`NullPlacement::pg_default`]〕を実装する比較器の入力）。
/// `None`（SQL NULL）は [`compare_order_key`] が型を問わず統一的に扱う。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum OrderValue {
    /// 疑似列 `id`（テナント内で一意な `u64`）。
    Id(u64),
    /// `TEXT`（バイト列順）。
    Bytes(Vec<u8>),
    /// `TEXT`（バイト列順でない照合。ICU。Issue #2190）。比較は `collation.compare` で行い、
    /// 元テキストを保持する（グループキーの出力復元のためソートキーへ変換しない）。同じ
    /// キーでは `Bytes` と混在しない（[`collated_text_key`] が実効照合から 1 回だけ決める）。
    Collated {
        collation: crate::collation::Collation,
        text: Vec<u8>,
    },
    /// `INTEGER`／`BIGINT`／`DATE`／`TIMESTAMP`。
    SignedInt(i64),
    /// `REAL`／`DOUBLE`。
    Float(f64),
    Bool(bool),
    Numeric(crate::numeric::Decimal),
    Uuid(crate::uuid::Uuid),
    /// `ENUM`（宣言順のラベル添字）。
    EnumOrdinal(usize),
    /// `JSONB`（[`crate::json::jsonb_sort_key`] のバイト列。辞書順が jsonb の全順序。
    /// Issue #1597）。
    JsonbKey(Vec<u8>),
    /// `INTERVAL`（生の三要素を保持し、比較は正規化キー〔`datetime::cmp_interval`〕。
    /// Issue #1580。GROUP BY・DISTINCT のキーにはならない＝代表値の規則が未確定）。
    Interval(crate::datetime::Interval),
}

/// `f64` 比較（NaN はすべての非 NaN より大きく NaN 同士は等しい。`-0.0 == 0.0` は
/// IEEE754 の `PartialOrd` 実装がそのまま満たす）。`f64::total_cmp` は符号ビットまで
/// 区別する全順序のため使わない（実装既定値。§比較規約）。
pub(crate) fn compare_f64(a: f64, b: f64) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
    }
}

/// 同じ `OrderKind` 由来の 2 値を「昇順が自然な順序」として比較する（呼び出し元
/// [`compare_order_key`] が ASC/DESC・NULL 位置を適用する前段）。異なる variant の
/// 組み合わせは同一キーでは構築されない不変条件（[`extract_order_value_ref`] が
/// `BoundOrderKey::kind` に従って一意に variant を選ぶ）に反する状態のため、
/// 到達しても安全側（`Ordering::Equal`）に倒す。
pub(crate) fn compare_order_values(a: &OrderValue, b: &OrderValue) -> Ordering {
    match (a, b) {
        (OrderValue::Id(x), OrderValue::Id(y)) => x.cmp(y),
        (OrderValue::Bytes(x), OrderValue::Bytes(y)) => x.cmp(y),
        (
            OrderValue::Collated {
                collation: ca,
                text: x,
            },
            OrderValue::Collated {
                collation: cb,
                text: y,
            },
        ) if ca == cb => ca.compare(x, y),
        (OrderValue::SignedInt(x), OrderValue::SignedInt(y)) => x.cmp(y),
        (OrderValue::Float(x), OrderValue::Float(y)) => compare_f64(*x, *y),
        (OrderValue::Bool(x), OrderValue::Bool(y)) => x.cmp(y),
        (OrderValue::Numeric(x), OrderValue::Numeric(y)) => crate::numeric::cmp_exact(x, y),
        (OrderValue::Uuid(x), OrderValue::Uuid(y)) => x.cmp(y),
        (OrderValue::EnumOrdinal(x), OrderValue::EnumOrdinal(y)) => x.cmp(y),
        (OrderValue::JsonbKey(x), OrderValue::JsonbKey(y)) => x.cmp(y),
        (OrderValue::Interval(x), OrderValue::Interval(y)) => crate::datetime::cmp_interval(x, y),
        _ => Ordering::Equal,
    }
}

/// NULL の出力位置（`NULLS FIRST`／`NULLS LAST` 相当。SQL-56）。降順反転の影響を受けない
/// 「出力上の絶対位置」を表す。比較器（[`compare_nullable`]）とバインド済みソートキー型
/// （`BoundOrderKey` 等）が `descending` とは独立に保持し、構文からの明示指定は束縛段が流し込む。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NullPlacement {
    /// NULL を先頭に置く。
    First,
    /// NULL を末尾に置く。
    Last,
}

impl NullPlacement {
    /// PostgreSQL 17 既定（ASC は末尾・DESC は先頭）。明示指定が無い束縛段・内部生成キーが
    /// 構築時にここで値を確定させ、比較器には常に明示値を渡す。
    pub(crate) const fn pg_default(descending: bool) -> NullPlacement {
        if descending {
            NullPlacement::First
        } else {
            NullPlacement::Last
        }
    }
}

/// NULL 許容 1 キー分の最終比較の唯一の実装（NULL 位置・降順を適用済み）。戻り値は
/// 「昇順に安定ソートすると最終的な出力順になる」意味の `Ordering`（`Less` が先頭）。
/// NULL 位置は絶対位置のため `descending` で反転せず、非 NULL 同士のみ降順で反転する。
/// 各型固有の比較器（scan・group_by・window・join）はこの関数へ委譲する。
pub(crate) fn compare_nullable<A, B>(
    a: Option<A>,
    b: Option<B>,
    descending: bool,
    nulls: NullPlacement,
    cmp_non_null: impl FnOnce(A, B) -> Ordering,
) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => match nulls {
            NullPlacement::First => Ordering::Less,
            NullPlacement::Last => Ordering::Greater,
        },
        (Some(_), None) => match nulls {
            NullPlacement::First => Ordering::Greater,
            NullPlacement::Last => Ordering::Less,
        },
        (Some(x), Some(y)) => {
            let base = cmp_non_null(x, y);
            if descending {
                base.reverse()
            } else {
                base
            }
        }
    }
}

/// 1 キー分の最終比較（[`compare_nullable`] への委譲。SQL-56）。
pub(crate) fn compare_order_key(
    a: Option<&OrderValue>,
    b: Option<&OrderValue>,
    descending: bool,
    nulls: NullPlacement,
) -> Ordering {
    compare_nullable(a, b, descending, nulls, compare_order_values)
}

/// [`OrderValue`] の借用版。経路 (B) パス 1 の候補判定を複製せずに行うための中間表現で、`Bytes` のみ
/// `&[u8]`（デコード済みバッファからの借用）。それ以外は `Copy` な値のため所有版と同じ表現を使う。
#[derive(Debug, Clone, Copy)]
pub(crate) enum ScalarKeyRef<'a> {
    Id(u64),
    Bytes(&'a [u8]),
    /// [`OrderValue::Collated`] の借用版（Issue #2190）。
    Collated {
        collation: crate::collation::Collation,
        text: &'a [u8],
    },
    SignedInt(i64),
    Float(f64),
    Bool(bool),
    Numeric(crate::numeric::Decimal),
    Uuid(crate::uuid::Uuid),
    EnumOrdinal(usize),
    /// [`OrderValue::JsonbKey`] の借用版（Issue #1597）。
    JsonbKey(&'a [u8]),
    /// [`OrderValue::Interval`] の借用版（`Copy`。Issue #1580）。
    Interval(crate::datetime::Interval),
}

/// TEXT 系キーの値を、キーの実効照合で比較用の借用キーへ写す（TABLE-28・Issue #1610・#2190）。
/// 順序付けで照合を参照する唯一の地点。バイト列順の照合（`C`／`POSIX`）は従来どおり `Bytes`
/// （借用・アロケーションなし）で、既定照合の経路をバイト単位で不変に保つ。バイト列順でない
/// 照合（ICU）は `Collated` にし、比較器が `collation.compare` を呼ぶ。ICU のソートキーは
/// 候補が数回しか比較されない ORDER BY のヒープでは生成コストを償却できず、予算も膨らむため
/// 生成しない（比較器方式）。1 つのキーの値の variant は、ここで `collation` から一度だけ
/// 決まる（同じキーで `Bytes` と `Collated` が混在しない不変条件）。
fn collated_text_key(collation: crate::collation::Collation, bytes: &[u8]) -> ScalarKeyRef<'_> {
    if collation.is_byte_order() {
        ScalarKeyRef::Bytes(bytes)
    } else {
        ScalarKeyRef::Collated {
            collation,
            text: bytes,
        }
    }
}

/// 可視行 1 件から `bound.order_by` の各キーの実行時比較値を、複製せず
/// 借用のまま抽出する（Issue #915）。`scanned` は呼び出し元
/// （[`with_visible_row`]）が `DecodeTier::DimAndScalar` 以上でデコード済みの
/// 前提（`decode_tier_for` が ORDER BY のキー列を `scalar_mask` へ反映するため、
/// `bound.order_by` が非空なら常にこの前提を満たす）。列の実型が束縛段
/// （`sql::parser::bind_scalar_order_by`）で確定した `kind` と一致しない場合は
/// 実装バグとして `Internal`（`XX000`）を返す（fail-closed。untrusted 入力起因では
/// なくスキーマとキー種別の対応が壊れているケース）。
///
/// TEXT キーの複製（`Vec<u8>` への所有化）・その際の予算照合はここでは行わない。呼び出し元が
/// 「この候補を実際に採用する」と決めた後にのみ [`scalar_key_ref_to_owned`] を呼ぶ（上位候補にならない
/// 大きな TEXT キーの行まで複製前に拒否せず、複数 TEXT キーは合計長で予算照合するため。詳細は
/// [`predicted_heap_entry_bytes`]・[`compare_candidate_ref_to_entry`]）。
pub(crate) fn extract_order_value_ref<'a>(
    schema: &TableSchema,
    key: &BoundOrderKey,
    id: u64,
    scanned: &'a [Option<row_codec::ScalarRef<'a>>],
) -> Result<Option<ScalarKeyRef<'a>>, SqlSurfaceError> {
    let index = match key.target {
        BoundOrderTarget::Id => return Ok(Some(ScalarKeyRef::Id(id))),
        BoundOrderTarget::Column(index) => index,
        // 式キー（Issue #1188）は列参照ではなく行ごとの式評価の結果が値になる。呼び出し元
        // （`sql::scan`）が [`expr_value_to_key_ref`] で先に値化するため、ここへ到達
        // するのは配線不備のみ（fail-closed）。
        BoundOrderTarget::Expr(_) => {
            return Err(scan_bug(
                "expression order key reached the column extractor",
            ))
        }
    };
    let column = schema
        .columns
        .get(index)
        .ok_or_else(|| scan_bug("order key column index out of range"))?;
    extract_column_order_value_ref(&column.ty, index, key, scanned)
}

/// [`extract_order_value_ref`] の列キー部分（列型 `ty` と添字 `index` が既知の呼び出し元向け）。
/// スキーマを持ち込めない実行層（`sql::aggregate` の `string_agg(.. ORDER BY <列>)` の
/// アキュムレータ。束縛段が列型を複製して保持する。SQL-57・Issue #1800）が、広域取得・
/// 集計文と同じ抽出規約（NULL・CHAR の rtrim・照合・ENUM の宣言順）を共有するために分離した。
pub(crate) fn extract_column_order_value_ref<'a>(
    ty: &ColumnType,
    index: usize,
    key: &BoundOrderKey,
    scanned: &'a [Option<row_codec::ScalarRef<'a>>],
) -> Result<Option<ScalarKeyRef<'a>>, SqlSurfaceError> {
    let value = match scanned.get(index) {
        Some(Some(v)) => v,
        Some(None) | None => return Ok(None),
    };
    match (ty, key.kind, value) {
        (
            ColumnType::Text | ColumnType::Varchar(_),
            OrderKind::Bytes,
            row_codec::ScalarRef::Text(t),
        ) => Ok(Some(collated_text_key(key.collation, t.as_bytes()))),
        // `CHAR(n)` は保存形（n 文字へ空白詰め）の末尾の半角空白を除いた値で比較する
        // （TABLE-31・Issue #1566）。
        // キーセットの末尾キー専用（Issue #2093）: `BYTEA` の PK 列はバイト列順で比較する。
        // 利用者向けの `ORDER BY <bytea 列>` は束縛段（`resolve_order_kind`）が `22000` で拒否
        // するため、この腕へはキーセットの末尾束縛（`bind_keyset_tail`）からしか到達しない。
        (ColumnType::Bytea, OrderKind::Bytes, row_codec::ScalarRef::Bytes(b)) => {
            Ok(Some(ScalarKeyRef::Bytes(b)))
        }
        (ColumnType::Bpchar(_), OrderKind::Bpchar, row_codec::ScalarRef::Text(t)) => Ok(Some(
            collated_text_key(key.collation, t.trim_end_matches(' ').as_bytes()),
        )),
        (
            ColumnType::SmallInt | ColumnType::Integer,
            OrderKind::SignedInt,
            row_codec::ScalarRef::Integer(v),
        ) => Ok(Some(ScalarKeyRef::SignedInt(i64::from(*v)))),
        (ColumnType::BigInt, OrderKind::SignedInt, row_codec::ScalarRef::BigInt(v)) => {
            Ok(Some(ScalarKeyRef::SignedInt(*v)))
        }
        (ColumnType::Date, OrderKind::SignedInt, row_codec::ScalarRef::Date(v)) => {
            Ok(Some(ScalarKeyRef::SignedInt(i64::from(*v))))
        }
        (ColumnType::TimestampTz, OrderKind::SignedInt, row_codec::ScalarRef::TimestampTz(v)) => {
            Ok(Some(ScalarKeyRef::SignedInt(*v)))
        }
        (ColumnType::Timestamp, OrderKind::SignedInt, row_codec::ScalarRef::Timestamp(v)) => {
            Ok(Some(ScalarKeyRef::SignedInt(*v)))
        }
        (ColumnType::Time, OrderKind::SignedInt, row_codec::ScalarRef::Time(v)) => {
            Ok(Some(ScalarKeyRef::SignedInt(*v)))
        }
        (ColumnType::Interval, OrderKind::Interval, row_codec::ScalarRef::Interval(v)) => {
            Ok(Some(ScalarKeyRef::Interval(*v)))
        }
        (ColumnType::Real, OrderKind::Float, row_codec::ScalarRef::Real(v)) => {
            Ok(Some(ScalarKeyRef::Float(f64::from(*v))))
        }
        (ColumnType::Double, OrderKind::Float, row_codec::ScalarRef::Double(v)) => {
            Ok(Some(ScalarKeyRef::Float(*v)))
        }
        (ColumnType::Boolean, OrderKind::Bool, row_codec::ScalarRef::Bool(v)) => {
            Ok(Some(ScalarKeyRef::Bool(*v)))
        }
        (ColumnType::Numeric { .. }, OrderKind::Numeric, row_codec::ScalarRef::Numeric(v)) => {
            Ok(Some(ScalarKeyRef::Numeric(*v)))
        }
        (ColumnType::Uuid, OrderKind::Uuid, row_codec::ScalarRef::Uuid(v)) => {
            Ok(Some(ScalarKeyRef::Uuid(*v)))
        }
        (ColumnType::Enum(def), OrderKind::Enum, row_codec::ScalarRef::Enum(_)) => {
            let text = value
                .as_dictionary_text()
                .ok_or_else(|| scan_bug("ENUM order key scan yielded a non-dictionary scalar"))?;
            let ordinal = def
                .labels()
                .iter()
                .position(|label| label == text)
                .ok_or_else(|| scan_bug("ENUM order key value is not in the declared label set"))?;
            Ok(Some(ScalarKeyRef::EnumOrdinal(ordinal)))
        }
        _ => Err(scan_bug("order key scalar/column type mismatch")),
    }
}

/// [`ScalarKeyRef`] を所有値（[`OrderValue`]）へ変換する（採用が確定した候補
/// にのみ呼ぶ。Issue #915 追加是正）。TEXT（`Bytes`）のみ確保が必要で、
/// `try_reserve_exact` によりホスト側メモリ不足時も abort ではなく `Err` を
/// 返す（`try_alloc_text_for_budget` と同方針）。呼び出し元が予算照合
/// （[`predicted_heap_entry_bytes`] との比較）を先に済ませている前提のため、
/// ここでは長さの上限判定を重ねて行わない。
pub(crate) fn scalar_key_ref_to_owned(
    value: ScalarKeyRef<'_>,
) -> Result<OrderValue, SqlSurfaceError> {
    Ok(match value {
        ScalarKeyRef::Id(v) => OrderValue::Id(v),
        ScalarKeyRef::Bytes(b) => {
            crate::sql::expr_program::reserve_row_alloc(b.len())?;
            crate::sql::expr_program::note_value_copy(b.len());
            let mut owned = Vec::new();
            owned
                .try_reserve_exact(b.len())
                .map_err(|e| SqlSurfaceError::Internal {
                    detail: format!("failed to reserve order key text field: {e}"),
                })?;
            owned.extend_from_slice(b);
            OrderValue::Bytes(owned)
        }
        ScalarKeyRef::Collated { collation, text } => {
            crate::sql::expr_program::reserve_row_alloc(text.len())?;
            crate::sql::expr_program::note_value_copy(text.len());
            let mut owned = Vec::new();
            owned
                .try_reserve_exact(text.len())
                .map_err(|e| SqlSurfaceError::Internal {
                    detail: format!("failed to reserve order key text field: {e}"),
                })?;
            owned.extend_from_slice(text);
            OrderValue::Collated {
                collation,
                text: owned,
            }
        }
        ScalarKeyRef::JsonbKey(b) => {
            crate::sql::expr_program::reserve_row_alloc(b.len())?;
            crate::sql::expr_program::note_value_copy(b.len());
            let mut owned = Vec::new();
            owned
                .try_reserve_exact(b.len())
                .map_err(|e| SqlSurfaceError::Internal {
                    detail: format!("failed to reserve order key jsonb field: {e}"),
                })?;
            owned.extend_from_slice(b);
            OrderValue::JsonbKey(owned)
        }
        ScalarKeyRef::SignedInt(v) => OrderValue::SignedInt(v),
        ScalarKeyRef::Float(v) => OrderValue::Float(v),
        ScalarKeyRef::Bool(v) => OrderValue::Bool(v),
        ScalarKeyRef::Numeric(v) => OrderValue::Numeric(v),
        ScalarKeyRef::Uuid(v) => OrderValue::Uuid(v),
        ScalarKeyRef::EnumOrdinal(v) => OrderValue::EnumOrdinal(v),
        ScalarKeyRef::Interval(v) => OrderValue::Interval(v),
    })
}

/// 文全体のスカラー `ORDER BY` の行順序を決める単一の比較器（Issue #1189）。
/// キーを順に比較し（NULL 位置・降順は [`compare_order_key`]）、全キー同点なら
/// `id` 昇順 → `tenant_id` バイト順で確定する（§決定的な順序）。`sql::scan` の
/// 経路 (B) の `HeapEntry::order` と、`sql::window` の出力順計算の両方がこの関数を
/// 呼ぶため、ウィンドウ付き取得の行順と base scan の行順が構造上ずれない。
pub(crate) fn compare_statement_order(
    spec: &[BoundOrderKey],
    a_keys: &[Option<OrderValue>],
    a_id: u64,
    a_tenant: &[u8],
    b_keys: &[Option<OrderValue>],
    b_id: u64,
    b_tenant: &[u8],
) -> Ordering {
    for (idx, key) in spec.iter().enumerate() {
        let a = a_keys.get(idx).and_then(|o| o.as_ref());
        let b = b_keys.get(idx).and_then(|o| o.as_ref());
        let ord = compare_order_key(a, b, key.descending, key.nulls);
        if ord != Ordering::Equal {
            return ord;
        }
    }
    match a_id.cmp(&b_id) {
        Ordering::Equal => a_tenant.cmp(b_tenant),
        id_ord => id_ord,
    }
}

/// キーセットモード（Issue #2093・NOSQL-23・SQL-25）の行順序を決める比較器。キーを順に
/// 比較し（NULL 位置・降順は [`compare_order_key`] と同一）、全キー同点なら `tenant_id` の
/// バイト順で確定する。[`compare_statement_order`] との違いは物理キー `id` を最終同点に
/// 使わない点だけ: 順序仕様の末尾キー（PK 列、PK なし表では物理 id）が既にテナント内の
/// 一意性を担うため、同一 PK の削除→再挿入で物理 id だけが変わっても行の位置が変わらない。
/// `sql::scan` の経路 (B) の `HeapEntry` と述語（[`compare_keyset_ref_to_owned`]）が共有する。
pub(crate) fn compare_keyset_order(
    spec: &[BoundOrderKey],
    a_keys: &[Option<OrderValue>],
    a_tenant: &[u8],
    b_keys: &[Option<OrderValue>],
    b_tenant: &[u8],
) -> Ordering {
    for (idx, key) in spec.iter().enumerate() {
        let a = a_keys.get(idx).and_then(|o| o.as_ref());
        let b = b_keys.get(idx).and_then(|o| o.as_ref());
        let ord = compare_order_key(a, b, key.descending, key.nulls);
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a_tenant.cmp(b_tenant)
}

/// [`compare_keyset_order`] の借用対応版（候補行〔複製前の借用キー〕対 保持済みの所有キー）。
/// キーセット述語「行が位置より出力順で厳密に後ろ」は `== Ordering::Greater` で判定する。
pub(crate) fn compare_keyset_ref_to_owned(
    spec: &[BoundOrderKey],
    refs: &[Option<ScalarKeyRef<'_>>],
    tenant: &[u8],
    other_keys: &[Option<OrderValue>],
    other_tenant: &[u8],
) -> Ordering {
    for (idx, key) in spec.iter().enumerate() {
        let a = refs.get(idx).and_then(|o| o.as_ref());
        let b = other_keys.get(idx).and_then(|o| o.as_ref());
        let ord = compare_nullable(
            a,
            b,
            key.descending,
            key.nulls,
            compare_ref_and_owned_values,
        );
        if ord != Ordering::Equal {
            return ord;
        }
    }
    tenant.cmp(other_tenant)
}

/// [`ScalarKeyRef`] 1 件分と [`OrderValue`] 1 件分を「昇順が自然な順序」として
/// 比較する（呼び出し元 [`compare_ref_key`] が ASC/DESC・NULL 位置を適用する
/// 前段。[`compare_order_values`] の借用対応版・比較規約は完全に同一）。
pub(crate) fn compare_ref_and_owned_values(a: &ScalarKeyRef<'_>, b: &OrderValue) -> Ordering {
    match (a, b) {
        (ScalarKeyRef::Id(x), OrderValue::Id(y)) => x.cmp(y),
        (ScalarKeyRef::Bytes(x), OrderValue::Bytes(y)) => (*x).cmp(y.as_slice()),
        (
            ScalarKeyRef::Collated {
                collation: ca,
                text: x,
            },
            OrderValue::Collated {
                collation: cb,
                text: y,
            },
        ) if ca == cb => ca.compare(x, y),
        (ScalarKeyRef::SignedInt(x), OrderValue::SignedInt(y)) => x.cmp(y),
        (ScalarKeyRef::Float(x), OrderValue::Float(y)) => compare_f64(*x, *y),
        (ScalarKeyRef::Bool(x), OrderValue::Bool(y)) => x.cmp(y),
        (ScalarKeyRef::Numeric(x), OrderValue::Numeric(y)) => crate::numeric::cmp_exact(x, y),
        (ScalarKeyRef::Uuid(x), OrderValue::Uuid(y)) => x.cmp(y),
        (ScalarKeyRef::EnumOrdinal(x), OrderValue::EnumOrdinal(y)) => x.cmp(y),
        (ScalarKeyRef::JsonbKey(x), OrderValue::JsonbKey(y)) => (*x).cmp(y.as_slice()),
        (ScalarKeyRef::Interval(x), OrderValue::Interval(y)) => crate::datetime::cmp_interval(x, y),
        _ => Ordering::Equal,
    }
}
impl OrderValue {
    /// 所有値を借用版へ写像する（`Bytes` のみ自身のバッファを借用し、他は `Copy`）。
    /// `sql::group_by` の所有グループキーを、行走査ループが構築する借用キー
    /// （[`ScalarKeyRef`]）と同じ比較器で扱うために使う。
    pub(crate) fn as_key_ref(&self) -> ScalarKeyRef<'_> {
        match self {
            OrderValue::Id(v) => ScalarKeyRef::Id(*v),
            OrderValue::Bytes(b) => ScalarKeyRef::Bytes(b.as_slice()),
            OrderValue::Collated { collation, text } => ScalarKeyRef::Collated {
                collation: *collation,
                text: text.as_slice(),
            },
            OrderValue::SignedInt(v) => ScalarKeyRef::SignedInt(*v),
            OrderValue::Float(v) => ScalarKeyRef::Float(*v),
            OrderValue::Bool(v) => ScalarKeyRef::Bool(*v),
            OrderValue::Numeric(v) => ScalarKeyRef::Numeric(*v),
            OrderValue::Uuid(v) => ScalarKeyRef::Uuid(*v),
            OrderValue::EnumOrdinal(v) => ScalarKeyRef::EnumOrdinal(*v),
            OrderValue::JsonbKey(b) => ScalarKeyRef::JsonbKey(b.as_slice()),
            OrderValue::Interval(v) => ScalarKeyRef::Interval(*v),
        }
    }
}

/// [`ScalarKeyRef`] 同士を「昇順が自然な順序」で比較する（[`compare_order_values`]
/// の借用対応版で比較規約は同一。`sql::group_by` のグループキー比較の唯一の実装）。
/// 異なる variant の組は同一キーでは構築されない不変条件に反する状態のため、
/// [`compare_order_values`] と同じく安全側（`Equal`）に倒す。
pub(crate) fn compare_key_refs(a: &ScalarKeyRef<'_>, b: &ScalarKeyRef<'_>) -> Ordering {
    match (a, b) {
        (ScalarKeyRef::Id(x), ScalarKeyRef::Id(y)) => x.cmp(y),
        (ScalarKeyRef::Bytes(x), ScalarKeyRef::Bytes(y)) => x.cmp(y),
        (
            ScalarKeyRef::Collated {
                collation: ca,
                text: x,
            },
            ScalarKeyRef::Collated {
                collation: cb,
                text: y,
            },
        ) if ca == cb => ca.compare(x, y),
        (ScalarKeyRef::SignedInt(x), ScalarKeyRef::SignedInt(y)) => x.cmp(y),
        (ScalarKeyRef::Float(x), ScalarKeyRef::Float(y)) => compare_f64(*x, *y),
        (ScalarKeyRef::Bool(x), ScalarKeyRef::Bool(y)) => x.cmp(y),
        (ScalarKeyRef::Numeric(x), ScalarKeyRef::Numeric(y)) => crate::numeric::cmp_exact(x, y),
        (ScalarKeyRef::Uuid(x), ScalarKeyRef::Uuid(y)) => x.cmp(y),
        (ScalarKeyRef::EnumOrdinal(x), ScalarKeyRef::EnumOrdinal(y)) => x.cmp(y),
        (ScalarKeyRef::JsonbKey(x), ScalarKeyRef::JsonbKey(y)) => x.cmp(y),
        (ScalarKeyRef::Interval(x), ScalarKeyRef::Interval(y)) => {
            crate::datetime::cmp_interval(x, y)
        }
        _ => Ordering::Equal,
    }
}

/// グループキー 1 成分（[`OrderValue`]）を、列型に対応する出力セルへ復元する
/// （Issue #1185。`sql::group_by` の PROJECT 段から呼ばれる）。セル variant は
/// 広域取得（`sql::scan`）が同じ列型を投影するときと同一（`INTEGER`／`BIGINT` は
/// `SignedInteger`、`REAL` は `f64` への無損失拡大の `Float`、`ENUM` はラベルの
/// `Text`、疑似列 `id` は `Integer`）。`ty` が `None` は疑似列 `id`。値と列型の
/// 対応が崩れている場合は実装バグとして `Internal`（`XX000`）で fail-closed に倒す。
pub(crate) fn order_value_to_cell(
    value: &OrderValue,
    ty: Option<&ColumnType>,
) -> Result<crate::sql::exec::Cell, SqlSurfaceError> {
    use crate::sql::exec::Cell;
    // 照合付きの TEXT は元テキストを保持しているため、`Bytes` と同じ復元に合流させる。
    let value = match value {
        OrderValue::Collated { text, .. } => &OrderValue::Bytes(text.clone()),
        other => other,
    };
    match (value, ty) {
        (OrderValue::Id(v), None) => Ok(Cell::Integer(*v)),
        (OrderValue::Bytes(b), Some(ColumnType::Text | ColumnType::Varchar(_))) => {
            String::from_utf8(b.clone())
                .map(Cell::Text)
                .map_err(|_| scan_bug("group key TEXT value is not valid UTF-8"))
        }
        // `CHAR(n)` のグループキーは rtrim 済みなので、出力時に n 文字へ詰め直す。保存形が
        // ちょうど n 文字（≤ MAX_TEXT_FIELD_LEN）のため、詰め後の長さは元の行の長さを超えない
        // （TABLE-31・Issue #1566）。
        (OrderValue::Bytes(b), Some(ColumnType::Bpchar(n))) => {
            let mut s = String::from_utf8(b.clone())
                .map_err(|_| scan_bug("group key CHAR value is not valid UTF-8"))?;
            let chars = s.chars().count();
            let pad = usize::try_from(*n)
                .unwrap_or(usize::MAX)
                .saturating_sub(chars);
            if s.len().saturating_add(pad) > crate::row_codec::MAX_TEXT_FIELD_LEN as usize {
                return Err(scan_bug(
                    "group key CHAR value exceeds the text field limit",
                ));
            }
            s.extend(std::iter::repeat_n(' ', pad));
            Ok(Cell::Text(s))
        }
        (OrderValue::SignedInt(v), Some(ColumnType::Integer | ColumnType::BigInt)) => {
            Ok(Cell::SignedInteger(*v))
        }
        (OrderValue::SignedInt(v), Some(ColumnType::SmallInt)) => i16::try_from(*v)
            .map(|_| Cell::SignedInteger(*v))
            .map_err(|_| scan_bug("group key SMALLINT value out of range")),
        (OrderValue::SignedInt(v), Some(ColumnType::Date)) => i32::try_from(*v)
            .map(Cell::Date)
            .map_err(|_| scan_bug("group key DATE value out of range")),
        (OrderValue::SignedInt(v), Some(ColumnType::Timestamp)) => Ok(Cell::Timestamp(*v)),
        (OrderValue::SignedInt(v), Some(ColumnType::TimestampTz)) => Ok(Cell::TimestampTz(*v)),
        // `24:00:00`（= `MICROS_PER_DAY`）は正当な保存値のため上端を含めて検査する。
        (OrderValue::SignedInt(v), Some(ColumnType::Time)) => {
            if (0..=crate::datetime::MICROS_PER_DAY).contains(v) {
                Ok(Cell::Time(*v))
            } else {
                Err(scan_bug("group key TIME value out of range"))
            }
        }
        (OrderValue::Float(v), Some(ColumnType::Real | ColumnType::Double)) => Ok(Cell::Float(*v)),
        (OrderValue::Bool(v), Some(ColumnType::Boolean)) => Ok(Cell::Bool(*v)),
        (OrderValue::Numeric(v), Some(ColumnType::Numeric { .. })) => Ok(Cell::Numeric(*v)),
        (OrderValue::Uuid(v), Some(ColumnType::Uuid)) => Ok(Cell::Uuid(*v)),
        (OrderValue::EnumOrdinal(i), Some(ColumnType::Enum(def))) => def
            .labels()
            .get(*i)
            .map(|label| Cell::Text(label.clone()))
            .ok_or_else(|| scan_bug("group key ENUM ordinal out of range")),
        // jsonb はグループキーにならない（GROUP BY・DISTINCT は対象外）。
        (OrderValue::JsonbKey(_), _) => Err(scan_bug("jsonb value used as a group key")),
        // INTERVAL は GROUP BY・DISTINCT のキーにならない（束縛段 `resolve_group_by_key` が拒否済み）。
        // 正規化等価な値をまとめるときの代表値の規則が未確定のため、到達したら配線不備として fail-closed。
        (OrderValue::Interval(_), _) => Err(scan_bug("interval value used as a group key")),
        _ => Err(scan_bug("group key value/column type mismatch")),
    }
}

/// 式キーの評価結果（[`crate::sql::udf_call::ExprValue`]）を、束縛段が静的型から決めた比較規約
/// `kind` の借用比較値 [`ScalarKeyRef`] へ写像する（Issue #1188・SQL-26。広域取得の式 `ORDER BY` と
/// 集計文の式 `ORDER BY` が共有する唯一の写像）。TEXT は評価結果のバイト列を借用し複製しない
/// （`sql::scan` の経路 (B) は候補の採否判定・予算照合をこの借用値で行い、採用が決まった候補
/// だけを [`scalar_key_ref_to_owned`] で 1 回だけ所有値化する）。`Null` は `None`（NULL 位置規約は
/// 比較器が適用）。値と `kind` の組が食い違う場合は束縛の不変条件違反として `Internal`（`XX000`）で
/// fail-closed。
pub(crate) fn expr_value_to_key_ref<'v>(
    value: &'v crate::sql::udf_call::ExprValue<'_>,
    kind: OrderKind,
    collation: crate::collation::Collation,
) -> Result<Option<ScalarKeyRef<'v>>, SqlSurfaceError> {
    use crate::sql::udf_call::ExprValue;
    match (value, kind) {
        (ExprValue::Null, _) => Ok(None),
        (ExprValue::Scalar(v), OrderKind::Float) => Ok(Some(ScalarKeyRef::Float(*v))),
        (ExprValue::Text(t), OrderKind::Bytes) => {
            Ok(Some(collated_text_key(collation, t.as_bytes())))
        }
        (ExprValue::Bool(b), OrderKind::Bool) => Ok(Some(ScalarKeyRef::Bool(*b))),
        (ExprValue::Date(d), OrderKind::SignedInt) => {
            Ok(Some(ScalarKeyRef::SignedInt(i64::from(*d))))
        }
        (ExprValue::Timestamp(t), OrderKind::SignedInt) => Ok(Some(ScalarKeyRef::SignedInt(*t))),
        (ExprValue::TimestampTz(t), OrderKind::SignedInt) => Ok(Some(ScalarKeyRef::SignedInt(*t))),
        (ExprValue::Time(t), OrderKind::SignedInt) => Ok(Some(ScalarKeyRef::SignedInt(*t))),
        // uuid の式キーは `array_agg` の内側 ORDER BY／DISTINCT だけが束縛する
        // （`order_kind_for_array_agg_key_type`。他の ORDER BY 経路は束縛段で拒否済み）。
        (ExprValue::Uuid(u), OrderKind::Uuid) => Ok(Some(ScalarKeyRef::Uuid(*u))),
        // jsonb はソートキーを呼び出し元が先に作って借用させる（[`expr_value_to_jsonb_key`]）。
        // ここへ到達するのは配線不備のみ。
        (ExprValue::Json(_), OrderKind::Jsonb) => Err(scan_bug(
            "jsonb order key must be converted with expr_value_to_jsonb_key",
        )),
        _ => Err(scan_bug("expression order key value/kind mismatch")),
    }
}

/// [`expr_value_to_key_ref`] の所有値版（`sql::group_by` の集計文 `ORDER BY` 用。確定した
/// グループごとに 1 回だけ評価・保持するため、借用のまま比較する余地がない）。
pub(crate) fn expr_value_to_order_value(
    value: &crate::sql::udf_call::ExprValue<'_>,
    kind: OrderKind,
    collation: crate::collation::Collation,
) -> Result<Option<OrderValue>, SqlSurfaceError> {
    if kind == OrderKind::Jsonb {
        return Ok(expr_value_to_jsonb_key(value)?.map(OrderValue::JsonbKey));
    }
    match expr_value_to_key_ref(value, kind, collation)? {
        Some(r) => Ok(Some(scalar_key_ref_to_owned(r)?)),
        None => Ok(None),
    }
}

/// [`expr_value_to_order_value`] の値渡し版。所有している文字列はキーへ移し、原本と複製を
/// 同時に持たない。共有バイト予算で実行する並べ替え（`sql::view_buffered`）と集計の
/// `ORDER BY`（`sql::group_by`）が使う。
pub(crate) fn expr_value_into_order_value(
    value: crate::sql::udf_call::ExprValue<'_>,
    kind: OrderKind,
    collation: crate::collation::Collation,
) -> Result<Option<OrderValue>, SqlSurfaceError> {
    use crate::sql::udf_call::ExprValue;
    match (value, kind) {
        (ExprValue::Text(std::borrow::Cow::Owned(mut s)), OrderKind::Bytes) => {
            // 呼び出し元は長さで計上するため、余剰容量は残さない。
            s.shrink_to_fit();
            let text = s.into_bytes();
            Ok(Some(if collation.is_byte_order() {
                OrderValue::Bytes(text)
            } else {
                OrderValue::Collated { collation, text }
            }))
        }
        (value, kind) => expr_value_to_order_value(&value, kind, collation),
    }
}

/// jsonb 式キーの評価結果から、並べ替え用のソートキー（[`crate::json::jsonb_sort_key`]）を
/// 作る（Issue #1597・TABLE-25）。比較器は失敗しない関数のため、キーは抽出時（ここ）に
/// 1 回だけ作り、格納値の破損・長さ超過はこの段で fail-closed に返す。`Null` は `None`
/// （NULL 位置規約は比較器が適用）。jsonb 以外の値は束縛の不変条件違反として `Internal`。
pub(crate) fn expr_value_to_jsonb_key(
    value: &crate::sql::udf_call::ExprValue<'_>,
) -> Result<Option<Vec<u8>>, SqlSurfaceError> {
    use crate::sql::udf_call::ExprValue;
    match value {
        ExprValue::Null => Ok(None),
        ExprValue::Json(text) => crate::sql::udf_call::jsonb_sort_key_for_eval(text).map(Some),
        _ => Err(scan_bug("expression order key value/kind mismatch")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collation::Collation;

    #[test]
    fn owned_order_value_moves_the_string() {
        use crate::sql::udf_call::ExprValue;
        for collation in [Collation::C, Collation::UndIcu] {
            let owned = "x".repeat(64);
            let ptr = owned.as_ptr();
            let value = ExprValue::Text(std::borrow::Cow::Owned(owned));
            let key = expr_value_into_order_value(value, OrderKind::Bytes, collation)
                .expect("key")
                .expect("not null");
            let bytes = match &key {
                OrderValue::Bytes(b) | OrderValue::Collated { text: b, .. } => b,
                other => panic!("unexpected key {other:?}"),
            };
            assert_eq!(bytes.as_ptr(), ptr);
        }
    }

    /// SQL-56: 既定の NULL 位置は ASC 末尾・DESC 先頭（PG 17 準拠）。
    #[test]
    fn pg_default_places_nulls_last_for_asc_and_first_for_desc() {
        assert_eq!(NullPlacement::pg_default(false), NullPlacement::Last);
        assert_eq!(NullPlacement::pg_default(true), NullPlacement::First);
    }

    /// SQL-56: 降順 × NULL 位置の 4 通り。NULL 位置は降順で反転せず、非 NULL のみ反転する。
    #[test]
    fn compare_order_key_applies_null_placement_independently_of_direction() {
        let one = OrderValue::SignedInt(1);
        let two = OrderValue::SignedInt(2);
        for (descending, nulls, null_vs_val) in [
            (false, NullPlacement::Last, Ordering::Greater),
            (false, NullPlacement::First, Ordering::Less),
            (true, NullPlacement::Last, Ordering::Greater),
            (true, NullPlacement::First, Ordering::Less),
        ] {
            assert_eq!(
                compare_order_key(None, Some(&one), descending, nulls),
                null_vs_val
            );
            assert_eq!(
                compare_order_key(Some(&one), None, descending, nulls),
                null_vs_val.reverse()
            );
            assert_eq!(
                compare_order_key(None, None, descending, nulls),
                Ordering::Equal
            );
            let non_null = compare_order_key(Some(&one), Some(&two), descending, nulls);
            assert_eq!(
                non_null,
                if descending {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            );
        }
    }

    /// 既定値（`pg_default`）を渡した場合の結果が、降順フラグのみで決める分岐の期待値と一致する
    /// （リテラルで固定）。
    #[test]
    fn compare_order_key_with_default_placement_keeps_legacy_results() {
        let v = OrderValue::SignedInt(1);
        let asc = NullPlacement::pg_default(false);
        let desc = NullPlacement::pg_default(true);
        assert_eq!(
            compare_order_key(None, Some(&v), false, asc),
            Ordering::Greater
        );
        assert_eq!(
            compare_order_key(Some(&v), None, false, asc),
            Ordering::Less
        );
        assert_eq!(
            compare_order_key(None, Some(&v), true, desc),
            Ordering::Less
        );
        assert_eq!(
            compare_order_key(Some(&v), None, true, desc),
            Ordering::Greater
        );
    }

    /// TABLE-28・Issue #2190: バイト列順の照合は従来どおり `Bytes`（借用）、ICU は `Collated`。
    #[test]
    fn collated_text_key_variant_follows_collation() {
        assert!(matches!(
            collated_text_key(Collation::C, b"a"),
            ScalarKeyRef::Bytes(b"a")
        ));
        assert!(matches!(
            collated_text_key(Collation::Posix, b"a"),
            ScalarKeyRef::Bytes(b"a")
        ));
        assert!(matches!(
            collated_text_key(Collation::UndIcu, b"a"),
            ScalarKeyRef::Collated {
                collation: Collation::UndIcu,
                text: b"a"
            }
        ));
    }

    /// ICU の比較器で並び、所有化・借用化を往復しても比較結果が変わらない。同じ ICU 照合
    /// どうしで `Equal` に潰れない（バイト列順の二次比較）。
    #[test]
    fn collated_values_compare_with_collation_and_round_trip() {
        let c = Collation::UndIcu;
        let key = |s: &'static str| collated_text_key(c, s.as_bytes());
        // ICU では "a" < "B"（バイト列順では "B" < "a"）。
        assert_eq!(compare_key_refs(&key("a"), &key("B")), Ordering::Less);
        assert_eq!(compare_key_refs(&key("B"), &key("a")), Ordering::Greater);
        assert_eq!(compare_key_refs(&key("a"), &key("a")), Ordering::Equal);
        // ICU 上は等しい NFC／NFD でも全順序（Equal に潰れない）。
        assert_ne!(
            compare_key_refs(&key("\u{e9}"), &key("e\u{301}")),
            Ordering::Equal
        );
        let owned = scalar_key_ref_to_owned(key("a")).expect("owned");
        assert!(matches!(&owned, OrderValue::Collated { text, .. } if text == b"a"));
        assert_eq!(
            compare_ref_and_owned_values(&key("B"), &owned),
            Ordering::Greater
        );
        assert_eq!(compare_order_values(&owned, &owned), Ordering::Equal);
        assert_eq!(
            compare_key_refs(&owned.as_key_ref(), &key("a")),
            Ordering::Equal
        );
    }

    /// 照合の異なる値の組・`Bytes` と `Collated` の組は、同じキーでは構築されない不変条件に
    /// 反する状態（安全側の `Equal`）。ここで固定して、混在が黙って順序を作らないことを示す。
    #[test]
    fn mixed_variants_never_define_an_order() {
        let a = ScalarKeyRef::Collated {
            collation: Collation::UndIcu,
            text: b"a",
        };
        let b = ScalarKeyRef::Collated {
            collation: Collation::JaIcu,
            text: b"b",
        };
        assert_eq!(compare_key_refs(&a, &b), Ordering::Equal);
        assert_eq!(
            compare_key_refs(&a, &ScalarKeyRef::Bytes(b"b")),
            Ordering::Equal
        );
    }

    /// グループキーの出力復元: 照合付きの TEXT は元テキストのままセルへ戻る。
    #[test]
    fn collated_group_key_restores_text_cell() {
        let v = OrderValue::Collated {
            collation: Collation::UndIcu,
            text: "あ".as_bytes().to_vec(),
        };
        let cell = order_value_to_cell(&v, Some(&ColumnType::Text)).expect("cell");
        assert!(matches!(cell, crate::sql::exec::Cell::Text(s) if s == "あ"));
    }
    // --- キーセット比較器（Issue #2093・NOSQL-23・SQL-25） -----------------------------

    fn okey(descending: bool, nulls: NullPlacement, kind: OrderKind) -> BoundOrderKey {
        BoundOrderKey {
            target: BoundOrderTarget::Column(0),
            kind,
            descending,
            nulls,
            collation: Collation::DEFAULT,
        }
    }

    fn int_row(vals: &[Option<i64>]) -> Vec<Option<OrderValue>> {
        vals.iter().map(|v| v.map(OrderValue::SignedInt)).collect()
    }

    /// 昇降順 × NULL 位置の全組で、`compare_keyset_order` は `compare_order_key` と一致する。
    #[test]
    fn keyset_order_matches_scalar_comparator_for_direction_and_null_placement() {
        for descending in [false, true] {
            for nulls in [NullPlacement::First, NullPlacement::Last] {
                let spec = [okey(descending, nulls, OrderKind::SignedInt)];
                let vals = [None, Some(1), Some(2)];
                for a in &vals {
                    for b in &vals {
                        let ka = int_row(&[*a]);
                        let kb = int_row(&[*b]);
                        let expect = compare_order_key(
                            ka.first().and_then(|o| o.as_ref()),
                            kb.first().and_then(|o| o.as_ref()),
                            descending,
                            nulls,
                        );
                        assert_eq!(
                            compare_keyset_order(&spec, &ka, b"t", &kb, b"t"),
                            expect,
                            "desc={descending} nulls={nulls:?} a={a:?} b={b:?}"
                        );
                    }
                }
            }
        }
    }

    /// 複数キー: 第 1 キー同点なら第 2 キー、全キー同点なら tenant のバイト順で決まる。
    #[test]
    fn keyset_order_breaks_ties_by_next_key_then_tenant() {
        let spec = [
            okey(true, NullPlacement::First, OrderKind::SignedInt),
            okey(false, NullPlacement::Last, OrderKind::SignedInt),
        ];
        let a = int_row(&[Some(5), Some(1)]);
        let b = int_row(&[Some(5), Some(2)]);
        assert_eq!(
            compare_keyset_order(&spec, &a, b"t", &b, b"t"),
            Ordering::Less
        );
        let c = int_row(&[Some(6), Some(9)]);
        // 第 1 キーは降順: 6 が 5 より前。
        assert_eq!(
            compare_keyset_order(&spec, &c, b"t", &a, b"t"),
            Ordering::Less
        );
        assert_eq!(
            compare_keyset_order(&spec, &a, b"a", &a, b"b"),
            Ordering::Less
        );
        assert_eq!(
            compare_keyset_order(&spec, &a, b"a", &a, b"a"),
            Ordering::Equal
        );
    }

    /// 述語の性質検査: 小さな固定データ（NULL・NaN・±0・重複を含む）を全順序で並べ、
    /// 全組 (i, j) について「`after = 行 j` の述語が行 i を通す ⇔ i が j より後ろ」。
    #[test]
    fn keyset_predicate_selects_exactly_the_rows_after_the_position() {
        let values: Vec<Option<f64>> = vec![
            None,
            Some(f64::NAN),
            Some(0.0),
            Some(-0.0),
            Some(1.5),
            Some(1.5),
            Some(-3.0),
            None,
        ];
        for descending in [false, true] {
            for nulls in [NullPlacement::First, NullPlacement::Last] {
                let spec = [
                    okey(descending, nulls, OrderKind::Float),
                    okey(false, NullPlacement::Last, OrderKind::SignedInt),
                ];
                // 第 2 キー（末尾キー相当）は行番号で一意にする。
                let rows: Vec<Vec<Option<OrderValue>>> = values
                    .iter()
                    .enumerate()
                    .map(|(i, v)| {
                        vec![
                            v.map(OrderValue::Float),
                            Some(OrderValue::SignedInt(i64::try_from(i).expect("small"))),
                        ]
                    })
                    .collect();
                let mut sorted: Vec<usize> = (0..rows.len()).collect();
                sorted
                    .sort_by(|&x, &y| compare_keyset_order(&spec, &rows[x], b"t", &rows[y], b"t"));
                let rank = |i: usize| sorted.iter().position(|&r| r == i).expect("rank");
                for i in 0..rows.len() {
                    for j in 0..rows.len() {
                        let refs: Vec<Option<ScalarKeyRef<'_>>> = rows[i]
                            .iter()
                            .map(|o| o.as_ref().map(|v| v.as_key_ref()))
                            .collect();
                        let passes =
                            compare_keyset_ref_to_owned(&spec, &refs, b"t", &rows[j], b"t")
                                == Ordering::Greater;
                        assert_eq!(
                            passes,
                            rank(i) > rank(j),
                            "desc={descending} nulls={nulls:?} i={i} j={j}"
                        );
                    }
                }
            }
        }
    }
}
