//! 列型変換（`INTEGER`／`SMALLINT`→`BIGINT`・`REAL`→`DOUBLE PRECISION`・`BIGINT`→`SMALLINT`・文字列系の
//! `VARCHAR(n)`／`CHAR(n)`）に伴う既存行の一括書き換えと、`INTEGER`→`SMALLINT` の範囲検証のみの走査
//! （TABLE-19・TABLE-30・TABLE-31・TABLE-40。ポインタ表記のみ）。
//!
//! スカラー行ペイロード（`row_codec::encode_scalar_columns`）は列位置に依存する固定形式で、拡大 2 変換と
//! `BIGINT`→`SMALLINT` は列のフレーム幅を変える。カタログだけの書き換えは既存行を誤読するため、
//! `catalog::Storage::alter_table_alter_column_type` が呼び出し元の write txn 内で本モジュールを呼び、
//! 全テナントの既存行を新スキーマで再エンコードする。PK／UNIQUE／FOREIGN KEY の構成列も対象で、型タグ付きの
//! 索引（`user_uniq`・`key_index`）の失効は呼び出し元の `alter_column_type_with` が同一 txn 内で行う。
//!
//! 一般の列型変換（`USING` 式・代入変換）の全行書き換えは [`rewrite_rows_with_conversion_in_txn`]。評価・変換
//! エラーは固定文言（値・テナント・行 id を含まない）の [`ConversionOutcome::Failed`] で返し、破損
//! （`CorruptSchema`）と区別する。生成列の追加の全行バックフィルは [`backfill_generated_column_in_txn`]、
//! SERIAL・IDENTITY 列の追加の既存行への採番は [`backfill_serial_column_in_txn`]。
//!
//! 契約（fail-closed）:
//! - 書き換えるのは対象テーブルの行だけで、行キー `(tenant_id, id)`・tenant・visibility・embedding は保存する
//!   （行の追加・削除・テナント移動は行わない）
//! - 行キーとヘッダのテナントが不整合な行・デコード／エンコード失敗は `CatalogError::CorruptSchema`（`XX000`）の
//!   固定文言へ丸め、tenant・id・値をエラーへ含めない。呼び出し元は commit せず txn を破棄するため痕跡は残らない

use crate::storage::change_log::CaptureWriteTxn as _;
use std::ops::Bound;

use redb::ReadableTable;

use crate::catalog::{
    map_row_table_error, user_rows_table_def, user_rows_table_name, CatalogError, TableSchema,
};
use crate::row_codec::{decode_scalar_columns, encode_scalar_columns, scan_scalar_columns, Value};
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::alter_using::{redact_row_conversion_error, BoundAlterConversion};
use crate::sql::set_expr::expr_value_to_column_value;
use crate::sql::udf_call::eval_with_scalars;
use crate::storage::{decode_row_for_key, encode_row, RowInput};

/// 1 バッチで集めるキー数の上限。redb は走査中の insert を許さないため、
/// キーだけを集めて走査を閉じてから書き換える（行サイズによらずメモリを抑える）。
const REWRITE_BATCH_KEYS: usize = 1024;

/// 行の書き換えを要する型変換の種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WideningKind {
    /// `INTEGER`（i32）または `SMALLINT`（i16。値表現は `Value::Integer` で共通）
    /// → `BIGINT`（i64）。
    IntegerToBigInt,
    /// `BIGINT`（i64）→ `SMALLINT`（i16）。全行が範囲内であることを検証しつつ書き換える
    /// （範囲外が 1 行でもあれば [`RewriteOutcome::OutOfRange`]。Issue #1560）。
    BigIntToSmallInt,
    /// `REAL`（f32）→ `DOUBLE PRECISION`（f64）。
    RealToDouble,
    /// 文字列系の型変換（`TEXT`／`VARCHAR`／`VARCHAR(n)`／`CHAR(n)` の縮小・`CHAR` との相互変換。
    /// TABLE-31・Issue #1567）。変換元・変換先の型は `old_schema`／`new_schema` の変更列から
    /// 取り、1 値の変換は [`crate::row_codec::convert_char_family`] に集約する。値が変わらない行は
    /// 書き換えない（縮小で全行が収まる場合は実質的に検証だけの走査になる）。
    /// 長さ超過は [`RewriteOutcome::CharLength`]。
    CharFamily,
}

