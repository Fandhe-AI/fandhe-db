//! UDF（ユーザー定義関数）カタログのスキーマと保存形式、および Storage 水準の読み書き
//! （SQL-66 のポインタ・TABLE-27・RLS-12・TASK-309 の関連。設計記録: `docs/design/udf-catalog.md`）。
//!
//! 役割: セッション単位の `sql::udf_call::UdfRegistry` にしか無い関数定義を redb へ永続化する土台
//! （テーブル定義・定義 blob の版付き符号化・crate 内部の保存／読み出し API）。書き込みは
//! `CREATE FUNCTION`／`DROP FUNCTION`（`sql::udf_ddl`）が呼ぶ。
//!
//! 遅延作成: [`FUNCTIONS_TABLE`]／[`FUNCTION_ID_COUNTER_TABLE`] は最初の書き込みまで作らず、
//! 読み取りは `TableDoesNotExist` を 0 件と扱う（UDF を使わない DB のファイル構成は変わらない）。
//!
//! テナント境界（P0）: キーの先頭を `scope`（検証済みの `tenant_id`）にし、他テナントの定義を構造上
//! 引けないようにする。存在しない名前と他テナントにしか無い名前は同じ経路・同じ結果になる。
//! エラー文言は固定で、blob の断片・tenant_id・本体の原文を含めない。
//!
//! 標準形の本体: `FunctionDef::standard_body` と、参照先への依存辺（`catalog::function_dependency`）を持つ。
//! 辺は作成・置換と同じ write txn で検証・記録し、関数の削除で掃除する。参照先関数の `DROP` は
//! 依存元があれば `CASCADE` でも `2BP01`。
//!
//! fail-closed: 未知の版・タグ・flag ビット、切断、末尾の余り、上限超過、キーと値のシグネチャ不一致は
//! `CorruptSchema` とし、decode で黙って補正・既定化しない。

use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::writer_use::WriterUse;
use redb::{ReadableDatabase, ReadableTable, TableDefinition};

use crate::sql::udf_call::ExprArith;
use crate::storage::read_source::ReadSource;

use super::privilege::owner::OwnerGate;
use super::privilege::PrivilegeObject;
use super::txn_target::{CatalogStage, CatalogTarget};
use crate::storage::MAX_TENANT_ID_LEN;

use super::{
    validate_catalog_param, validate_identifier, validate_relation_key, CatalogError, ColumnType,
    Result, Storage, MAX_VIEW_BODY_BYTES,
};

/// UDF 定義の専用カタログ表。キーは `(scope, function_key, arg_signature)`、値は定義 blob。
pub(crate) const FUNCTIONS_TABLE: TableDefinition<(&str, &str, &str), &[u8]> =
    TableDefinition::new("functions");

/// UDF 内部 ID カウンタ（固定キー 1 行の単調カウンタ。1 始まりで再利用しない）。
pub(crate) const FUNCTION_ID_COUNTER_TABLE: TableDefinition<&str, u64> =
    TableDefinition::new("function_id_counter");

/// [`FUNCTION_ID_COUNTER_TABLE`] の唯一のキー。
const FUNCTION_ID_COUNTER_KEY: &str = "next_id";

/// 定義 blob の版。形式を変える場合は新しい版を足し、旧版の decode を残す。
/// 集合返却（`RETURNS SETOF`／`RETURNS TABLE`。Issue #2220）の定義だけが v2 で書かれ、スカラー・
/// トリガ・宣言的な定義は従来どおり v1 のまま書く（既存 DB のバイト列を変えない）。
pub(crate) const FUNCTION_DEF_VERSION: u8 = 1;

/// 集合返却の定義を書く blob の版（v1 のフィールド列の後ろに戻り値の形を足す）。
pub(crate) const FUNCTION_DEF_VERSION_SET: u8 = 2;

/// `RETURNS TABLE (...)` の列数の上限（引数数の上限と同じ値。確保の前に検査する）。
pub(crate) const MAX_FUNCTION_TABLE_COLUMNS: usize = MAX_FUNCTION_PARAMS;

/// v2 の戻り値の形のタグ。
const SHAPE_TAG_SETOF: u8 = 1;
const SHAPE_TAG_TABLE: u8 = 2;

/// 引数数の格納形式上の上限（SQL-66 (5) の引数の数の上限に合わせる）。
pub(crate) const MAX_FUNCTION_PARAMS: usize = 100;

/// 関数本体（原文）の最大バイト数（ビュー本体と同じ上限）。
pub(crate) const MAX_FUNCTION_BODY_BYTES: usize = MAX_VIEW_BODY_BYTES;

/// スコープあたりの関数定義数の既定上限（SQL-66 (5) の既定値）。
pub(crate) const MAX_FUNCTIONS: usize = 64;

/// 同名の定義が既にあるときの `Invalid` の固定文言。`sql::udf_ddl` が 42723 へ写す判定に使う
/// （文言の比較を 1 箇所に集約する。前例: `ROW_IDENTITY_UNSUPPORTED_MESSAGE`）。
pub(crate) const FUNCTION_ALREADY_EXISTS_MESSAGE: &str = "function already exists";

/// 名前指定の削除が複数の多重定義に当たった場合の `Invalid` の固定文言（防御的。42725 へ写す）。
pub(crate) const FUNCTION_AMBIGUOUS_MESSAGE: &str = "function name is not unique";

/// `CREATE OR REPLACE FUNCTION` の置換で再帰（循環）定義になるときの `Invalid` の固定文言
/// （`sql::udf_ddl` が `0A000` へ写す。write txn 内の最新カタログに対する検査結果。Issue #1917）。
pub(crate) const FUNCTION_RECURSIVE_MESSAGE: &str =
    "recursive function definitions are not supported";

/// `CREATE OR REPLACE FUNCTION` が戻り値の型を変えようとしたときの `Invalid` の固定文言
/// （`sql::udf_ddl` が `42P13` へ写す。SQL-66 (2)・Issue #1917）。
pub(crate) const FUNCTION_CANNOT_CHANGE_RETURN_TYPE_MESSAGE: &str =
    "cannot change return type of existing function";

/// `CREATE OR REPLACE FUNCTION` が引数名を変えようとしたときの `Invalid` の固定文言
/// （`sql::udf_ddl` が `42P13` へ写す。SQL-66 (2)・Issue #1917）。
pub(crate) const FUNCTION_CANNOT_CHANGE_PARAM_NAME_MESSAGE: &str =
    "cannot change name of input parameter";

/// 型タグ・param 文字列の最大バイト数（確保前の上限検査用）。
const MAX_TYPE_FIELD_BYTES: usize = 128;

/// 識別子（関数キー・引数名）文字列の最大バイト数。`#<u64>.` 接頭辞を含めても収まる値。
const MAX_NAME_FIELD_BYTES: usize = 96;

/// 所有者の予約領域。SQL-40（ロール）が入るまでは常に 0。
const OWNER_TAG_NONE: u8 = 0;

/// 型注釈なし（SQL-9 の宣言的な形）を表すシグネチャのトークン。
const UNTYPED_TOKEN: &str = "?";

/// シグネチャの区切り。識別子にも catalog param の文字集合にも現れない。
const SIGNATURE_SEPARATOR: char = ';';

const FLAG_STRICT: u8 = 0b01;
const FLAG_SECURITY_DEFINER: u8 = 0b10;
/// SQL 標準形の本体（`RETURN`・`BEGIN ATOMIC`。Issue #2219）。予約ビットの 1 つを使うだけで配置は
/// 変わらないため、版は上げない（旧 blob の decode は不変。新 blob を旧バイナリが読むと未知ビットの
/// `CorruptSchema`＝fail-closed）。
const FLAG_SQL_STANDARD_BODY: u8 = 0b100;
const FLAG_MASK: u8 = FLAG_STRICT | FLAG_SECURITY_DEFINER | FLAG_SQL_STANDARD_BODY;

/// 関数の実装言語。将来の言語（WASM 等）は新しいタグ値で足す（既存値は変えない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FunctionLanguage {
    /// 型注釈なしの宣言的な形（SQL-9）。
    Declarative,
    /// `LANGUAGE sql`。
    Sql,
    /// `LANGUAGE plpgsql`。
    Plpgsql,
}

impl FunctionLanguage {
    fn tag(self) -> u8 {
        match self {
            Self::Declarative => 1,
            Self::Sql => 2,
            Self::Plpgsql => 3,
        }
    }

    fn from_tag(tag: u8) -> Result<Self> {
        match tag {
            1 => Ok(Self::Declarative),
            2 => Ok(Self::Sql),
            3 => Ok(Self::Plpgsql),
            _ => Err(corrupt()),
        }
    }
}

/// 揮発性（SQL-67 (3)。既定は `Volatile`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Volatility {
    Immutable,
    Stable,
    Volatile,
}

impl Volatility {
    fn tag(self) -> u8 {
        match self {
            Self::Immutable => 1,
            Self::Stable => 2,
            Self::Volatile => 3,
        }
    }

    fn from_tag(tag: u8) -> Result<Self> {
        match tag {
            1 => Ok(Self::Immutable),
            2 => Ok(Self::Stable),
            3 => Ok(Self::Volatile),
            _ => Err(corrupt()),
        }
    }
}

/// `SECURITY INVOKER`（既定）／`SECURITY DEFINER`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Security {
    Invoker,
    Definer,
}

/// `PARALLEL` 属性（受理と保存のみで結果を変えない属性）。既定は `Unsafe`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Parallel {
    Unsafe,
    Restricted,
    Safe,
}

impl Parallel {
    fn tag(self) -> u8 {
        match self {
            Self::Unsafe => 1,
            Self::Restricted => 2,
            Self::Safe => 3,
        }
    }

    fn from_tag(tag: u8) -> Result<Self> {
        match tag {
            1 => Ok(Self::Unsafe),
            2 => Ok(Self::Restricted),
            3 => Ok(Self::Safe),
            _ => Err(corrupt()),
        }
    }
}

/// 関数の属性句の保存値。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FunctionAttributes {
    pub(crate) volatility: Volatility,
    /// `true` = `STRICT`、`false` = `CALLED ON NULL INPUT`（既定）。
    pub(crate) strict: bool,
    pub(crate) security: Security,
    pub(crate) parallel: Parallel,
    /// `COST`。有限かつ 0 より大きい値に限る。`None` は既定。
    pub(crate) cost: Option<f64>,
    /// `ROWS`。有限かつ 0 より大きい値に限る。`None` は既定。
    pub(crate) rows: Option<f64>,
}

impl FunctionAttributes {
    /// 本体の書き込みを許す揮発性か（`VOLATILE` のみ）。`IMMUTABLE`／`STABLE` は PostgreSQL と同じく
    /// 定義時には拒否せず、実行時に書き込みを `0A000` にする。`core::routine_call` が呼び出しごとの
    /// `PlCallOptions::may_write` を決める入口（Issue #2217・#2218）。入れ子の呼び出しでは外側の
    /// 呼び出しが書き込み不可なら内側も書き込み不可になる（fail-closed）。
    pub(crate) fn allows_writes(&self) -> bool {
        self.volatility == Volatility::Volatile
    }
}

impl Default for FunctionAttributes {
    fn default() -> Self {
        Self {
            volatility: Volatility::Volatile,
            strict: false,
            security: Security::Invoker,
            parallel: Parallel::Unsafe,
            cost: None,
            rows: None,
        }
    }
}

/// 型の保存値。[`ColumnType::catalog_fields`] の `(tag, param)` 1 対をそのまま持つ。ENUM の語彙は
/// `ENUM_TYPES_TABLE` 側が正のため、ここでは `ColumnType` を直接持たない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FunctionType {
    pub(crate) tag: String,
    pub(crate) param: String,
}

/// ENUM 型名の解決を拒否するコールバック（本 Issue では ENUM を受理しない。encode・decode 共通）。
fn reject_enum(_name: &str) -> Result<std::sync::Arc<super::EnumTypeDef>> {
    Err(CatalogError::Invalid(
        "enum type is not supported in function signatures".to_string(),
    ))
}

/// 擬似型 `trigger` のタグ（`RETURNS trigger` の保存形。Issue #2228）。列型ではないため
/// [`FunctionType::to_column_type`]・引数の型には使えない。
const TRIGGER_TAG: &str = "trigger";

impl FunctionType {
    /// 擬似型 `trigger`（`RETURNS trigger` の戻り値の位置だけに置ける。Issue #2228）。
    pub(crate) fn trigger() -> Self {
        Self {
            tag: TRIGGER_TAG.to_string(),
            param: String::new(),
        }
    }

    /// 擬似型 `trigger` か（`catalog::trigger::returns_trigger` の判定の根拠）。
    pub(crate) fn is_trigger(&self) -> bool {
        self.tag == TRIGGER_TAG && self.param.is_empty()
    }

    /// 戻り値の位置の検証。擬似型 `trigger` を許す以外は [`Self::validate`] と同じ。
    fn validate_return(&self) -> Result<()> {
        if self.is_trigger() {
            Ok(())
        } else {
            self.validate()
        }
    }

    /// `ColumnType` から保存値を作る。ENUM（および要素が ENUM の配列）は拒否する。
    pub(crate) fn from_column_type(ty: &ColumnType) -> Result<Self> {
        let (tag, param) = ty.catalog_fields();
        let out = Self {
            tag: tag.to_string(),
            param,
        };
        out.validate()?;
        Ok(out)
    }