/// 走査・書き換えの結果。範囲外は破損（`CorruptSchema`・`XX000`）と区別するため
/// エラーではなく別の結果として返し、呼び出し元が固定文言の `22003` へ写像する
/// （値・テナント・行 id は載せない。呼び出し元は commit せず txn を破棄する）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RewriteOutcome {
    Done,
    OutOfRange,
    /// 文字列系の変換で `VARCHAR(n)`／`CHAR(n)` の長さを超える値があった（`22001`）、または
    /// 空白詰め後が TEXT 上限を超えた（`54000`）。区別と固定文言は [`CharLengthExceeded`] が持つ。
    CharLength(crate::row_codec::CharLengthExceeded),
}

/// 走査の動作。
#[derive(Clone, Copy)]
enum Mode {
    Rewrite(WideningKind),
    /// 行を書き換えず `SMALLINT` の範囲だけを検査する（`INTEGER`→`SMALLINT`。
    /// 行のレイアウトと正準キーのタグが同一のためバイト列は不変）。
    ValidateSmallInt,
}

fn corrupt(message: &'static str) -> CatalogError {
    CatalogError::CorruptSchema(message.to_string())
}

/// `logical_index` 列の値を拡大して、全テナントの既存行を `new_schema` で
/// 再エンコードする。`old_schema` は行を読むための変更前スキーマ。
pub(crate) fn rewrite_rows_for_widening_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    old_schema: &TableSchema,
    new_schema: &TableSchema,
    logical_index: usize,
    kind: WideningKind,
) -> Result<RewriteOutcome, CatalogError> {
    scan_rows_in_txn(
        write_txn,
        table_name,
        old_schema,
        new_schema,
        logical_index,
        Mode::Rewrite(kind),
    )
}

/// `INTEGER`→`SMALLINT` の縮小で、全テナント・全可視性の既存行が `i16` に収まるかを
/// 検証する（行は書き換えない）。`PolicyContext` で絞ると不可視行の範囲外値を見逃し、
/// 読み出し時の decode 失敗を招くため全行が対象。
pub(crate) fn validate_rows_fit_smallint_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    old_schema: &TableSchema,
    logical_index: usize,
) -> Result<RewriteOutcome, CatalogError> {
    scan_rows_in_txn(
        write_txn,
        table_name,
        old_schema,
        old_schema,
        logical_index,
        Mode::ValidateSmallInt,
    )
}

/// 一般変換（`USING` 式・代入変換。TABLE-40・Issue #1636）の走査結果。変換エラーは破損
/// （`CorruptSchema`・`XX000`）と区別するため、固定文言化済み（`redact_row_conversion_error`）の
/// [`SqlSurfaceError`] を `Failed` で返す。呼び出し元は commit せず txn を破棄する。
#[derive(Debug)]
pub(crate) enum ConversionOutcome {
    Done,
    Failed(SqlSurfaceError),
}