    /// 保存値を `ColumnType` へ復元する（#1921 が登録時に使う入口）。
    pub(crate) fn to_column_type(&self) -> Result<ColumnType> {
        validate_catalog_param(&self.param)?;
        ColumnType::from_catalog_fields(&self.tag, &self.param, &mut reject_enum)
    }

    /// タグ・param の文法を検証する（未知タグ・不正 param・ENUM は `Invalid`）。
    fn validate(&self) -> Result<()> {
        // 復号側の上限（MAX_TYPE_FIELD_BYTES）と同じ長さを保存前に強制し、読み出せない定義を拒否する。
        if self.tag.len() > MAX_TYPE_FIELD_BYTES || self.param.len() > MAX_TYPE_FIELD_BYTES {
            return Err(CatalogError::Invalid(
                "function type field too long".to_string(),
            ));
        }
        self.to_column_type().map(|_| ())
    }

    /// 型の同一性トークン（typmod・次元・最大長を落とした形）。検証済みの値にのみ呼ぶ。
    pub(crate) fn identity_token(&self) -> String {
        if self.tag == "array" {
            let elem = self.param.split(',').next().unwrap_or("");
            format!("array:{elem}")
        } else {
            self.tag.clone()
        }
    }
}

/// 関数の仮引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FunctionParam {
    pub(crate) name: Option<String>,
    /// `None` = 型注釈なし（SQL-9 の宣言的な形）。
    pub(crate) ty: Option<FunctionType>,
}

/// 関数の戻り値の形（Issue #2220）。`SetOf` の要素型は [`FunctionDef::return_type`] に持ち、`Table` は
/// 列名つきの列の並びを持つ（このとき `return_type` は `None`）。
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) enum ReturnShape {
    /// `RETURNS <型>`・`RETURNS trigger`・型注釈なし（従来の形）。
    #[default]
    Scalar,
    /// `RETURNS SETOF <スカラー型>`。
    SetOf,
    /// `RETURNS TABLE (<列名> <型>, ...)`。
    Table(Vec<(String, FunctionType)>),
}

/// 関数定義の保存値。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FunctionDef {
    /// 内部 ID（1 以上・再利用しない）。[`Storage::create_function`] が払い出す。
    pub(crate) id: u64,
    /// relation キー形（`public` は裸の名前、SCHEMA 配下は `#<schema_id>.<name>`）。ASCII 小文字。
    pub(crate) function_key: String,
    pub(crate) params: Vec<FunctionParam>,
    /// `None` = 型注釈なし（`RETURNS TABLE` のときも `None`。列は [`Self::return_shape`]）。
    pub(crate) return_type: Option<FunctionType>,
    /// 戻り値の形（Issue #2220）。`Scalar` 以外の定義だけ blob v2 で保存する。
    pub(crate) return_shape: ReturnShape,
    pub(crate) language: FunctionLanguage,
    /// 本体の原文（ドル引用を含めそのまま）。再解析は呼び出し側が許可リストパーサーで行う。
    pub(crate) body_source: String,
    pub(crate) attrs: FunctionAttributes,
    /// SQL 標準形の本体で定義された関数か（Issue #2219）。`body_source` は `LANGUAGE sql` の文字列本体と
    /// 同じ形で、呼び出し時の経路も同じ。目印は「定義時に名前を解決し、依存辺を持つ」ことを表す。
    pub(crate) standard_body: bool,
    /// 本体の計算の版（Issue #4647）。宣言的な関数の本体の束縛が使う。記録が無い関数は [`ExprArith::Float`]。
    pub(crate) arith: ExprArith,
}

fn corrupt() -> CatalogError {
    CatalogError::CorruptSchema("invalid function definition".to_string())
}

/// 引数型の並びの正準文字列（多重定義の識別子。SQL-66 (2)）。typmod・配列の最大長と次元は
/// 区別せず、型注釈なしは `?`、引数 0 個は空文字列。ENUM・未知の型は `Invalid`。
pub(crate) fn arg_signature(params: &[FunctionParam]) -> Result<String> {
    let mut out = String::new();
    for (i, p) in params.iter().enumerate() {
        if i > 0 {
            out.push(SIGNATURE_SEPARATOR);
        }
        match &p.ty {
            None => out.push_str(UNTYPED_TOKEN),
            Some(t) => {
                t.validate()?;
                out.push_str(&t.identity_token());
            }
        }
    }
    Ok(out)
}

/// 関数キーを検証して ASCII 小文字へ正規化する。
fn normalize_key(key: &str) -> Result<String> {
    validate_relation_key(key)?;
    Ok(key.to_ascii_lowercase())
}

/// 形状の検証（encode の前段と decode の後段で共有する。ID 以外のすべて）。
fn validate_shape(def: &FunctionDef) -> Result<()> {
    if def.function_key != normalize_key(&def.function_key)? {
        return Err(CatalogError::Invalid(
            "function key is not normalized".to_string(),
        ));
    }
    if def.params.len() > MAX_FUNCTION_PARAMS {
        return Err(CatalogError::Invalid(
            "too many function parameters".to_string(),
        ));
    }
    if def.body_source.len() > MAX_FUNCTION_BODY_BYTES {
        return Err(CatalogError::Invalid("function body too large".to_string()));
    }
    let mut seen: Vec<String> = Vec::new();
    for p in &def.params {
        if let Some(name) = &p.name {
            validate_identifier(name)?;
            let lower = name.to_ascii_lowercase();
            if seen.contains(&lower) {
                return Err(CatalogError::Invalid(
                    "duplicate function parameter name".to_string(),
                ));
            }
            seen.push(lower);
        }
        if let Some(t) = &p.ty {
            t.validate()?;
        }
    }
    if let Some(t) = &def.return_type {
        t.validate_return()?;
    }
    match &def.return_shape {
        ReturnShape::Scalar => {}
        ReturnShape::SetOf => {
            // 集合の要素型は列型でなければならない（`trigger` 等は不可）。
            match &def.return_type {
                Some(t) if !t.is_trigger() => {}
                _ => {
                    return Err(CatalogError::Invalid(
                        "set-returning function needs an element type".to_string(),
                    ))
                }
            }
        }
        ReturnShape::Table(cols) => {
            if def.return_type.is_some() {
                return Err(CatalogError::Invalid(
                    "table-returning function cannot have a scalar return type".to_string(),
                ));
            }
            if cols.is_empty() || cols.len() > MAX_FUNCTION_TABLE_COLUMNS {
                return Err(CatalogError::Invalid(
                    "invalid number of function result columns".to_string(),
                ));
            }
            let mut names: Vec<String> = Vec::new();
            for (name, ty) in cols {
                validate_identifier(name)?;
                let lower = name.to_ascii_lowercase();
                if names.contains(&lower) {
                    return Err(CatalogError::Invalid(
                        "duplicate function result column name".to_string(),
                    ));
                }
                names.push(lower);
                if ty.is_trigger() {
                    return Err(CatalogError::Invalid(
                        "invalid function result column type".to_string(),
                    ));
                }
                ty.validate()?;
            }
        }
    }
    for v in [def.attrs.cost, def.attrs.rows].into_iter().flatten() {
        if !v.is_finite() || v <= 0.0 {
            return Err(CatalogError::Invalid(
                "function cost/rows must be positive and finite".to_string(),
            ));
        }
    }
    Ok(())
}

fn push_str(out: &mut Vec<u8>, s: &str) -> Result<()> {
    let len = u32::try_from(s.len())
        .map_err(|_| CatalogError::Invalid("function part too long".to_string()))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn push_type(out: &mut Vec<u8>, ty: &Option<FunctionType>) -> Result<()> {
    match ty {
        None => out.push(0),
        Some(t) => {
            out.push(1);
            push_str(out, &t.tag)?;
            push_str(out, &t.param)?;
        }
    }
    Ok(())
}

fn push_opt_f64(out: &mut Vec<u8>, v: Option<f64>) {
    match v {
        None => out.push(0),
        Some(x) => {
            out.push(1);
            out.extend_from_slice(&x.to_bits().to_le_bytes());
        }
    }
}

/// 定義 blob（v1）を符号化する。形状・上限を検証し、違反は `Invalid`。
/// 配置: 版 / id(u64) / owner(予約) / language / volatility / flags / parallel / cost / rows /
/// 引数 / 戻り型 / 本体。文字列は u32 長 + UTF-8、数値はリトルエンディアン。
/// 計算の版が [`ExprArith::Typed`] の関数は書かずに拒否する（この形式に計算の版の記録は無い。Issue #4647）。
pub(crate) fn encode_function_def(def: &FunctionDef) -> Result<Vec<u8>> {
    if def.id == 0 {
        return Err(CatalogError::Invalid(
            "function id must be >= 1".to_string(),
        ));
    }
    super::require_float_arith(def.arith)?;
    validate_shape(def)?;
    let mut out = Vec::new();
    out.try_reserve_exact(64 + def.body_source.len())
        .map_err(|_| CatalogError::Invalid("function definition too large".to_string()))?;
    let is_set = !matches!(def.return_shape, ReturnShape::Scalar);
    out.push(if is_set {
        FUNCTION_DEF_VERSION_SET
    } else {
        FUNCTION_DEF_VERSION
    });
    out.extend_from_slice(&def.id.to_le_bytes());
    out.push(OWNER_TAG_NONE);
    out.push(def.language.tag());
    out.push(def.attrs.volatility.tag());
    let mut flags = 0u8;
    if def.attrs.strict {
        flags |= FLAG_STRICT;
    }
    if def.attrs.security == Security::Definer {
        flags |= FLAG_SECURITY_DEFINER;
    }
    if def.standard_body {
        flags |= FLAG_SQL_STANDARD_BODY;
    }
    out.push(flags);
    out.push(def.attrs.parallel.tag());
    push_opt_f64(&mut out, def.attrs.cost);
    push_opt_f64(&mut out, def.attrs.rows);
    let n = u32::try_from(def.params.len())
        .map_err(|_| CatalogError::Invalid("too many function parameters".to_string()))?;
    out.extend_from_slice(&n.to_le_bytes());
    for p in &def.params {
        match &p.name {
            None => out.push(0),
            Some(name) => {
                out.push(1);
                push_str(&mut out, name)?;
            }
        }
        push_type(&mut out, &p.ty)?;
    }
    push_type(&mut out, &def.return_type)?;
    push_str(&mut out, &def.body_source)?;
    // v2: 戻り値の形（SETOF は要素型が `return_type` にあるためタグだけ、TABLE は列数と列）。
    match &def.return_shape {
        ReturnShape::Scalar => {}
        ReturnShape::SetOf => out.push(SHAPE_TAG_SETOF),
        ReturnShape::Table(cols) => {
            out.push(SHAPE_TAG_TABLE);
            let n = u32::try_from(cols.len()).map_err(|_| {
                CatalogError::Invalid("too many function result columns".to_string())
            })?;
            out.extend_from_slice(&n.to_le_bytes());
            for (name, ty) in cols {
                push_str(&mut out, name)?;
                push_str(&mut out, &ty.tag)?;
                push_str(&mut out, &ty.param)?;
            }
        }
    }
    Ok(out)
}

/// 定義 blob のカーソル。範囲外・長さ超過・不正 UTF-8 はすべて `CorruptSchema`。
struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.offset.checked_add(n).ok_or_else(corrupt)?;
        let slice = self.bytes.get(self.offset..end).ok_or_else(corrupt)?;
        self.offset = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8> {
        self.take(1)?.first().copied().ok_or_else(corrupt)
    }

    fn bool(&mut self) -> Result<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(corrupt()),
        }
    }

    fn u32(&mut self) -> Result<u32> {
        let raw: [u8; 4] = self.take(4)?.try_into().map_err(|_| corrupt())?;
        Ok(u32::from_le_bytes(raw))
    }

    fn u64(&mut self) -> Result<u64> {
        let raw: [u8; 8] = self.take(8)?.try_into().map_err(|_| corrupt())?;
        Ok(u64::from_le_bytes(raw))
    }

    fn string(&mut self, max: usize) -> Result<String> {
        let len = usize::try_from(self.u32()?).map_err(|_| corrupt())?;
        if len > max {
            return Err(corrupt());
        }
        std::str::from_utf8(self.take(len)?)
            .map(str::to_string)
            .map_err(|_| corrupt())
    }

    fn opt_f64(&mut self) -> Result<Option<f64>> {
        if self.bool()? {
            Ok(Some(f64::from_bits(self.u64()?)))
        } else {
            Ok(None)
        }
    }

    fn opt_type(&mut self) -> Result<Option<FunctionType>> {
        if !self.bool()? {
            return Ok(None);
        }
        Ok(Some(FunctionType {
            tag: self.string(MAX_TYPE_FIELD_BYTES)?,
            param: self.string(MAX_TYPE_FIELD_BYTES)?,
        }))
    }
}

/// 定義 blob を復号する。`function_key`・`arg_signature` は格納キーの成分で、値から再計算した
/// シグネチャとの一致まで検査する（キーと値のずれによる誤解決を防ぐ）。あらゆる不整合は
/// 固定文言の `CorruptSchema`（格納バイト列の断片を含めない）。
pub(crate) fn decode_function_def(
    function_key: &str,
    arg_signature_key: &str,
    bytes: &[u8],
) -> Result<FunctionDef> {
    decode_inner(function_key, arg_signature_key, bytes).map_err(|_| corrupt())
}