/// `conv`（旧スキーマに束縛済みの変換式）を全テナント・全可視性の既存行へ適用し、
/// `new_schema` で再エンコードする（`catalog::alter_column_type_with` の `RewriteExpr` 腕が
/// 同一 write txn 内で呼ぶ。TABLE-40 (1)(2)(5)）。
///
/// 可視性・テナントで絞らない理由: 不可視な行の変換違反を見逃すと、読み出し時の decode 失敗
/// （fail-open の温床）を招く。そのため `PolicyContext` は取らず全行を対象にし、違反時のエラー
/// 文言は値・テナント・行 id を含まない固定文言に丸める。式は行ごとに**変換前の行値**に対して評価する。
/// 行数に上限は設けない（キーは [`REWRITE_BATCH_KEYS`] 単位で集めてから書き換える）。
pub(crate) fn rewrite_rows_with_conversion_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    old_schema: &TableSchema,
    new_schema: &TableSchema,
    logical_index: usize,
    conv: &BoundAlterConversion,
) -> Result<ConversionOutcome, CatalogError> {
    let row_table_name = user_rows_table_name(table_name);
    let mut row_table = match write_txn.open_table_logged(user_rows_table_def(&row_table_name)) {
        Ok(t) => t,
        // 行ストア未作成（既存行 0 件）。
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(ConversionOutcome::Done),
        Err(e) => return Err(map_row_table_error(e)),
    };

    let mut resume: Option<(String, u64)> = None;
    loop {
        let mut keys: Vec<(String, u64)> = Vec::new();
        keys.try_reserve_exact(REWRITE_BATCH_KEYS)
            .map_err(|_| corrupt("failed to reserve row rewrite batch"))?;
        {
            let start = match &resume {
                Some((t, id)) => Bound::Excluded((t.as_str(), *id)),
                None => Bound::Unbounded,
            };
            for entry in row_table.range::<(&str, u64)>((start, Bound::Unbounded))? {
                let (k, _v) = entry?;
                let (tenant, id) = k.value();
                keys.push((tenant.to_string(), id));
                if keys.len() >= REWRITE_BATCH_KEYS {
                    break;
                }
            }
        }
        let Some(last) = keys.last().cloned() else {
            return Ok(ConversionOutcome::Done);
        };
        let full = keys.len() >= REWRITE_BATCH_KEYS;

        for (tenant, id) in &keys {
            // Issue #3552: 既存行の走査・書き換え中も文の期限・切断検出を確認する（commit 前の `Err`。
            // 副作用ゼロ。Tx 内の `ALTER COLUMN TYPE` は Tx の持続時間上限の期限もここで見る）。
            crate::interrupt::check_reason_at("column_rewrite_scan_1")
                .map_err(CatalogError::Interrupted)?;
            let raw: Vec<u8> = match row_table.get((tenant.as_str(), *id))? {
                Some(g) => g.value().to_vec(),
                None => return Err(corrupt("row vanished during column rewrite")),
            };
            // 行キーとヘッダのテナントの整合もここで検証される（不整合は破損として固定文言）。
            let row = decode_row_for_key(
                tenant,
                crate::storage::rowid::RowId::from_legacy_id(*id),
                &raw,
            )
            .map_err(|_| corrupt("failed to decode row during column rewrite"))?;
            let mut values = decode_scalar_columns(old_schema, &row.metadata)
                .map_err(|_| corrupt("failed to decode row payload during column rewrite"))?;
            let converted = {
                let view = scan_scalar_columns(old_schema, &row.metadata)
                    .map_err(|_| corrupt("failed to scan row payload during column rewrite"))?;
                let evaluated = match eval_with_scalars(&conv.bound, *id, &row.embedding, &view) {
                    Ok(v) => v,
                    Err(e) => return Ok(ConversionOutcome::Failed(redact_row_conversion_error(e))),
                };
                match expr_value_to_column_value(
                    &conv.target_ty,
                    conv.nullable,
                    &conv.column_name,
                    evaluated,
                ) {
                    Ok(v) => v,
                    Err(e) => return Ok(ConversionOutcome::Failed(redact_row_conversion_error(e))),
                }
            };
            let slot = values
                .get_mut(logical_index)
                .ok_or_else(|| corrupt("column index out of range during column rewrite"))?;
            *slot = converted;
            let metadata = match encode_scalar_columns(new_schema, &values) {
                Ok(m) => m,
                // 新しい型の不変条件（長さ・精度等）を満たさない値。値を含まない固定文言にする。
                Err(_) => {
                    return Ok(ConversionOutcome::Failed(SqlSurfaceError::InvalidInput {
                        detail: "converted value is not valid for the new column type".to_string(),
                    }))
                }
            };
            let encoded = encode_row(&RowInput {
                tenant_id: &row.tenant_id,
                visibility: row.visibility,
                embedding: &row.embedding,
                metadata: &metadata,
            })
            .map_err(|_| corrupt("failed to encode row during column rewrite"))?;
            row_table.insert((tenant.as_str(), *id), encoded.as_slice())?;
        }

        if !full {
            return Ok(ConversionOutcome::Done);
        }
        resume = Some(last);
    }
}