fn decode_inner(function_key: &str, arg_signature_key: &str, bytes: &[u8]) -> Result<FunctionDef> {
    let mut r = Reader { bytes, offset: 0 };
    let version = r.u8()?;
    if version != FUNCTION_DEF_VERSION && version != FUNCTION_DEF_VERSION_SET {
        return Err(corrupt());
    }
    let id = r.u64()?;
    if id == 0 || r.u8()? != OWNER_TAG_NONE {
        return Err(corrupt());
    }
    let language = FunctionLanguage::from_tag(r.u8()?)?;
    let volatility = Volatility::from_tag(r.u8()?)?;
    let flags = r.u8()?;
    if flags & !FLAG_MASK != 0 {
        return Err(corrupt());
    }
    let parallel = Parallel::from_tag(r.u8()?)?;
    let cost = r.opt_f64()?;
    let rows = r.opt_f64()?;
    let count = usize::try_from(r.u32()?).map_err(|_| corrupt())?;
    if count > MAX_FUNCTION_PARAMS {
        return Err(corrupt());
    }
    let mut params = Vec::new();
    params.try_reserve_exact(count).map_err(|_| corrupt())?;
    for _ in 0..count {
        let name = if r.bool()? {
            Some(r.string(MAX_NAME_FIELD_BYTES)?)
        } else {
            None
        };
        params.push(FunctionParam {
            name,
            ty: r.opt_type()?,
        });
    }
    let return_type = r.opt_type()?;
    let body_source = r.string(MAX_FUNCTION_BODY_BYTES)?;
    // v2 は戻り値の形が続く（v1 は常に `Scalar`。v2 で `Scalar` に当たる値は書かれないため拒否する）。
    let return_shape = if version == FUNCTION_DEF_VERSION_SET {
        match r.u8()? {
            SHAPE_TAG_SETOF => ReturnShape::SetOf,
            SHAPE_TAG_TABLE => {
                let n = usize::try_from(r.u32()?).map_err(|_| corrupt())?;
                if n == 0 || n > MAX_FUNCTION_TABLE_COLUMNS {
                    return Err(corrupt());
                }
                let mut cols = Vec::new();
                cols.try_reserve_exact(n).map_err(|_| corrupt())?;
                for _ in 0..n {
                    let name = r.string(MAX_NAME_FIELD_BYTES)?;
                    let ty = FunctionType {
                        tag: r.string(MAX_TYPE_FIELD_BYTES)?,
                        param: r.string(MAX_TYPE_FIELD_BYTES)?,
                    };
                    cols.push((name, ty));
                }
                ReturnShape::Table(cols)
            }
            _ => return Err(corrupt()),
        }
    } else {
        ReturnShape::Scalar
    };
    if r.offset != bytes.len() {
        return Err(corrupt());
    }
    let def = FunctionDef {
        id,
        function_key: function_key.to_string(),
        params,
        return_type,
        return_shape,
        language,
        body_source,
        attrs: FunctionAttributes {
            volatility,
            strict: flags & FLAG_STRICT != 0,
            security: if flags & FLAG_SECURITY_DEFINER != 0 {
                Security::Definer
            } else {
                Security::Invoker
            },
            parallel,
            cost,
            rows,
        },
        standard_body: flags & FLAG_SQL_STANDARD_BODY != 0,
        // 計算の版の記録が無い形式（未知のフラグは上で拒否済み）。
        arith: ExprArith::Float,
    };
    validate_shape(&def)?;
    if arg_signature(&def.params)? != arg_signature_key {
        return Err(corrupt());
    }
    Ok(def)
}

/// `scope`（本 Issue では `tenant_id`）の形状検査。空・長さ超過は拒否する。
fn validate_scope(scope: &str) -> Result<()> {
    if scope.is_empty() || scope.len() > usize::from(MAX_TENANT_ID_LEN) {
        return Err(CatalogError::Invalid("invalid function scope".to_string()));
    }
    Ok(())
}