/// `ALTER TABLE ... ADD COLUMN <列> ... GENERATED ALWAYS AS (<式>) STORED` の全行バックフィル
/// （TABLE-50・RECOVER-11・Issue #3330）。`catalog::Storage::alter_table_add_generated_column_in_txn`
/// が、新しい列をカタログへ書いた直後（同一 write txn・カタログのハンドルを手放した後）に呼ぶ。
///
/// 全テナント・全可視性の既存行を `old_schema`（列を足す前）で読み、末尾に `Value::Null` の新しい列を
/// 足してから、単一の計算器（[`CompiledGeneratedColumns`]。INSERT・UPDATE の計算点と同じ実装で
/// 第 2 の評価器は作らない）で新しい列 `new_index` だけを計算し、`new_schema` で再エンコードする。
/// 既存の生成列の値は変えない。`PolicyContext` で絞らない理由と固定文言の方針は
/// [`rewrite_rows_with_conversion_in_txn`] と同じ（共有資源への DDL。値・テナント・行 id を載せない）。
/// 評価エラー（`22012`・`22003`・`23502` 等）は [`ConversionOutcome::Failed`] で返し、呼び出し元は
/// commit せず txn を破棄する（カタログ・行とも不変）。変更ログ（`open_table_logged`）に捕捉されるため、
/// レプリカ・PITR は計算済みの値をそのまま適用する。行数に上限は置かない（キーは
/// [`REWRITE_BATCH_KEYS`] 単位で集める）。
pub(crate) fn backfill_generated_column_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    old_schema: &TableSchema,
    new_schema: &TableSchema,
    new_index: usize,
) -> Result<ConversionOutcome, CatalogError> {
    use crate::tenant::TenantWriteError as W;
    let row_table_name = user_rows_table_name(table_name);
    let mut row_table = match write_txn.open_table_logged(user_rows_table_def(&row_table_name)) {
        Ok(t) => t,
        // 行ストア未作成（既存行 0 件）。
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(ConversionOutcome::Done),
        Err(e) => return Err(map_row_table_error(e)),
    };
    // 保存式の再解析・再束縛は行ループの外で 1 回だけ行う。漂流は破損（`XX000`）。
    let Some(compiled) =
        crate::sql::generated_column::CompiledGeneratedColumns::compile_any(new_schema)
            .map_err(|_| corrupt("generated column definition is corrupt"))?
    else {
        return Err(corrupt("generated column definition is corrupt"));
    };
    let only = [new_index];

    let mut resume: Option<(String, u64)> = None;
    loop {
        let mut keys: Vec<(String, u64)> = Vec::new();
        keys.try_reserve_exact(REWRITE_BATCH_KEYS)
            .map_err(|_| corrupt("failed to reserve row rewrite batch"))?;
        {
            let start = match &resume {
                Some((t, id)) => Bound::Excluded((t.as_str(), *id)),
                None => Bound::Unbounded,
            };
            for entry in row_table.range::<(&str, u64)>((start, Bound::Unbounded))? {
                let (k, _v) = entry?;
                let (tenant, id) = k.value();
                keys.push((tenant.to_string(), id));
                if keys.len() >= REWRITE_BATCH_KEYS {
                    break;
                }
            }
        }
        let Some(last) = keys.last().cloned() else {
            return Ok(ConversionOutcome::Done);
        };
        let full = keys.len() >= REWRITE_BATCH_KEYS;

        for (tenant, id) in &keys {
            // Issue #3314: 既存行の走査中も文の期限・切断検出を確認する（commit 前の `Err`。副作用ゼロ）。
            crate::interrupt::check_reason().map_err(CatalogError::Interrupted)?;
            let raw: Vec<u8> = match row_table.get((tenant.as_str(), *id))? {
                Some(g) => g.value().to_vec(),
                None => return Err(corrupt("row vanished during column rewrite")),
            };
            // 行キーとヘッダのテナントの整合もここで検証される（不整合は破損として固定文言）。
            let row = decode_row_for_key(
                tenant,
                crate::storage::rowid::RowId::from_legacy_id(*id),
                &raw,
            )
            .map_err(|_| corrupt("failed to decode row during column rewrite"))?;
            // fast default の列は `fill_value` で補われた値として得られる。
            let mut values = decode_scalar_columns(old_schema, &row.metadata)
                .map_err(|_| corrupt("failed to decode row payload during column rewrite"))?;
            if values.len() != new_index {
                return Err(corrupt("column index out of range during column rewrite"));
            }
            values.push(Value::Null);
            if let Err(e) = compiled.compute_values(*id, &row.embedding, &mut values, Some(&only)) {
                return match e {
                    W::SetExpressionEvaluationFailed(inner) => Ok(ConversionOutcome::Failed(
                        redact_row_conversion_error(inner),
                    )),
                    // 行を符号化できない（行サイズの上限など）。値を含まない固定文言にする。
                    W::Catalog(CatalogError::Invalid(_)) => Ok(ConversionOutcome::Failed(
                        SqlSurfaceError::payload_too_large(
                            "generated column value exceeds the row size limit",
                        ),
                    )),
                    _ => Err(corrupt("failed to compute generated column")),
                };
            }
            let metadata = match encode_scalar_columns(new_schema, &values) {
                Ok(m) => m,
                Err(_) => {
                    return Ok(ConversionOutcome::Failed(
                        SqlSurfaceError::payload_too_large(
                            "generated column value exceeds the row size limit",
                        ),
                    ))
                }
            };
            let encoded = encode_row(&RowInput {
                tenant_id: &row.tenant_id,
                visibility: row.visibility,
                embedding: &row.embedding,
                metadata: &metadata,
            })
            .map_err(|_| corrupt("failed to encode row during column rewrite"))?;
            row_table.insert((tenant.as_str(), *id), encoded.as_slice())?;
        }

        if !full {
            return Ok(ConversionOutcome::Done);
        }
        resume = Some(last);
    }
}