/// 1 件を引く（表が無ければ `None`。`key` は正規化済み）。
pub(crate) fn get_function_in_txn<R: ReadSource>(
    src: &R,
    scope: &str,
    function_key: &str,
    signature: &str,
) -> Result<Option<FunctionDef>> {
    let table = match src.open_table(FUNCTIONS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let found = table.get((scope, function_key, signature))?;
    match found {
        Some(v) => decode_function_def(function_key, signature, v.value()).map(Some),
        None => Ok(None),
    }
}

/// 関数名（と任意の引数型の並び）から内部 ID を引く（`GRANT`／`REVOKE ... ON FUNCTION` の解決。Issue #2235）。
/// 型の並びは `DROP FUNCTION` と同じ規則で照合する（個数が違えば不一致、型注釈なしの引数は任意の型に一致、
/// 型注釈ありは同一性トークンで比べる）。0 件・不一致は `None`（他テナントの関数も構造上引けないので同じ
/// `None`。存在オラクルにならない）。同名の多重定義は作成時に拒否されるため通常 1 件だけ。
pub(crate) fn resolve_function_id_in_txn<R: ReadSource>(
    src: &R,
    scope: &str,
    function_key: &str,
    arg_types: Option<&[ColumnType]>,
) -> Result<Option<u64>> {
    validate_scope(scope)?;
    let key = normalize_key(function_key)?;
    let found = list_in_txn(src, scope, Some(&key))?;
    let [def] = found.as_slice() else {
        return Ok(None);
    };
    if let Some(types) = arg_types {
        if def.params.len() != types.len() {
            return Ok(None);
        }
        for (stored, want) in def.params.iter().zip(types) {
            let Some(stored_ty) = &stored.ty else {
                continue;
            };
            let want_ty = FunctionType::from_column_type(want)?;
            if stored_ty.identity_token() != want_ty.identity_token() {
                return Ok(None);
            }
        }
    }
    Ok(Some(def.id))
}

/// `scope` の全関数の `(function_key, 内部 ID)` を返す（関数 EXECUTE の拒否集合の構築。件数は
/// [`MAX_FUNCTIONS`] で有界）。
pub(crate) fn function_ids_in_txn<R: ReadSource>(
    src: &R,
    scope: &str,
) -> Result<Vec<(String, u64)>> {
    validate_scope(scope)?;
    Ok(list_in_txn(src, scope, None)?
        .into_iter()
        .map(|d| (d.function_key, d.id))
        .collect())
}

/// `scope` の定義を `(function_key, arg_signature)` の昇順で列挙する。`only_key` を指定すると
/// その名前の多重定義だけを返す。件数が [`MAX_FUNCTIONS`] を超えたら `CorruptSchema`
/// （破損時の無制限確保の防止）。
/// 共有 write txn から `scope` の同名の多重定義を返す（同じ txn 内の未 commit の定義を含む。
/// 標準形の関数本体の依存収集が、同一メッセージ内の先行 `CREATE FUNCTION` を見るために使う）。
pub(crate) fn list_overloads_in_txn(
    w: &redb::WriteTransaction,
    scope: &str,
    function_key: &str,
) -> Result<Vec<FunctionDef>> {
    validate_scope(scope)?;
    let key = normalize_key(function_key)?;
    list_in_txn(w, scope, Some(&key))
}

/// 読み取り元（確定済みスナップショットなど）から `scope` の全定義を `(関数名, シグネチャ)` の昇順で返す
/// （論理ダンプの書き出し専用。RECOVER-16。他テナントの定義は構造上引けない）。
pub(crate) fn list_functions_in_source<R: ReadSource>(
    src: &R,
    scope: &str,
) -> Result<Vec<FunctionDef>> {
    validate_scope(scope)?;
    list_in_txn(src, scope, None)
}

fn list_in_txn<R: ReadSource>(
    src: &R,
    scope: &str,
    only_key: Option<&str>,
) -> Result<Vec<FunctionDef>> {
    let table = match src.open_table(FUNCTIONS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let start = only_key.unwrap_or("");
    let mut out = Vec::new();
    for entry in table.range((scope, start, "")..)? {
        let (k, v) = entry?;
        let (s, key, sig) = k.value();
        if s != scope || only_key.is_some_and(|want| want != key) {
            break;
        }
        if out.len() >= MAX_FUNCTIONS {
            return Err(corrupt());
        }
        out.push(decode_function_def(key, sig, v.value())?);
    }
    Ok(out)
}

/// `scope` の定義数を `limit` + 1 件で打ち切って数える。
fn count_functions_capped<R: ReadSource>(src: &R, scope: &str, limit: usize) -> Result<usize> {
    let table = match src.open_table(FUNCTIONS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    let mut count = 0usize;
    for entry in table.range((scope, "", "")..)? {
        let (k, _) = entry?;
        if k.value().0 != scope {
            break;
        }
        count += 1;
        if count > limit {
            break;
        }
    }
    Ok(count)
}

/// 内部 ID を 1 つ払い出す（1 始まり・`checked_add`・再利用しない）。
fn allocate_function_id_in_txn(write_txn: &redb::WriteTransaction) -> Result<u64> {
    let mut counter = write_txn.open_table_logged(FUNCTION_ID_COUNTER_TABLE)?;
    let current = counter
        .get(FUNCTION_ID_COUNTER_KEY)?
        .map(|v| v.value())
        .unwrap_or(1);
    let next = current
        .checked_add(1)
        .ok_or(CatalogError::TableGenerationCounterOverflow)?;
    counter.insert(FUNCTION_ID_COUNTER_KEY, next)?;
    Ok(current)
}

/// 定義の書き込みを集約する単一の挿入点（後続 Issue が世代カウンタ更新などを足す場所）。
fn insert_function_in_txn(
    write_txn: &redb::WriteTransaction,
    scope: &str,
    def: &FunctionDef,
    signature: &str,
) -> Result<()> {
    let blob = encode_function_def(def)?;
    let mut table = write_txn.open_table_logged(FUNCTIONS_TABLE)?;
    table.insert(
        (scope, def.function_key.as_str(), signature),
        blob.as_slice(),
    )?;
    Ok(())
}

/// 定義の削除を集約する単一の点。存在した場合に `true`（表が無ければ作らず `false`）。
fn remove_function_in_txn(
    write_txn: &redb::WriteTransaction,
    scope: &str,
    function_key: &str,
    signature: &str,
) -> Result<bool> {
    let Some(existing) = get_function_in_txn(write_txn, scope, function_key, signature)? else {
        return Ok(false);
    };
    // 所有者行（Issue #2236）。関数 ID は再利用されないが、残すと `DROP ROLE` が `2BP01` で永久に拒否される。
    super::privilege::owner::remove_owner_in_txn(
        write_txn,
        scope,
        &super::privilege::PrivilegeObject::Function(existing.id),
    )?;
    // 関数の ACL 行と「実体化済み」の印も同じ txn で消す（Issue #2235。残った行は `DROP ROLE` の依存検査を
    // 永久に拒否し、テナントあたりの件数上限を消費する。`CREATE OR REPLACE` は削除せず ID を保つ）。
    super::privilege::remove_function_acl_in_txn(write_txn, scope, existing.id)?;
    // 標準形の依存辺も同じ txn で掃除する（唯一の削除経路。`DROP SCHEMA ... CASCADE` の
    // `remove_functions_with_prefix_in_txn` もここを通る。Issue #2219）。
    super::function_dependency::remove_for_function_in_txn(
        write_txn,
        scope,
        function_key,
        signature,
    )?;
    let mut table = write_txn.open_table_logged(FUNCTIONS_TABLE)?;
    let removed = table.remove((scope, function_key, signature))?.is_some();
    drop(table);
    if removed {
        super::oid_ddl::forget_tenant_object_in_txn(
            write_txn,
            scope,
            super::oid_ledger::OidObjectKind::Function,
            &super::oid_ddl::function_ledger_key(function_key)?,
        )?;
    }
    Ok(removed)
}

/// `scope` の関数 `function_key` を参照する標準形の関数があれば `DependentObjectsStillExist`（`2BP01`）。
/// `CASCADE` でも同じ（連鎖削除は未対応。依存元を黙って消さず fail-closed。Issue #2219 の既知の差）。
/// 文言は削除対象の関数キーだけで、依存元の関数名を含めない。
fn reject_dependent_functions<R: ReadSource>(
    src: &R,
    scope: &str,
    function_key: &str,
) -> Result<()> {
    if super::function_dependency::function_has_dependents_in_txn(src, scope, function_key)? {
        return Err(CatalogError::DependentObjectsStillExist(
            function_key.to_string(),
        ));
    }
    Ok(())
}

/// 作成・置換が記録する依存辺を、同じ write txn で検証する（Issue #2219）。各参照先の現存（定義時の
/// 解決と commit の間の競合を拒否する）、自己参照、関数間の循環を検査し、問題があれば `Invalid` を返す
/// （txn は呼び出し側が破棄する）。文言は固定で、参照先の名前を含めない。
fn verify_dependencies_in_txn(
    write_txn: &redb::WriteTransaction,
    scope: &str,
    own_key: &str,
    deps: &[super::function_dependency::FunctionDependency],
) -> Result<()> {
    use super::function_dependency as dep;
    for d in deps {
        if d.kind == dep::DependencyKind::Function && d.key.eq_ignore_ascii_case(own_key) {
            return Err(CatalogError::Invalid(
                FUNCTION_RECURSIVE_MESSAGE.to_string(),
            ));
        }
        if !dep::dependee_exists_in_txn(write_txn, scope, d)? {
            return Err(CatalogError::Invalid(
                dep::FUNCTION_DEPENDEE_MISSING_MESSAGE.to_string(),
            ));
        }
    }
    if dep::function_edges_reach_in_txn(write_txn, scope, deps, own_key)? {
        return Err(CatalogError::Invalid(
            FUNCTION_RECURSIVE_MESSAGE.to_string(),
        ));
    }
    Ok(())
}

/// `scope` の関数 `function_key` に依存する TRIGGER の扱い。`cascade` が偽なら TRIGGER があれば
/// `DependentObjectsStillExist`（`2BP01`）、真なら同じ write txn で連鎖削除する（TABLE-45・Issue #1722、
/// SQL-66 (3)・Issue #1917）。`DROP FUNCTION` の削除と同じ write txn で判定する。
/// 文言は固定の関数キーのみで、トリガ名・対象表・他テナントの情報を含めない。
fn resolve_dependent_triggers(
    stage: &CatalogStage<'_>,
    scope: &str,
    function_key: &str,
    cascade: bool,
) -> Result<()> {
    if cascade {
        return super::trigger::remove_triggers_referencing_function_in_txn(
            stage.writer()?,
            scope,
            function_key,
        );
    }
    if super::trigger::triggers_referencing_function_in_txn(stage, scope, function_key)? {
        return Err(CatalogError::DependentObjectsStillExist(
            function_key.to_string(),
        ));
    }
    Ok(())
}

/// SCHEMA 接頭辞（`#<id>.`）配下に `scope` の関数が 1 件でもあるか（`DROP SCHEMA ... RESTRICT` の
/// 空判定用。表が無ければ `false`）。
pub(crate) fn functions_in_schema_exist_in_txn<R: ReadSource>(
    src: &R,
    scope: &str,
    prefix: &str,
) -> Result<bool> {
    let table = match src.open_table(FUNCTIONS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    // 範囲の先頭 1 件だけを見る（scope が変わる・接頭辞が外れた時点で配下に無い）。
    let first = table.range((scope, prefix, "")..)?.next().transpose()?;
    Ok(first.is_some_and(|(k, _)| {
        let (s, key, _) = k.value();
        s == scope && key.starts_with(prefix)
    }))
}

/// SCHEMA 接頭辞配下の `scope` の関数をすべて削除する（`DROP SCHEMA ... CASCADE` 用。削除は単一の
/// [`remove_function_in_txn`] を経由する）。件数は [`MAX_FUNCTIONS`] で打ち切り、超えたら `CorruptSchema`。
#[cfg(test)]
pub(crate) fn remove_functions_with_prefix_in_txn(
    write_txn: &redb::WriteTransaction,
    scope: &str,
    prefix: &str,
) -> Result<()> {
    remove_functions_with_prefix_with(write_txn, scope, prefix, false)
}

/// [`remove_functions_with_prefix_in_txn`] の本体。`interruptible` が真なら、範囲の走査と関数ごとの削除で
/// 間引き付きの確認点（`schema_function_scan`・`schema_function_remove`）が文の期限・切断検出を確認し、中断なら
/// commit 前の `CatalogError::Interrupted` を返す（Issue #3707。共有 write txn の `DROP SCHEMA ... CASCADE` が使う）。
pub(crate) fn remove_functions_with_prefix_with(
    write_txn: &redb::WriteTransaction,
    scope: &str,
    prefix: &str,
    interruptible: bool,
) -> Result<()> {
    let mut targets: Vec<(String, String)> = Vec::new();
    {
        let table = match write_txn.open_table_logged(FUNCTIONS_TABLE) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        for entry in table.range((scope, prefix, "")..)? {
            if interruptible {
                crate::interrupt::check_reason_at("schema_function_scan")
                    .map_err(CatalogError::Interrupted)?;
            }
            let (k, _) = entry?;
            let (s, key, sig) = k.value();
            if s != scope || !key.starts_with(prefix) {
                break;
            }
            if targets.len() >= MAX_FUNCTIONS {
                return Err(corrupt());
            }
            targets.push((key.to_string(), sig.to_string()));
        }
    }
    for (key, sig) in targets {
        if interruptible {
            crate::interrupt::check_reason_at("schema_function_remove")
                .map_err(CatalogError::Interrupted)?;
        }
        remove_function_in_txn(write_txn, scope, &key, &sig)?;
    }
    Ok(())
}

/// [`Storage::replace_function`] の結果（新規作成か置換か）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplaceOutcome {
    /// 同名の定義が無く、新規に作った。
    Created,
    /// 既存の定義（同じ内部 ID）の中身を置き換えた。
    Replaced,
}

/// `CREATE FUNCTION` の本体を、呼び出し元が持つ write txn の中で行う（begin・commit・世代の bump を
/// 含まない）。単独実行は [`Storage::create_function_with_deps`]、複数文メッセージの暗黙トランザクションは
/// 共有 write txn を渡して使う（Issue #2882。世代は呼び出し元が commit 成功後に進める）。
pub(crate) fn create_function_in_txn(
    write_txn: &redb::WriteTransaction,
    scope: &str,
    def: &FunctionDef,
    max_functions: usize,
    deps: &[super::function_dependency::FunctionDependency],
) -> Result<u64> {
    validate_scope(scope)?;
    // 設定値でハード上限（読み取り側の上限でもある）を超えさせない（fail-closed）。
    let max_functions = max_functions.min(MAX_FUNCTIONS);
    let mut stored = def.clone();
    stored.function_key = normalize_key(&def.function_key)?;
    stored.id = 1;
    // 形状・上限の検証。
    encode_function_def(&stored)?;
    let signature = arg_signature(&stored.params)?;
    // SCHEMA 配下形のキーは、挿入と同じ write txn で当該テナントの SCHEMA の現存を確認する
    // （名前解決後の `DROP SCHEMA` との競合で孤児定義を作らない。Issue #1920）。
    super::namespace::ensure_tenant_key_schema_alive_in_txn(
        write_txn,
        scope,
        &stored.function_key,
    )?;
    // 同じ名前の定義が 1 件でもあれば、シグネチャが違っても既存扱いにする（`UdfRegistry` は
    // 名前単位で多重定義を持てず、書けても読めない永続状態を作らないため。設計記録 §書き込み経路）。
    if !list_in_txn(write_txn, scope, Some(&stored.function_key))?.is_empty() {
        return Err(CatalogError::Invalid(
            FUNCTION_ALREADY_EXISTS_MESSAGE.to_string(),
        ));
    }
    if count_functions_capped(write_txn, scope, max_functions)? >= max_functions {
        return Err(CatalogError::ViewLimitExceeded(
            "too many functions".to_string(),
        ));
    }
    verify_dependencies_in_txn(write_txn, scope, &stored.function_key, deps)?;
    stored.id = allocate_function_id_in_txn(write_txn)?;
    insert_function_in_txn(write_txn, scope, &stored, &signature)?;
    super::oid_ddl::register_tenant_object_in_txn(
        write_txn,
        scope,
        super::oid_ledger::OidObjectKind::Function,
        &super::oid_ddl::function_ledger_key(&stored.function_key)?,
    )?;
    // 予約された作成者を所有者として同じ txn に書く（Issue #2236。別 txn だと DROP・同名再作成と競合する）。
    super::privilege::owner::apply_pending_function_owner_in_txn(
        write_txn,
        scope,
        &stored.function_key,
        stored.id,
    )?;
    super::function_dependency::replace_edges_in_txn(
        write_txn,
        scope,
        &stored.function_key,
        &signature,
        deps,
    )?;
    Ok(stored.id)
}

/// `CREATE OR REPLACE FUNCTION` の本体を、呼び出し元が持つ write txn の中で行う（begin・commit・世代の
/// bump を含まない）。単独実行は [`Storage::replace_function_with_limit`]、複数文メッセージの暗黙
/// トランザクションは共有 write txn を渡して使う（Issue #2882。世代は呼び出し元が commit 成功後に進める）。
pub(crate) fn replace_function_in_txn(
    write_txn: &redb::WriteTransaction,
    scope: &str,
    def: &FunctionDef,
    max_functions: usize,
    check: &dyn Fn(&[FunctionDef]) -> Result<()>,
    deps: &[super::function_dependency::FunctionDependency],
) -> Result<ReplaceOutcome> {
    validate_scope(scope)?;
    // 設定値でハード上限を超えさせない（fail-closed。Issue #1922）。
    let max_functions = max_functions.min(MAX_FUNCTIONS);
    let mut stored = def.clone();
    stored.function_key = normalize_key(&def.function_key)?;
    stored.id = 1;
    encode_function_def(&stored)?;
    let signature = arg_signature(&stored.params)?;
    super::namespace::ensure_tenant_key_schema_alive_in_txn(
        write_txn,
        scope,
        &stored.function_key,
    )?;
    let existing = list_in_txn(write_txn, scope, Some(&stored.function_key))?;
    let outcome = match existing.as_slice() {
        [] => {
            if count_functions_capped(write_txn, scope, max_functions)? >= max_functions {
                return Err(CatalogError::ViewLimitExceeded(
                    "too many functions".to_string(),
                ));
            }
            stored.id = allocate_function_id_in_txn(write_txn)?;
            ReplaceOutcome::Created
        }
        [old] if arg_signature(&old.params)? == signature => {
            let same_names = old.params.len() == stored.params.len()
                && old
                    .params
                    .iter()
                    .zip(&stored.params)
                    .all(|(a, b)| a.name == b.name);
            if !same_names {
                return Err(CatalogError::Invalid(
                    FUNCTION_CANNOT_CHANGE_PARAM_NAME_MESSAGE.to_string(),
                ));
            }
            if old.return_type != stored.return_type || old.return_shape != stored.return_shape {
                return Err(CatalogError::Invalid(
                    FUNCTION_CANNOT_CHANGE_RETURN_TYPE_MESSAGE.to_string(),
                ));
            }
            stored.id = old.id;
            ReplaceOutcome::Replaced
        }
        _ => {
            return Err(CatalogError::Invalid(
                FUNCTION_ALREADY_EXISTS_MESSAGE.to_string(),
            ));
        }
    };
    // 最新カタログ（この txn が見ている全定義）に対する検査。失敗なら commit せず破棄する。
    let latest = list_in_txn(write_txn, scope, None)?;
    check(&latest)?;
    verify_dependencies_in_txn(write_txn, scope, &stored.function_key, deps)?;
    insert_function_in_txn(write_txn, scope, &stored, &signature)?;
    // 新規に作った（既存定義なし）ときだけ、予約された作成者を所有者として同じ txn に書く
    // （置換は既存の所有者を変えない。Issue #2236）。
    if outcome == ReplaceOutcome::Created {
        super::oid_ddl::register_tenant_object_in_txn(
            write_txn,
            scope,
            super::oid_ledger::OidObjectKind::Function,
            &super::oid_ddl::function_ledger_key(&stored.function_key)?,
        )?;
        super::privilege::owner::apply_pending_function_owner_in_txn(
            write_txn,
            scope,
            &stored.function_key,
            stored.id,
        )?;
    }
    super::function_dependency::replace_edges_in_txn(
        write_txn,
        scope,
        &stored.function_key,
        &signature,
        deps,
    )?;
    Ok(outcome)
}

impl Storage {
    /// `CREATE OR REPLACE FUNCTION` の永続化（SQL-66 (2)・Issue #1917）。単一 write txn・1 回の
    /// commit で、同名の定義を数える。0 件なら [`Self::create_function`] と同じ経路で作る。1 件で引数
    /// シグネチャが一致すれば、**内部 ID を保ったまま**本体を置き換える（引数名・戻り値の型の変更は
    /// `Invalid`〔`42P13` へ写す固定文言〕）。シグネチャ不一致・2 件以上は `FUNCTION_ALREADY_EXISTS_MESSAGE`
    /// （多重定義は未対応のため `42723`）。`def.id` は無視される。
    #[cfg(test)]
    pub(crate) fn replace_function(
        &self,
        scope: &str,
        def: &FunctionDef,
    ) -> Result<ReplaceOutcome> {
        self.replace_function_checked(scope, def, MAX_FUNCTIONS, &|_| Ok(()))
    }

    /// [`Self::replace_function`] に、write txn 内で最新カタログ（`scope` の全定義）に対して走る
    /// 検査 `check` を足したもの。redb の write txn は直列化されるため、検査から commit までが
    /// 同じ排他区間になり、並行置換で循環が残らない（`sql::udf_ddl` の循環検査が使う）。
    pub(crate) fn replace_function_checked(
        &self,
        scope: &str,
        def: &FunctionDef,
        max_functions: usize,
        check: &dyn Fn(&[FunctionDef]) -> Result<()>,
    ) -> Result<ReplaceOutcome> {
        self.replace_function_with_deps(scope, def, max_functions, check, &[])
    }

    /// [`Self::replace_function_checked`] に、標準形の依存辺 `deps`（Issue #2219）を足したもの。同じ
    /// write txn で参照先の現存・循環を検証し、旧い辺を消して新しい辺を記録する（標準形でない定義への
    /// 置換は `deps` が空で、旧い辺だけが消える）。
    pub(crate) fn replace_function_with_deps(
        &self,
        scope: &str,
        def: &FunctionDef,
        max_functions: usize,
        check: &dyn Fn(&[FunctionDef]) -> Result<()>,
        deps: &[super::function_dependency::FunctionDependency],
    ) -> Result<ReplaceOutcome> {
        // 設定値でハード上限を超えさせない（fail-closed。Issue #1922）。
        self.replace_function_with_limit(scope, def, max_functions.min(MAX_FUNCTIONS), check, deps)
    }

    /// [`Self::replace_function`] の本体（件数上限を引数にしてテストで小さい値を注入する）。
    /// 自前の write txn を開いて [`replace_function_in_txn`] を呼び、commit 成功後にだけ世代を進める。
    fn replace_function_with_limit(
        &self,
        scope: &str,
        def: &FunctionDef,
        max_functions: usize,
        check: &dyn Fn(&[FunctionDef]) -> Result<()>,
        deps: &[super::function_dependency::FunctionDependency],
    ) -> Result<ReplaceOutcome> {
        validate_scope(scope)?;
        let write_txn = self
            .begin_write_txn_for(WriterUse::Statement)
            .map_err(super::convert_storage_error)?;
        let outcome = replace_function_in_txn(&write_txn, scope, def, max_functions, check, deps)?;
        crate::recovery::commit_boundary::commit(write_txn)
            .map_err(super::convert_storage_error)?;
        // commit 成功後にだけ世代を進める（他セッションの refresh が置換後の本体を読み直す）。
        self.bump_function_generation(scope);
        Ok(outcome)
    }

    /// `scope` に関数定義を作り、払い出した内部 ID を返す。判定順は形状検証 → 同一
    /// `(関数名, 引数シグネチャ)` の既存（`Invalid`。SQLSTATE への写像は #1920 が決める）→ 件数
    /// 上限（`ViewLimitExceeded`）→ ID 払い出しと保存を同一 write txn・1 回の commit で行う。
    /// `def.id` は無視される。本番経路は件数上限を起動時設定で渡す
    /// [`Self::create_function_with_limit`] を呼ぶ（Issue #1922。本関数は既定上限のテスト用ラッパー）。
    #[cfg(test)]
    pub(crate) fn create_function(&self, scope: &str, def: &FunctionDef) -> Result<u64> {
        self.create_function_with_limit(scope, def, MAX_FUNCTIONS)
    }

    /// [`Self::create_function`] の本体（件数上限を引数にしてテストで小さい値を注入する）。
    pub(crate) fn create_function_with_limit(
        &self,
        scope: &str,
        def: &FunctionDef,
        max_functions: usize,
    ) -> Result<u64> {
        self.create_function_with_deps(scope, def, max_functions, &[])
    }

    /// [`Self::create_function_with_limit`] に、標準形の依存辺 `deps`（Issue #2219）を足したもの。
    /// 参照先の現存・循環の検証と辺の記録は、定義の挿入と同じ write txn・1 回の commit で行う。
    pub(crate) fn create_function_with_deps(
        &self,
        scope: &str,
        def: &FunctionDef,
        max_functions: usize,
        deps: &[super::function_dependency::FunctionDependency],
    ) -> Result<u64> {
        validate_scope(scope)?;
        let write_txn = self
            .begin_write_txn_for(WriterUse::Statement)
            .map_err(super::convert_storage_error)?;
        let id = create_function_in_txn(&write_txn, scope, def, max_functions, deps)?;
        crate::recovery::commit_boundary::commit(write_txn)
            .map_err(super::convert_storage_error)?;
        // commit 成功後にだけ世代を進める（他セッションの refresh が検知する。SQL-66・#1921）。
        self.bump_function_generation(scope);
        Ok(id)
    }

    /// 本体検証より前に行う、カタログ側の重複・件数の先行判定（読み取り専用。Issue #1922）。
    /// `sql::udf_ddl` の `CREATE [OR REPLACE] FUNCTION` が、設計文書の判定順（重複 → 件数 → 引数数 →
    /// 本体）に合わせて呼ぶ。`replace` が偽で同名の定義があれば重複（`Invalid`＝`42723`）、同名が無い
    /// ときだけ件数（設定上限をハード上限で飽和。`ViewLimitExceeded`＝`54000`）を見る。`replace` が真で
    /// 同名が既にあれば置換は件数を増やさないので何も検査しない。権威ある判定は write txn 内の再検査
    /// （[`Self::create_function_with_limit`]・[`Self::replace_function_checked`]）が担い、本関数は
    /// 並行する書き込みに対する排他を持たない早期拒否でしかない。
    pub(crate) fn precheck_function_capacity(
        &self,
        scope: &str,
        function_key: &str,
        max_functions: usize,
        replace: bool,
    ) -> Result<()> {
        validate_scope(scope)?;
        let key = normalize_key(function_key)?;
        let max_functions = max_functions.min(MAX_FUNCTIONS);
        let rt = self.db().begin_read()?;
        if !list_in_txn(&rt, scope, Some(&key))?.is_empty() {
            if replace {
                return Ok(());
            }
            return Err(CatalogError::Invalid(
                FUNCTION_ALREADY_EXISTS_MESSAGE.to_string(),
            ));
        }
        if count_functions_capped(&rt, scope, max_functions)? >= max_functions {
            return Err(CatalogError::ViewLimitExceeded(
                "too many functions".to_string(),
            ));
        }
        Ok(())
    }

    /// `(scope, 関数名, 引数シグネチャ)` の定義を 1 件引く（読み取り専用）。他スコープの定義は
    /// 構造上引けず、不在と同じ `None` になる。
    #[allow(dead_code)] // #1921（セッション開始時のロード）が結線するまではテストからのみ呼ばれる。
    pub(crate) fn get_function(
        &self,
        scope: &str,
        function_key: &str,
        signature: &str,
    ) -> Result<Option<FunctionDef>> {
        validate_scope(scope)?;
        let key = normalize_key(function_key)?;
        let rt = self.db().begin_read()?;
        get_function_in_txn(&rt, scope, &key, signature)
    }

    /// `scope` の全定義を `(関数名, シグネチャ)` の昇順で返す（読み取り専用。#1921 のロード用）。
    pub(crate) fn list_functions(&self, scope: &str) -> Result<Vec<FunctionDef>> {
        validate_scope(scope)?;
        let rt = self.db().begin_read()?;
        list_in_txn(&rt, scope, None)
    }

    /// `scope` の同名の多重定義を返す（読み取り専用。`sql::index_udf` が式索引の判定に使う）。
    pub(crate) fn list_overloads(
        &self,
        scope: &str,
        function_key: &str,
    ) -> Result<Vec<FunctionDef>> {
        validate_scope(scope)?;
        let key = normalize_key(function_key)?;
        let rt = self.db().begin_read()?;
        list_in_txn(&rt, scope, Some(&key))
    }

    /// 定義を削除する。存在して削除した場合に `true`。ID カウンタは巻き戻さない。
    #[cfg(test)]
    pub(crate) fn drop_function(
        &self,
        scope: &str,
        function_key: &str,
        signature: &str,
    ) -> Result<bool> {
        validate_scope(scope)?;
        let key = normalize_key(function_key)?;
        let write_txn = self
            .begin_write_txn()
            .map_err(super::convert_storage_error)?;
        if !remove_function_in_txn(&write_txn, scope, &key, signature)? {
            return Ok(false);
        }
        crate::recovery::commit_boundary::commit(write_txn)
            .map_err(super::convert_storage_error)?;
        // commit 成功後にだけ世代を進める（他セッションの refresh が検知する。SQL-66・#1921）。
        self.bump_function_generation(scope);
        Ok(true)
    }

    /// 同名の定義がちょうど 1 件で `matcher` が真のとき、同一 write txn で削除して `true`。
    /// 0 件・2 件以上・不一致は `false`（型付き `DROP FUNCTION` 用。列挙・照合・削除を原子的にする）。
    /// 依存トリガは `cascade` が偽なら `2BP01`、真なら同じ txn で連鎖削除する（Issue #1917）。
    #[cfg(test)]
    pub(crate) fn drop_function_matching(
        &self,
        scope: &str,
        function_key: &str,
        cascade: bool,
        matcher: impl Fn(&FunctionDef) -> Result<bool>,
    ) -> Result<bool> {
        self.drop_function_matching_gated(scope, function_key, cascade, OwnerGate::Skip, matcher)
    }

    /// [`Self::drop_function_matching`] に所有者検査（Issue #2236）を足したもの。照合に成功した定義に対し、
    /// 依存の判定・削除より前に同じ write txn で検査する（所有者でなければ `NotObjectOwner`）。
    #[cfg(test)]
    pub(crate) fn drop_function_matching_gated(
        &self,
        scope: &str,
        function_key: &str,
        cascade: bool,
        gate: OwnerGate,
        matcher: impl Fn(&FunctionDef) -> Result<bool>,
    ) -> Result<bool> {
        let removed = self.drop_function_matching_gated_in(
            CatalogTarget::Own,
            scope,
            function_key,
            cascade,
            gate,
            matcher,
        )?;
        if removed {
            // commit 成功後にだけ世代を進める（他セッションの refresh が検知する。SQL-66・#1921）。
            self.bump_function_generation(scope);
        }
        Ok(removed)
    }

    /// [`Self::drop_function_matching_gated`] の実行先を選べる版（[`CatalogTarget`]）。明示 Tx の共有
    /// write txn では commit しない。占有の前の事前判定にも同じ本体を使う（Issue #4675）。関数の世代は
    /// 進めない（呼び出し元が commit 成功後にだけ進める。SQL-80・Issue #3316。`SessionTransaction::mark_function_written`）。
    pub(crate) fn drop_function_matching_gated_in(
        &self,
        target: CatalogTarget<'_>,
        scope: &str,
        function_key: &str,
        cascade: bool,
        gate: OwnerGate,
        matcher: impl Fn(&FunctionDef) -> Result<bool>,
    ) -> Result<bool> {
        validate_scope(scope)?;
        let key = normalize_key(function_key)?;
        self.run_catalog_stage(target, |stage| {
            let found = list_in_txn(stage, scope, Some(&key))?;
            let [def] = found.as_slice() else {
                return Ok((false, false));
            };
            if !matcher(def)? {
                return Ok((false, false));
            }
            gate.check(stage, scope, &PrivilegeObject::Function(def.id))?;
            let sig = arg_signature(&def.params)?;
            resolve_dependent_triggers(stage, scope, &key, cascade)?;
            reject_dependent_functions(stage, scope, &key)?;
            if !remove_function_in_txn(stage.writer()?, scope, &key, &sig)? {
                return Ok((false, false));
            }
            Ok((true, true))
        })
    }

    /// 名前（引数の型の並びを省略した形）で定義を削除し、削除した定義のシグネチャを返す。0 件は
    /// `Ok(None)`、2 件以上は `Invalid(FUNCTION_AMBIGUOUS_MESSAGE)`（作成時に同名の多重定義を拒否して
    /// いるため通常は起きない防御）。列挙と削除は同一 write txn・1 回の commit で行う。
    #[cfg(test)]
    pub(crate) fn drop_function_by_name(
        &self,
        scope: &str,
        function_key: &str,
        cascade: bool,
    ) -> Result<Option<String>> {
        self.drop_function_by_name_gated(scope, function_key, cascade, OwnerGate::Skip)
    }

    /// [`Self::drop_function_by_name`] に所有者検査（Issue #2236）を足したもの（検査は同名の解決の直後）。
    #[cfg(test)]
    pub(crate) fn drop_function_by_name_gated(
        &self,
        scope: &str,
        function_key: &str,
        cascade: bool,
        gate: OwnerGate,
    ) -> Result<Option<String>> {
        let sig = self.drop_function_by_name_gated_in(
            CatalogTarget::Own,
            scope,
            function_key,
            cascade,
            gate,
        )?;
        if sig.is_some() {
            // commit 成功後にだけ世代を進める（他セッションの refresh が検知する。SQL-66・#1921）。
            self.bump_function_generation(scope);
        }
        Ok(sig)
    }

    /// [`Self::drop_function_by_name_gated`] の書き込み先を選べる版（`target` と世代の扱いは
    /// [`Self::drop_function_matching_gated_in`] と同じ）。
    pub(crate) fn drop_function_by_name_gated_in(
        &self,
        target: CatalogTarget<'_>,
        scope: &str,
        function_key: &str,
        cascade: bool,
        gate: OwnerGate,
    ) -> Result<Option<String>> {
        validate_scope(scope)?;
        let key = normalize_key(function_key)?;
        self.run_catalog_stage(target, |stage| {
            let found = list_in_txn(stage, scope, Some(&key))?;
            let sig = match found.as_slice() {
                [] => return Ok((None, false)),
                [one] => {
                    gate.check(stage, scope, &PrivilegeObject::Function(one.id))?;
                    arg_signature(&one.params)?
                }
                _ => {
                    return Err(CatalogError::Invalid(
                        FUNCTION_AMBIGUOUS_MESSAGE.to_string(),
                    ));
                }
            };
            resolve_dependent_triggers(stage, scope, &key, cascade)?;
            reject_dependent_functions(stage, scope, &key)?;
            if !remove_function_in_txn(stage.writer()?, scope, &key, &sig)? {
                return Ok((None, false));
            }
            Ok((Some(sig), true))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ArrayElemType, ArrayType, ColumnDef, TableSchema};

    fn tmp_path(label: &str) -> (std::path::PathBuf, crate::test_util::temp_db::CleanupGuard) {
        let path = crate::test_util::temp_db::unique_db_path(label);
        let guard = crate::test_util::temp_db::CleanupGuard(path.clone());
        (path, guard)
    }

    fn tmp_storage(label: &str) -> (Storage, crate::test_util::temp_db::CleanupGuard) {
        let (path, guard) = tmp_path(label);
        (Storage::open(&path).expect("open storage"), guard)
    }

    fn ty(t: &ColumnType) -> Option<FunctionType> {
        Some(FunctionType::from_column_type(t).expect("type"))
    }

    fn param(name: Option<&str>, t: Option<FunctionType>) -> FunctionParam {
        FunctionParam {
            name: name.map(str::to_string),
            ty: t,
        }
    }

    fn def(key: &str, params: Vec<FunctionParam>) -> FunctionDef {
        FunctionDef {
            id: 1,
            function_key: key.to_string(),
            params,
            return_type: ty(&ColumnType::Integer),
            return_shape: ReturnShape::Scalar,
            language: FunctionLanguage::Sql,
            body_source: "SELECT 1".to_string(),
            attrs: FunctionAttributes::default(),
            standard_body: false,
            arith: ExprArith::Float,
        }
    }

    /// Issue #2882: 共有 write txn への `_in_txn` 書き込みは、txn を破棄（abort）するとカタログに残らず、
    /// 世代も進まない。commit した場合も、世代の bump は呼び出し元の責務なので `_in_txn` 自体は進めない。
    #[test]
    fn in_txn_create_is_rolled_back_by_abort_and_never_bumps_generation() {
        let (storage, _g) = tmp_storage("fn-in-txn-abort");
        let d = def("f", vec![param(Some("x"), None)]);
        let txn = storage.begin_write_txn().expect("begin");
        create_function_in_txn(&txn, "t", &d, MAX_FUNCTIONS, &[]).expect("create in txn");
        replace_function_in_txn(&txn, "t", &d, MAX_FUNCTIONS, &|_| Ok(()), &[]).expect("replace");
        drop(txn);
        assert!(storage.list_functions("t").expect("list").is_empty());
        assert_eq!(storage.function_generation("t"), 0);

        let txn = storage.begin_write_txn().expect("begin");
        create_function_in_txn(&txn, "t", &d, MAX_FUNCTIONS, &[]).expect("create in txn");
        crate::recovery::commit_boundary::commit(txn).expect("commit");
        assert_eq!(storage.list_functions("t").expect("list").len(), 1);
        assert_eq!(storage.function_generation("t"), 0);
    }

    /// Issue #2219: 標準形の目印ビットが往復し、目印の無い blob（既存の形）の decode は変わらない。
    #[test]
    fn standard_body_flag_round_trips_and_old_blobs_are_unchanged() {
        let mut d = def("f", vec![]);
        let plain = encode_function_def(&d).expect("encode");
        d.standard_body = true;
        let flagged = encode_function_def(&d).expect("encode");
        assert_ne!(plain, flagged);
        let back = decode_function_def("f", "", &flagged).expect("decode");
        assert!(back.standard_body);
        let back = decode_function_def("f", "", &plain).expect("decode");
        assert!(!back.standard_body);
        // 目印以外のバイト列は同一（配置は変わらない）。
        let diff = plain.iter().zip(&flagged).filter(|(a, b)| a != b).count();
        assert_eq!(diff, 1);
        // 未知のビットは従来どおり拒否する。
        let mut bad = flagged.clone();
        if let Some(b) = bad.get_mut(1 + 8 + 1 + 1 + 1) {
            *b |= 0b1000;
        }
        assert!(decode_function_def("f", "", &bad).is_err());
    }

    fn array_ty(elem: ArrayElemType, max_len: u32, ndims: u8) -> ColumnType {
        let a = ArrayType::new(elem, max_len).expect("array");
        ColumnType::Array(a.with_ndims(ndims).expect("dims"))
    }

    /// SQL-66 (1)(2): 属性・言語・型の組み合わせが encode -> decode で完全一致する。
    #[test]
    fn blob_roundtrip_covers_languages_attributes_and_types() {
        let types = [
            ColumnType::Integer,
            ColumnType::Text,
            ColumnType::Varchar(Some(10)),
            ColumnType::Numeric {
                precision: 5,
                scale: 2,
            },
            ColumnType::Vector(3),
            ColumnType::Uuid,
            ColumnType::Jsonb,
            array_ty(ArrayElemType::Text, 10, 1),
            array_ty(ArrayElemType::Integer, 4, 2),
        ];
        let mut params: Vec<FunctionParam> = vec![param(None, None), param(Some("untyped"), None)];
        for (i, t) in types.iter().enumerate() {
            let name = if i % 2 == 0 {
                Some(format!("p{i}"))
            } else {
                None
            };
            params.push(param(name.as_deref(), ty(t)));
        }
        let mut n = 0u64;
        for language in [
            FunctionLanguage::Declarative,
            FunctionLanguage::Sql,
            FunctionLanguage::Plpgsql,
        ] {
            for volatility in [
                Volatility::Immutable,
                Volatility::Stable,
                Volatility::Volatile,
            ] {
                for parallel in [Parallel::Unsafe, Parallel::Restricted, Parallel::Safe] {
                    for (strict, security) in [
                        (false, Security::Invoker),
                        (true, Security::Definer),
                        (true, Security::Invoker),
                        (false, Security::Definer),
                    ] {
                        for (cost, rows) in [(None, None), (Some(0.5), Some(1000.0))] {
                            n += 1;
                            let mut d = def("fn_a", params.clone());
                            d.id = n;
                            d.language = language;
                            d.return_type = if n.is_multiple_of(2) {
                                None
                            } else {
                                d.return_type
                            };
                            d.body_source = "$$ 改行\nと日本語 'quote' $$".to_string();
                            d.attrs = FunctionAttributes {
                                volatility,
                                strict,
                                security,
                                parallel,
                                cost,
                                rows,
                            };
                            let sig = arg_signature(&d.params).expect("sig");
                            let bytes = encode_function_def(&d).expect("encode");
                            let back = decode_function_def("fn_a", &sig, &bytes).expect("decode");
                            assert_eq!(back, d);
                        }
                    }
                }
            }
        }
    }

    /// SQL-66 (2): typmod・配列の最大長と次元を無視し、型の違いは区別する。
    #[test]
    fn signature_ignores_typmod_and_distinguishes_types() {
        let sig = |t: ColumnType| arg_signature(&[param(None, ty(&t))]).expect("sig");
        assert_eq!(
            sig(ColumnType::Varchar(Some(10))),
            sig(ColumnType::Varchar(Some(20)))
        );
        assert_eq!(
            sig(ColumnType::Numeric {
                precision: 5,
                scale: 2
            }),
            sig(ColumnType::Numeric {
                precision: 10,
                scale: 0
            })
        );
        assert_eq!(sig(ColumnType::Vector(3)), sig(ColumnType::Vector(8)));
        assert_eq!(
            sig(array_ty(ArrayElemType::Text, 3, 1)),
            sig(array_ty(ArrayElemType::Text, 9, 2))
        );
        assert_ne!(sig(ColumnType::Integer), sig(ColumnType::Text));
        assert_ne!(
            sig(array_ty(ArrayElemType::Text, 3, 1)),
            sig(array_ty(ArrayElemType::Integer, 3, 1))
        );
        assert_eq!(arg_signature(&[]).expect("empty"), "");
        assert_eq!(arg_signature(&[param(None, None)]).expect("untyped"), "?");
        assert_eq!(
            arg_signature(&[param(None, ty(&ColumnType::Integer)), param(None, None)])
                .expect("two"),
            "integer;?"
        );
    }

    /// v1 のゴールデンバイト列を固定する（将来 v2 を作っても v1 を読み続ける回帰防止）。
    #[test]
    fn v1_golden_bytes_decode() {
        let mut b: Vec<u8> = vec![1];
        b.extend_from_slice(&5u64.to_le_bytes());
        b.extend_from_slice(&[0, 2, 2, 1, 3]);
        b.extend_from_slice(&[0, 0]);
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&[1, 1, 0, 0, 0, b'a']);
        b.push(1);
        b.extend_from_slice(&[7, 0, 0, 0]);
        b.extend_from_slice(b"integer");
        b.extend_from_slice(&[1, 0, 0, 0, b'-']);
        b.push(1);
        b.extend_from_slice(&[4, 0, 0, 0]);
        b.extend_from_slice(b"text");
        b.extend_from_slice(&[1, 0, 0, 0, b'-']);
        b.extend_from_slice(&[1, 0, 0, 0, b'x']);
        let d = decode_function_def("f", "integer", &b).expect("decode v1");
        assert_eq!(d.id, 5);
        assert_eq!(d.language, FunctionLanguage::Sql);
        assert_eq!(d.attrs.volatility, Volatility::Stable);
        assert!(d.attrs.strict);
        assert_eq!(d.attrs.security, Security::Invoker);
        assert_eq!(d.attrs.parallel, Parallel::Safe);
        assert_eq!(d.params, vec![param(Some("a"), ty(&ColumnType::Integer))]);
        assert_eq!(d.return_type, ty(&ColumnType::Text));
        assert_eq!(d.body_source, "x");
        assert_eq!(encode_function_def(&d).expect("re-encode"), b);
    }

    /// Issue #2220: 集合返却だけが v2 で保存され、スカラー・トリガは v1 のまま（既存 DB のバイト列不変）。
    /// `SETOF`・`TABLE` は往復一致し、`OR REPLACE` が形の違いを検出できる。
    #[test]
    fn set_returning_defs_use_v2_and_roundtrip() {
        let scalar = def("f", vec![]);
        assert_eq!(encode_function_def(&scalar).expect("enc").first(), Some(&1));

        let mut setof = def("f", vec![]);
        setof.return_shape = ReturnShape::SetOf;
        let blob = encode_function_def(&setof).expect("enc setof");
        assert_eq!(blob.first(), Some(&FUNCTION_DEF_VERSION_SET));
        let mut expected = setof.clone();
        expected.id = 1;
        assert_eq!(decode_function_def("f", "", &blob).expect("dec"), expected);

        let mut table = def("f", vec![]);
        table.return_type = None;
        table.return_shape = ReturnShape::Table(vec![
            (
                "a".to_string(),
                FunctionType::from_column_type(&ColumnType::Integer).expect("ty"),
            ),
            (
                "b".to_string(),
                FunctionType::from_column_type(&ColumnType::Text).expect("ty"),
            ),
        ]);
        let blob = encode_function_def(&table).expect("enc table");
        assert_eq!(decode_function_def("f", "", &blob).expect("dec"), table);
        assert_ne!(setof.return_shape, table.return_shape);
    }

    /// Issue #2220: v2 の破損（未知の形タグ・列数 0 や超過・切断・末尾の余り・重複列名）は `CorruptSchema`、
    /// 形状が矛盾する定義は書く前に `Invalid`。
    #[test]
    fn set_returning_blob_is_fail_closed() {
        let mut table = def("f", vec![]);
        table.return_type = None;
        table.return_shape = ReturnShape::Table(vec![(
            "a".to_string(),
            FunctionType::from_column_type(&ColumnType::Integer).expect("ty"),
        )]);
        let good = encode_function_def(&table).expect("enc");
        assert!(decode_function_def("f", "", &good).is_ok());
        for cut in 1..good.len() {
            let cut_blob = good.get(..cut).expect("cut").to_vec();
            assert!(
                decode_function_def("f", "", &cut_blob).is_err(),
                "cut {cut}"
            );
        }
        assert!(decode_function_def("f", "", &[good.as_slice(), &[0]].concat()).is_err());
        // 未知の形タグ。
        let tag_pos = good.len() - (4 + 4 + 1 + 4 + 7 + 4 + 1) - 1;
        let mut bad = good.clone();
        if let Some(b) = bad.get_mut(tag_pos) {
            *b = 9;
        }
        assert!(decode_function_def("f", "", &bad).is_err());
        // バージョン 3 は未知。
        let mut v3 = good.clone();
        if let Some(b) = v3.get_mut(0) {
            *b = 3;
        }
        assert!(decode_function_def("f", "", &v3).is_err());
        // 形状の矛盾（SETOF なのに要素型が無い・TABLE なのに return_type がある・重複列名・列なし）。
        let mut d = def("f", vec![]);
        d.return_type = None;
        d.return_shape = ReturnShape::SetOf;
        assert!(encode_function_def(&d).is_err());
        let mut d = table.clone();
        d.return_type = ty(&ColumnType::Integer);
        assert!(encode_function_def(&d).is_err());
        let mut d = table.clone();
        let col = (
            "A".to_string(),
            FunctionType::from_column_type(&ColumnType::Integer).expect("ty"),
        );
        d.return_shape = ReturnShape::Table(vec![d_first(&table), col]);
        assert!(encode_function_def(&d).is_err());
        let mut d = table.clone();
        d.return_shape = ReturnShape::Table(Vec::new());
        assert!(encode_function_def(&d).is_err());
    }

    fn d_first(d: &FunctionDef) -> (String, FunctionType) {
        match &d.return_shape {
            ReturnShape::Table(c) => c.first().cloned().expect("col"),
            _ => panic!("not a table"),
        }
    }

    /// 破損・未知値・上限超過はすべて固定文言の `CorruptSchema`。
    #[test]
    fn decode_is_fail_closed() {
        let mut d = def("f", vec![param(Some("a"), ty(&ColumnType::Integer))]);
        d.attrs.cost = Some(2.0);
        let good = encode_function_def(&d).expect("encode");
        let sig = "integer";
        assert!(decode_function_def("f", sig, &good).is_ok());

        let mut bad: Vec<Vec<u8>> = vec![vec![]];
        for cut in 1..good.len() {
            bad.push(good[..cut].to_vec());
        }
        bad.push([good.as_slice(), &[0]].concat());
        let patch = |i: usize, v: u8| {
            let mut x = good.clone();
            x[i] = v;
            x
        };
        // オフセット: 0 版 / 1..9 id / 9 owner / 10 language / 11 volatility / 12 flags / 13 parallel
        for (i, v) in [
            (0, 0),
            (0, 2),
            (0, 255),
            (9, 1),
            (10, 0),
            (10, 4),
            (11, 0),
            (11, 4),
            // 未知の flags ビット（`0b100` は Issue #2219 で標準形の目印になった）。
            (12, 8),
            (12, 255),
            (13, 0),
            (13, 4),
            (14, 2),
        ] {
            bad.push(patch(i, v));
        }
        let mut zero_id = good.clone();
        zero_id[1..9].copy_from_slice(&0u64.to_le_bytes());
        bad.push(zero_id);
        // cost: 14 が present、15..23 が値。NaN・無限大・0・負数。
        for v in [f64::NAN, f64::INFINITY, 0.0, -1.0] {
            let mut x = good.clone();
            x[15..23].copy_from_slice(&v.to_bits().to_le_bytes());
            bad.push(x);
        }
        for b in &bad {
            let err = decode_function_def("f", sig, b).expect_err("must fail");
            assert!(
                matches!(&err, CatalogError::CorruptSchema(m) if m == "invalid function definition"),
                "{err:?}"
            );
        }
        // キーとシグネチャの不一致・不正キー・大文字キー。
        for (k, s) in [
            ("f", "text"),
            ("f", ""),
            ("g h", sig),
            ("F", sig),
            ("#0.f", sig),
        ] {
            assert!(matches!(
                decode_function_def(k, s, &good),
                Err(CatalogError::CorruptSchema(_))
            ));
        }
    }

    /// 型・名前・件数・長さの破損（手組み blob）も `CorruptSchema` になる。
    #[test]
    fn decode_rejects_bad_fields_and_oversize() {
        let mut d = def("f", vec![param(Some("a"), ty(&ColumnType::Integer))]);
        let good = encode_function_def(&d).expect("encode");
        let replace = |from: &[u8], to: &[u8]| -> Vec<u8> {
            let pos = good
                .windows(from.len())
                .position(|w| w == from)
                .expect("pattern");
            let mut x = good[..pos].to_vec();
            x.extend_from_slice(to);
            x.extend_from_slice(&good[pos + from.len()..]);
            x
        };
        let mut cases: Vec<Vec<u8>> = vec![
            // 引数名が不正な識別子
            replace(&[1, 0, 0, 0, b'a'], &[1, 0, 0, 0, b'1']),
            // 不正 UTF-8 の引数名
            replace(&[1, 0, 0, 0, b'a'], &[1, 0, 0, 0, 0xff]),
            // 未知の型タグ
            replace(b"integer", b"intxxxx"),
        ];
        // 引数数が上限 + 1
        let count_pos = 1 + 8 + 1 + 4 + 1 + 1 + 1;
        let mut over = good.clone();
        over[count_pos..count_pos + 4]
            .copy_from_slice(&((MAX_FUNCTION_PARAMS as u32) + 1).to_le_bytes());
        cases.push(over);
        // 本体長が上限 + 1（実体なし）
        let mut huge = good[..good.len() - 8].to_vec();
        huge.extend_from_slice(&((MAX_FUNCTION_BODY_BYTES as u32) + 1).to_le_bytes());
        cases.push(huge);
        // 先頭の bool が 2
        let mut badbool = good.clone();
        badbool[count_pos + 4] = 2;
        cases.push(badbool);
        for (i, c) in cases.iter().enumerate() {
            assert!(
                matches!(
                    decode_function_def("f", "integer", c),
                    Err(CatalogError::CorruptSchema(_))
                ),
                "case {i}"
            );
        }
        // ENUM 型は encode でも拒否する。
        d.params = vec![FunctionParam {
            name: None,
            ty: Some(FunctionType {
                tag: "enum".to_string(),
                param: "mood".to_string(),
            }),
        }];
        assert!(encode_function_def(&d).is_err());
    }

    /// encode 側の上限と形状検証。
    #[test]
    fn encode_rejects_invalid_shapes() {
        let ok = def("f", vec![]);
        let mut d = ok.clone();
        d.params = (0..=MAX_FUNCTION_PARAMS)
            .map(|_| param(None, None))
            .collect();
        assert!(matches!(
            encode_function_def(&d),
            Err(CatalogError::Invalid(_))
        ));
        let mut d = ok.clone();
        d.body_source = "x".repeat(MAX_FUNCTION_BODY_BYTES + 1);
        assert!(matches!(
            encode_function_def(&d),
            Err(CatalogError::Invalid(_))
        ));
        let mut d = ok.clone();
        d.body_source = "x".repeat(MAX_FUNCTION_BODY_BYTES);
        assert!(encode_function_def(&d).is_ok());
        let mut d = ok.clone();
        d.id = 0;
        assert!(encode_function_def(&d).is_err());
        let mut d = ok.clone();
        d.function_key = "Upper".to_string();
        assert!(encode_function_def(&d).is_err());
        let mut d = ok.clone();
        d.function_key = "a b".to_string();
        assert!(encode_function_def(&d).is_err());
        let mut d = ok.clone();
        d.params = vec![param(Some("x"), None), param(Some("X"), None)];
        assert!(encode_function_def(&d).is_err());
        for v in [f64::NAN, f64::INFINITY, 0.0, -2.0] {
            let mut d = ok.clone();
            d.attrs.rows = Some(v);
            assert!(encode_function_def(&d).is_err());
        }
        let mut d = ok;
        d.params = vec![param(
            None,
            Some(FunctionType {
                tag: "bogus".to_string(),
                param: "-".to_string(),
            }),
        )];
        assert!(encode_function_def(&d).is_err());
    }

    /// SQL-66 (1): Storage 経由の往復と、再オープン後の永続性。
    #[test]
    fn storage_roundtrip_and_persists_across_reopen() {
        let (path, _g) = tmp_path("fn-reopen");
        let id;
        {
            let s = Storage::open(&path).expect("open");
            let mut d = def("Fn_Reopen", vec![param(Some("a"), ty(&ColumnType::Text))]);
            d.attrs.strict = true;
            id = s.create_function("alice", &d).expect("create");
            let got = s
                .get_function("alice", "fn_reopen", "text")
                .expect("get")
                .expect("some");
            assert_eq!(got.id, id);
            assert_eq!(got.function_key, "fn_reopen");
            assert!(got.attrs.strict);
            assert_eq!(s.list_functions("alice").expect("list"), vec![got]);
        }
        let s = Storage::open(&path).expect("reopen");
        let got = s
            .get_function("alice", "fn_reopen", "text")
            .expect("get")
            .expect("persisted");
        assert_eq!(got.id, id);
        assert_eq!(got.body_source, "SELECT 1");
        assert_eq!(
            got.params[0]
                .ty
                .as_ref()
                .expect("ty")
                .to_column_type()
                .expect("col"),
            ColumnType::Text
        );
    }

    /// 型フィールドの長さ上限（128 受理・129 拒否）と、保存後の get/list/drop の往復。
    #[test]
    fn type_field_length_limit_is_enforced_before_store() {
        let (s, _g) = tmp_storage("fn-typelen");
        let vec_ty = |n: usize| FunctionType {
            tag: "vector".to_string(),
            param: format!("{}1", "0".repeat(n - 1)),
        };
        // 129 バイトは引数・戻り値どちらでも保存前に拒否する。
        let long = Some(vec_ty(129));
        let err = s
            .create_function("t", &def("f_long", vec![param(None, long.clone())]))
            .expect_err("param too long");
        assert!(matches!(err, CatalogError::Invalid(_)));
        let mut d = def("f_long_ret", vec![]);
        d.return_type = long;
        assert!(matches!(
            s.create_function("t", &d),
            Err(CatalogError::Invalid(_))
        ));
        // 128 バイトは受理され、get/list/drop が読み出せる。
        let ok = Some(vec_ty(128));
        let d = def("f_edge", vec![param(None, ok)]);
        s.create_function("t", &d).expect("128 accepted");
        let listed = s.list_functions("t").expect("list");
        assert_eq!(listed.len(), 1);
        let key = listed[0].params[0]
            .ty
            .as_ref()
            .expect("ty")
            .identity_token();
        assert!(s.get_function("t", "f_edge", &key).expect("get").is_some());
        assert!(s.drop_function("t", "f_edge", &key).expect("drop"));
    }

    /// 保存層の検査を迂回して定義を直接書く（多重定義の状態を作るテスト専用）。
    fn insert_raw(s: &Storage, scope: &str, d: &FunctionDef) {
        let w = s.begin_write_txn().expect("w");
        let mut stored = d.clone();
        stored.id = allocate_function_id_in_txn(&w).expect("id");
        let sig = arg_signature(&stored.params).expect("sig");
        insert_function_in_txn(&w, scope, &stored, &sig).expect("insert");
        crate::recovery::commit_boundary::commit(w).expect("commit");
    }

    /// SQL-66 (2)・#1920: 同じ名前の定義があればシグネチャが違っても既存扱いで拒否する
    /// （名前単位の多重定義は `UdfRegistry` が持てないため）。typmod 違いも同様。
    #[test]
    fn same_name_is_rejected_regardless_of_signature() {
        let (s, _g) = tmp_storage("fn-overload");
        s.create_function("t", &def("f", vec![param(None, ty(&ColumnType::Integer))]))
            .expect("int");
        for p in [
            param(None, ty(&ColumnType::Text)),
            param(None, ty(&ColumnType::Integer)),
        ] {
            let err = s
                .create_function("t", &def("F", vec![p]))
                .expect_err("same name");
            assert!(
                matches!(&err, CatalogError::Invalid(m) if m == FUNCTION_ALREADY_EXISTS_MESSAGE)
            );
        }
        s.create_function("t", &def("g", vec![])).expect("g");
        assert_eq!(s.list_overloads("t", "f").expect("ov").len(), 1);
        assert_eq!(s.list_functions("t").expect("all").len(), 2);
        assert!(s.drop_function("t", "f", "integer").expect("drop"));
        assert!(!s.drop_function("t", "f", "integer").expect("again"));
        s.create_function("t", &def("f", vec![param(None, ty(&ColumnType::Text))]))
            .expect("name is free after drop");
    }

    /// #1920: 型付き削除は照合と削除が同一 txn。不一致・0 件・多重定義は削除しない。
    #[test]
    fn drop_matching_only_when_single_and_matcher_true() {
        let (s, _g) = tmp_storage("fn-dropmatch");
        assert!(!s
            .drop_function_matching("t", "f", false, |_| Ok(true))
            .expect("zero"));
        s.create_function("t", &def("f", vec![param(None, ty(&ColumnType::Integer))]))
            .expect("f");
        assert!(!s
            .drop_function_matching("t", "f", false, |_| Ok(false))
            .expect("no match"));
        assert_eq!(s.list_overloads("t", "f").expect("ov").len(), 1);
        assert!(s
            .drop_function_matching("t", "f", false, |_| Ok(true))
            .expect("drop"));
        assert!(s.list_overloads("t", "f").expect("ov").is_empty());
    }

    /// #1920: 名前での削除。0 件は `None`・1 件は削除・2 件（直接作った防御的な状態）は拒否。
    /// SQL-66 (2)・Issue #1917: 置換は内部 ID を保ち、再オープン後も残り、他テナントに影響しない。
    #[test]
    fn replace_keeps_id_persists_and_is_tenant_scoped() {
        let (path, _g) = tmp_path("fn_replace");
        let s = Storage::open(&path).expect("open");
        let mut d = def("f", vec![param(Some("x"), None)]);
        d.body_source = "x + 1".to_string();
        assert_eq!(
            s.replace_function("t", &d).expect("create"),
            ReplaceOutcome::Created
        );
        s.create_function("u", &d).expect("other tenant");
        let id = s.list_overloads("t", "f").expect("list")[0].id;
        let mut d2 = d.clone();
        d2.body_source = "x + 2".to_string();
        assert_eq!(
            s.replace_function("t", &d2).expect("replace"),
            ReplaceOutcome::Replaced
        );
        let got = s.list_overloads("t", "f").expect("list");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, id, "id must be kept");
        assert_eq!(got[0].body_source, "x + 2");
        assert_eq!(
            s.list_overloads("u", "f").expect("list")[0].body_source,
            "x + 1"
        );
        drop(s);
        let s = Storage::open(&path).expect("reopen");
        assert_eq!(
            s.list_overloads("t", "f").expect("list")[0].body_source,
            "x + 2"
        );
        assert_eq!(s.list_overloads("t", "f").expect("list")[0].id, id);
    }

    /// SQL-66 (2)・Issue #1917: 引数名・戻り値の型の変更は `42P13` 用の固定文言、シグネチャが違う
    /// 置換（多重定義）は `42723` 用の既存文言。いずれも既存の定義を変えない。
    #[test]
    fn replace_rejects_signature_name_and_return_type_changes() {
        let (s, _g) = tmp_storage("fn_replace_reject");
        let d = def("f", vec![param(Some("x"), ty(&ColumnType::Integer))]);
        s.create_function("t", &d).expect("create");
        let mut renamed = d.clone();
        renamed.params = vec![param(Some("y"), ty(&ColumnType::Integer))];
        assert!(matches!(
            s.replace_function("t", &renamed),
            Err(CatalogError::Invalid(m)) if m == FUNCTION_CANNOT_CHANGE_PARAM_NAME_MESSAGE
        ));
        let mut retyped = d.clone();
        retyped.return_type = ty(&ColumnType::Text);
        assert!(matches!(
            s.replace_function("t", &retyped),
            Err(CatalogError::Invalid(m)) if m == FUNCTION_CANNOT_CHANGE_RETURN_TYPE_MESSAGE
        ));
        let mut other_sig = d.clone();
        other_sig.params = vec![param(Some("x"), ty(&ColumnType::Text))];
        assert!(matches!(
            s.replace_function("t", &other_sig),
            Err(CatalogError::Invalid(m)) if m == FUNCTION_ALREADY_EXISTS_MESSAGE
        ));
        assert_eq!(
            s.list_overloads("t", "f").expect("list"),
            vec![{
                let mut e = d.clone();
                e.id = 1;
                e
            }]
        );
    }

    /// SQL-66 (2)・Issue #1917: 新規作成の経路でも件数上限（`54000`）を守る。
    #[test]
    fn replace_creates_within_count_limit() {
        let (s, _g) = tmp_storage("fn_replace_limit");
        s.replace_function_with_limit("t", &def("a", vec![]), 1, &|_| Ok(()), &[])
            .expect("first");
        let err = s
            .replace_function_with_limit("t", &def("b", vec![]), 1, &|_| Ok(()), &[])
            .expect_err("limit");
        assert!(matches!(err, CatalogError::ViewLimitExceeded(_)));
        // 置換は件数を増やさないので上限でも通る。
        s.replace_function_with_limit("t", &def("a", vec![]), 1, &|_| Ok(()), &[])
            .expect("replace at limit");
    }

    #[test]
    fn drop_by_name_handles_zero_one_and_many() {
        let (s, _g) = tmp_storage("fn-dropname");
        assert_eq!(
            s.drop_function_by_name("t", "nope", false).expect("zero"),
            None
        );
        s.create_function("t", &def("f", vec![param(None, ty(&ColumnType::Integer))]))
            .expect("f");
        assert_eq!(
            s.drop_function_by_name("t", "F", false).expect("one"),
            Some("integer".to_string())
        );
        assert!(s.list_functions("t").expect("list").is_empty());
        insert_raw(
            &s,
            "t",
            &def("g", vec![param(None, ty(&ColumnType::Integer))]),
        );
        insert_raw(&s, "t", &def("g", vec![param(None, ty(&ColumnType::Text))]));
        let err = s.drop_function_by_name("t", "g", false).expect_err("many");
        assert!(matches!(&err, CatalogError::Invalid(m) if m == FUNCTION_AMBIGUOUS_MESSAGE));
        assert_eq!(s.list_overloads("t", "g").expect("ov").len(), 2);
        assert_eq!(
            s.drop_function_by_name("u", "g", false)
                .expect("other tenant"),
            None
        );
    }

    /// #1920: 削除は再オープン後も保たれ、ID は再利用されない。
    #[test]
    fn create_and_drop_persist_across_reopen() {
        let (path, _g) = tmp_path("fn-reopen-drop");
        let first;
        {
            let s = Storage::open(&path).expect("open");
            first = s.create_function("t", &def("f", vec![])).expect("f");
            s.create_function("t", &def("g", vec![])).expect("g");
            assert!(s.drop_function("t", "f", "").expect("drop"));
        }
        let s = Storage::open(&path).expect("reopen");
        assert!(s.get_function("t", "f", "").expect("get").is_none());
        assert!(s.get_function("t", "g", "").expect("get").is_some());
        let again = s.create_function("t", &def("f", vec![])).expect("again");
        assert!(again > first);
    }

    /// #1920: SCHEMA 接頭辞の存在判定と一括削除は自テナント・自接頭辞に限る。
    #[test]
    fn schema_prefix_helpers_are_scoped() {
        let (s, _g) = tmp_storage("fn-prefix");
        // 関数は生存する SCHEMA 配下にしか作れない（Issue #1920）ため実 SCHEMA を作る。
        s.create_schema("t", "a", false).expect("a");
        s.create_schema("t", "b", false).expect("b");
        s.create_schema("u", "a", false).expect("u a");
        let id = |t: &str, n: &str| s.schema_id(t, n).expect("id").expect("exists");
        let (ta, tb, ua) = (id("t", "a"), id("t", "b"), id("u", "a"));
        let key = |i: u64| format!("#{i}.f");
        let prefix = |i: u64| format!("#{i}.");
        s.create_function("t", &def(&key(ta), vec![]))
            .expect("in schema");
        s.create_function("t", &def(&key(tb), vec![]))
            .expect("other schema");
        s.create_function("t", &def("plain", vec![]))
            .expect("public");
        s.create_function("u", &def(&key(ua), vec![]))
            .expect("other tenant");
        {
            let rt = s.db().begin_read().expect("read");
            assert!(functions_in_schema_exist_in_txn(&rt, "t", &prefix(ta)).expect("exist"));
            assert!(!functions_in_schema_exist_in_txn(&rt, "t", "#999.").expect("none"));
            assert!(!functions_in_schema_exist_in_txn(&rt, "v", &prefix(ta)).expect("tenant"));
        }
        let w = s.begin_write_txn().expect("w");
        remove_functions_with_prefix_in_txn(&w, "t", &prefix(ta)).expect("remove");
        crate::recovery::commit_boundary::commit(w).expect("commit");
        let mut keys: Vec<String> = s
            .list_functions("t")
            .expect("list")
            .into_iter()
            .map(|d| d.function_key)
            .collect();
        keys.sort();
        let mut want = vec![key(tb), "plain".to_string()];
        want.sort();
        assert_eq!(keys, want);
        assert_eq!(s.list_functions("u").expect("u").len(), 1);
    }

    /// RLS-12（P0）: 他テナントの定義は不可視で、同名の独立作成も互いに干渉しない。
    #[test]
    fn tenants_are_isolated() {
        let (s, _g) = tmp_storage("fn-tenant");
        let mut a = def("shared", vec![]);
        a.body_source = "SELECT 'a'".to_string();
        s.create_function("alice", &a).expect("alice");
        assert!(s.get_function("bob", "shared", "").expect("get").is_none());
        assert!(s.list_functions("bob").expect("list").is_empty());
        assert!(s.list_overloads("bob", "shared").expect("ov").is_empty());
        assert!(!s.drop_function("bob", "shared", "").expect("drop"));
        let mut b = def("shared", vec![]);
        b.body_source = "SELECT 'b'".to_string();
        s.create_function("bob", &b).expect("bob");
        let got_a = s
            .get_function("alice", "shared", "")
            .expect("a")
            .expect("some");
        assert_eq!(got_a.body_source, "SELECT 'a'");
        assert!(s.drop_function("bob", "shared", "").expect("drop b"));
        assert!(s.get_function("alice", "shared", "").expect("a").is_some());
        for bad in ["", &"t".repeat(usize::from(MAX_TENANT_ID_LEN) + 1)] {
            assert!(s.create_function(bad, &a).is_err());
            assert!(s.get_function(bad, "shared", "").is_err());
            assert!(s.list_functions(bad).is_err());
        }
    }

    /// 旧データ互換: 関数を使わない DB は読み取りで表を作らず、書き込みも既存カタログを変えない。
    #[test]
    fn legacy_db_is_unchanged_by_function_catalog() {
        let (s, _g) = tmp_storage("fn-legacy");
        s.create_schema("alice", "sch", false).expect("schema");
        s.create_table(&TableSchema::new(
            "t1",
            vec![ColumnDef::new("c", ColumnType::Text, true)],
        ))
        .expect("table");
        s.create_view("v1", "t1", "SELECT c FROM t1").expect("view");
        assert!(s.list_functions("alice").expect("list").is_empty());
        assert!(s.get_function("alice", "f", "").expect("get").is_none());
        {
            let rt = s.db().begin_read().expect("read");
            assert!(matches!(
                rt.open_table(FUNCTIONS_TABLE),
                Err(redb::TableError::TableDoesNotExist(_))
            ));
            assert!(matches!(
                rt.open_table(FUNCTION_ID_COUNTER_TABLE),
                Err(redb::TableError::TableDoesNotExist(_))
            ));
        }
        assert!(!s.drop_function("alice", "f", "").expect("drop"));
        {
            let rt = s.db().begin_read().expect("read");
            assert!(rt.open_table(FUNCTIONS_TABLE).is_err());
        }
        let dump = |s: &Storage| -> Vec<(String, Vec<u8>)> {
            let rt = s.db().begin_read().expect("read");
            let t = rt.open_table(super::super::CATALOG_TABLE).expect("catalog");
            t.iter()
                .expect("iter")
                .map(|e| {
                    let (k, v) = e.expect("entry");
                    (k.value().to_string(), v.value().to_vec())
                })
                .collect()
        };
        let before = dump(&s);
        assert!(!before.is_empty());
        s.create_function("alice", &def("f", vec![]))
            .expect("create");
        assert_eq!(dump(&s), before);
    }

    /// SQL-66 (5): 件数上限はスコープ単位。上限超過は `ViewLimitExceeded`。
    #[test]
    fn function_count_limit_is_per_scope() {
        let (s, _g) = tmp_storage("fn-limit");
        s.create_function_with_limit("a", &def("f1", vec![]), 2)
            .expect("1");
        s.create_function_with_limit("a", &def("f2", vec![]), 2)
            .expect("2");
        assert!(matches!(
            s.create_function_with_limit("a", &def("f3", vec![]), 2),
            Err(CatalogError::ViewLimitExceeded(_))
        ));
        s.create_function_with_limit("b", &def("f1", vec![]), 2)
            .expect("other scope is unaffected");
        assert!(s.drop_function("a", "f1", "").expect("drop"));
        s.create_function_with_limit("a", &def("f3", vec![]), 2)
            .expect("slot freed");
    }

    /// 内部 ID は単調増加で、drop 後に作り直しても再利用されない。
    #[test]
    fn ids_are_monotonic_and_never_reused() {
        let (s, _g) = tmp_storage("fn-id");
        let a = s.create_function("t", &def("f", vec![])).expect("a");
        let b = s.create_function("t", &def("g", vec![])).expect("b");
        assert!(a >= 1 && b > a);
        assert!(s.drop_function("t", "g", "").expect("drop"));
        let c = s.create_function("t", &def("g", vec![])).expect("c");
        assert!(c > b);
        let d = s.create_function("u", &def("g", vec![])).expect("d");
        assert!(d > c);
    }

    /// ENUM 型は本 Issue では保存対象外（encode・シグネチャ計算とも拒否）。
    #[test]
    fn enum_types_are_rejected() {
        let bad = FunctionType {
            tag: "array".to_string(),
            param: "enum,mood,4".to_string(),
        };
        assert!(bad.to_column_type().is_err());
        assert!(arg_signature(&[param(None, Some(bad))]).is_err());
    }

    /// 削除済み SCHEMA・他テナントの SCHEMA の ID 配下には関数を作れず、生存する自テナントの
    /// SCHEMA 配下には作れる（名前解決後の `DROP SCHEMA` との競合・準備済み CREATE の再実行。Issue #1920）。
    #[test]
    fn create_function_requires_live_tenant_schema() {
        use crate::catalog::namespace::RelationKey;
        let (s, _g) = tmp_storage("fn-schema-alive");
        s.create_schema("alice", "a", false).expect("schema");
        let id = s.schema_id("alice", "a").expect("id").expect("exists");
        let key = RelationKey::InSchema {
            schema_id: id,
            name: "f".to_string(),
        }
        .encode();
        // 他テナントからは拒否（存在情報を区別しない）。
        assert!(matches!(
            s.create_function("bob", &def(&key, vec![])),
            Err(CatalogError::TableNotFound(_))
        ));
        s.create_function("alice", &def(&key, vec![]))
            .expect("live schema accepts");
        s.drop_function_by_name("alice", &key, false)
            .expect("drop fn");
        s.drop_schema("alice", "a", false).expect("drop schema");
        // DROP SCHEMA 後の CREATE（競合・準備済み文の再実行）は拒否され、何も残らない。
        assert!(matches!(
            s.create_function("alice", &def(&key, vec![])),
            Err(CatalogError::TableNotFound(_))
        ));
        assert!(s.list_functions("alice").expect("list").is_empty());
    }
}