/// SERIAL・IDENTITY 列の追加（`ALTER TABLE ... ADD COLUMN`。TABLE-24・SQL-80・Issue #3605）で、全テナント・
/// 全可視性の既存行へ採番を埋め戻す（`catalog::sequence::add_column_with_implicit_sequence_in_txn` が、列を
/// カタログへ足した後に同一 write txn 内で呼ぶ）。TABLE-5 の O(1)（fast default）の例外で、行を書き直す。
///
/// 値は行ストアのキー順 `(tenant, rowid)` に `numbering`（採番源。暗黙 SEQUENCE はテナントごとに START から、
/// 既存 SEQUENCE は各テナントの現在位置から）が振る。
/// [`backfill_generated_column_in_txn`] と同じく共有資源への DDL のため `PolicyContext` で絞らず、エラーは
/// 値・テナント・行 id を含まない固定文言にする。NO CYCLE の上限到達は `2200H`、行サイズ超過は `54000`
/// （いずれも [`ConversionOutcome::Failed`]。呼び出し元は commit せず txn を破棄する）。変更ログに捕捉される
/// （`open_table_logged`）ため、レプリカ・PITR は採番済みの値をそのまま適用する。行数に上限は置かない
/// （キーは [`REWRITE_BATCH_KEYS`] 単位で集める）。確認点 `add_column_backfill` が文の期限・Tx の持続時間上限を守る。
pub(crate) fn backfill_serial_column_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    old_schema: &TableSchema,
    new_schema: &TableSchema,
    new_index: usize,
    numbering: &mut dyn crate::catalog::sequence::BackfillNumberSource,
) -> Result<ConversionOutcome, CatalogError> {
    use crate::catalog::sequence::AllocError;
    let row_table_name = user_rows_table_name(table_name);
    let mut row_table = match write_txn.open_table_logged(user_rows_table_def(&row_table_name)) {
        Ok(t) => t,
        // 行ストア未作成（既存行 0 件）。
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(ConversionOutcome::Done),
        Err(e) => return Err(map_row_table_error(e)),
    };
    let column_ty = new_schema
        .columns
        .get(new_index)
        .map(|c| c.ty.clone())
        .ok_or_else(|| corrupt("column index out of range during column rewrite"))?;

    let mut resume: Option<(String, u64)> = None;
    loop {
        let mut keys: Vec<(String, u64)> = Vec::new();
        keys.try_reserve_exact(REWRITE_BATCH_KEYS)
            .map_err(|_| corrupt("failed to reserve row rewrite batch"))?;
        {
            let start = match &resume {
                Some((t, id)) => Bound::Excluded((t.as_str(), *id)),
                None => Bound::Unbounded,
            };
            for entry in row_table.range::<(&str, u64)>((start, Bound::Unbounded))? {
                let (k, _v) = entry?;
                let (tenant, id) = k.value();
                keys.push((tenant.to_string(), id));
                if keys.len() >= REWRITE_BATCH_KEYS {
                    break;
                }
            }
        }
        let Some(last) = keys.last().cloned() else {
            numbering.finish(write_txn)?;
            return Ok(ConversionOutcome::Done);
        };
        let full = keys.len() >= REWRITE_BATCH_KEYS;

        for (tenant, id) in &keys {
            // 既存行の走査中も文の期限・切断検出を確認する（commit 前の `Err`。副作用ゼロ）。
            crate::interrupt::check_reason_at("add_column_backfill")
                .map_err(CatalogError::Interrupted)?;
            let raw: Vec<u8> = match row_table.get((tenant.as_str(), *id))? {
                Some(g) => g.value().to_vec(),
                None => return Err(corrupt("row vanished during column rewrite")),
            };
            // 行キーとヘッダのテナントの整合もここで検証される（不整合は破損として固定文言）。
            let row = decode_row_for_key(
                tenant,
                crate::storage::rowid::RowId::from_legacy_id(*id),
                &raw,
            )
            .map_err(|_| corrupt("failed to decode row during column rewrite"))?;
            let mut values = decode_scalar_columns(old_schema, &row.metadata)
                .map_err(|_| corrupt("failed to decode row payload during column rewrite"))?;
            if values.len() != new_index {
                return Err(corrupt("column index out of range during column rewrite"));
            }
            let number = match numbering.next_for(write_txn, tenant) {
                Ok(n) => n,
                Err(AllocError::LimitReached { ascending }) => {
                    return Ok(ConversionOutcome::Failed(
                        SqlSurfaceError::SequenceGeneratorLimitExceeded { ascending },
                    ))
                }
                Err(AllocError::TooManyCursors) => {
                    return Ok(ConversionOutcome::Failed(
                        SqlSurfaceError::payload_too_large("too many sequences"),
                    ))
                }
                Err(AllocError::Poisoned) => {
                    return Ok(ConversionOutcome::Failed(SqlSurfaceError::Internal {
                        detail: "sequence allocator unavailable".to_string(),
                    }))
                }
                Err(AllocError::Catalog(e)) => return Err(e),
            };
            // 列型へ収める。暗黙 SEQUENCE の範囲は列型の範囲内なので通常は失敗しない（多層防御。固定文言）。
            let out_of_range = || {
                ConversionOutcome::Failed(SqlSurfaceError::numeric_out_of_range(
                    "sequence value out of range for the column type",
                ))
            };
            let value = match column_ty {
                crate::catalog::ColumnType::SmallInt => match i16::try_from(number) {
                    Ok(v) => Value::Integer(i32::from(v)),
                    Err(_) => return Ok(out_of_range()),
                },
                crate::catalog::ColumnType::Integer => match i32::try_from(number) {
                    Ok(v) => Value::Integer(v),
                    Err(_) => return Ok(out_of_range()),
                },
                crate::catalog::ColumnType::BigInt => Value::BigInt(number),
                _ => return Err(corrupt("sequence column is not an integer type")),
            };
            values.push(value);
            let metadata = match encode_scalar_columns(new_schema, &values) {
                Ok(m) => m,
                Err(_) => {
                    return Ok(ConversionOutcome::Failed(
                        SqlSurfaceError::payload_too_large(
                            "serial column value exceeds the row size limit",
                        ),
                    ))
                }
            };
            let encoded = encode_row(&RowInput {
                tenant_id: &row.tenant_id,
                visibility: row.visibility,
                embedding: &row.embedding,
                metadata: &metadata,
            })
            .map_err(|_| corrupt("failed to encode row during column rewrite"))?;
            row_table.insert((tenant.as_str(), *id), encoded.as_slice())?;
        }

        if !full {
            numbering.finish(write_txn)?;
            return Ok(ConversionOutcome::Done);
        }
        resume = Some(last);
    }
}

fn scan_rows_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    old_schema: &TableSchema,
    new_schema: &TableSchema,
    logical_index: usize,
    mode: Mode,
) -> Result<RewriteOutcome, CatalogError> {
    let row_table_name = user_rows_table_name(table_name);
    let mut row_table = match write_txn.open_table_logged(user_rows_table_def(&row_table_name)) {
        Ok(t) => t,
        // 行ストア未作成（既存行 0 件）。
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(RewriteOutcome::Done),
        Err(e) => return Err(map_row_table_error(e)),
    };

    let mut resume: Option<(String, u64)> = None;
    loop {
        let mut keys: Vec<(String, u64)> = Vec::new();
        keys.try_reserve_exact(REWRITE_BATCH_KEYS)
            .map_err(|_| corrupt("failed to reserve row rewrite batch"))?;
        {
            let start = match &resume {
                Some((t, id)) => Bound::Excluded((t.as_str(), *id)),
                None => Bound::Unbounded,
            };
            for entry in row_table.range::<(&str, u64)>((start, Bound::Unbounded))? {
                let (k, _v) = entry?;
                let (tenant, id) = k.value();
                keys.push((tenant.to_string(), id));
                if keys.len() >= REWRITE_BATCH_KEYS {
                    break;
                }
            }
        }
        let Some(last) = keys.last().cloned() else {
            return Ok(RewriteOutcome::Done);
        };
        let full = keys.len() >= REWRITE_BATCH_KEYS;

        for (tenant, id) in &keys {
            // Issue #3552: 既存行の走査・書き換え中も文の期限・切断検出を確認する（commit 前の `Err`。
            // 副作用ゼロ。Tx 内の `ALTER COLUMN TYPE` は Tx の持続時間上限の期限もここで見る）。
            crate::interrupt::check_reason_at("column_rewrite_scan_2")
                .map_err(CatalogError::Interrupted)?;
            let raw: Vec<u8> = match row_table.get((tenant.as_str(), *id))? {
                Some(g) => g.value().to_vec(),
                None => return Err(corrupt("row vanished during column rewrite")),
            };
            let row = decode_row_for_key(
                tenant,
                crate::storage::rowid::RowId::from_legacy_id(*id),
                &raw,
            )
            .map_err(|_| corrupt("failed to decode row during column rewrite"))?;
            let mut values = decode_scalar_columns(old_schema, &row.metadata)
                .map_err(|_| corrupt("failed to decode row payload during column rewrite"))?;
            let slot = values
                .get_mut(logical_index)
                .ok_or_else(|| corrupt("column index out of range during column rewrite"))?;
            if matches!(mode, Mode::Rewrite(WideningKind::CharFamily)) {
                let (Some(from), Some(to)) = (
                    old_schema.columns.get(logical_index).map(|c| &c.ty),
                    new_schema.columns.get(logical_index).map(|c| &c.ty),
                ) else {
                    return Err(corrupt("column index out of range during column rewrite"));
                };
                let converted = match slot {
                    Value::Null => continue,
                    Value::Text(s) => {
                        let limit = usize::try_from(crate::row_codec::MAX_TEXT_FIELD_LEN)
                            .unwrap_or(usize::MAX);
                        match crate::row_codec::convert_char_family(from, to, s, limit) {
                            Ok(c) => c.into_owned(),
                            Err(e) => return Ok(RewriteOutcome::CharLength(e)),
                        }
                    }
                    _ => return Err(corrupt("unexpected value type during column rewrite")),
                };
                // 変換しても値が変わらない行は書き換えない。
                if matches!(slot, Value::Text(s) if *s == converted) {
                    continue;
                }
                *slot = Value::Text(converted);
                let metadata = encode_scalar_columns(new_schema, &values)
                    .map_err(|_| corrupt("failed to encode row payload during column rewrite"))?;
                let encoded = encode_row(&RowInput {
                    tenant_id: &row.tenant_id,
                    visibility: row.visibility,
                    embedding: &row.embedding,
                    metadata: &metadata,
                })
                .map_err(|_| corrupt("failed to encode row during column rewrite"))?;
                row_table.insert((tenant.as_str(), *id), encoded.as_slice())?;
                continue;
            }
            let kind = match mode {
                Mode::ValidateSmallInt => {
                    match slot {
                        Value::Null => {}
                        Value::Integer(i) if i16::try_from(*i).is_ok() => {}
                        Value::Integer(_) => return Ok(RewriteOutcome::OutOfRange),
                        _ => return Err(corrupt("unexpected value type during column rewrite")),
                    }
                    continue;
                }
                Mode::Rewrite(kind) => kind,
            };
            *slot = match (kind, std::mem::replace(slot, Value::Null)) {
                (_, Value::Null) => Value::Null,
                (WideningKind::IntegerToBigInt, Value::Integer(i)) => Value::BigInt(i64::from(i)),
                (WideningKind::BigIntToSmallInt, Value::BigInt(i)) => {
                    match i32::try_from(i).ok().filter(|v| i16::try_from(*v).is_ok()) {
                        Some(v) => Value::Integer(v),
                        None => return Ok(RewriteOutcome::OutOfRange),
                    }
                }
                (WideningKind::RealToDouble, Value::Real(r)) => {
                    Value::Double(crate::scalar_float::canonicalize_double(f64::from(r)))
                }
                // `CharFamily` は上で処理済みで到達しない。
                _ => return Err(corrupt("unexpected value type during column rewrite")),
            };
            let metadata = encode_scalar_columns(new_schema, &values)
                .map_err(|_| corrupt("failed to encode row payload during column rewrite"))?;
            let encoded = encode_row(&RowInput {
                tenant_id: &row.tenant_id,
                visibility: row.visibility,
                embedding: &row.embedding,
                metadata: &metadata,
            })
            .map_err(|_| corrupt("failed to encode row during column rewrite"))?;
            row_table.insert((tenant.as_str(), *id), encoded.as_slice())?;
        }

        if !full {
            return Ok(RewriteOutcome::Done);
        }
        resume = Some(last);
    }
}
