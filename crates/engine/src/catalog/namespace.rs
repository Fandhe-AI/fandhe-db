//! SCHEMA（テナント内側の名前空間）のカタログと `CREATE SCHEMA`／`DROP SCHEMA` の Storage 水準の
//! 実体（TABLE-27・TABLE-36。設計記録: `docs/design/schema-tenant-namespace.md` D1・D2・D8・D9・D10）。
//!
//! 役割: テナントごとの SCHEMA 定義を専用カタログ表 [`SCHEMAS_TABLE`] へ永続化し、`sql::ddl` の
//! `execute_create_schema`／`execute_drop_schema` が呼ぶ [`Storage::create_schema`]／
//! [`Storage::drop_schema`] を提供する。名前解決とオブジェクトの SCHEMA 配置は [`schema_id_in_txn`] と
//! [`RelationKey`] を土台にする。
//!
//! 既存データの不変: `public` は仮想 SCHEMA で行を持たない。既存のカタログキー（裸の名前）・
//! `user_rows/{name}`・台帳キーは書き換えず、格納形式の版も上げない。[`SCHEMAS_TABLE`]／
//! [`SCHEMA_ID_COUNTER_TABLE`] は最初の `CREATE SCHEMA` まで作らない（遅延作成。存在判定は読み取り専用
//! オープンで行う）ため、SCHEMA を一度も使わない DB のファイル構成は変わらない。
//!
//! テナント境界（P0）: キーの先頭を `tenant_id` にし、他テナントの行は構造上引けない。存在判定は
//! `(tenant_id, name)` の 1 回 get だけで、他テナントにしか無い名前は存在しない名前と同じ
//! 経路・同じエラーになる。内部 ID はエラー文言へ出さない。
//!
//! fail-closed: 定義 blob の未知の版・長さ不一致・owner 予約領域の非零・id=0 は `CorruptSchema`
//! とし、decode で黙って補正しない。

use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::writer_use::WriterUse;
use redb::{ReadableDatabase, ReadableTable, TableDefinition};

use crate::storage::read_source::ReadSource;

use super::oid_ledger::OidObjectKind;
use super::privilege::owner::{remove_owner_in_txn, OwnerGate};
use super::privilege::PrivilegeObject;
use super::txn_target::CatalogStage;

use super::{
    validate_identifier, CatalogError, Result, Storage, CATALOG_TABLE, ENUM_TYPES_TABLE,
    INDEX_CATALOG_TABLE, MAX_LIST_TABLES, VIEWS_TABLE,
};

/// SCHEMA 定義の専用カタログ表。キーは `(tenant_id, schema_name)`（設計記録 D1）。
pub(crate) const SCHEMAS_TABLE: TableDefinition<(&str, &str), &[u8]> =
    TableDefinition::new("schemas");

/// SCHEMA 内部 ID カウンタ（固定キー 1 行の単調カウンタ。1 始まりで再利用しない）。
pub(crate) const SCHEMA_ID_COUNTER_TABLE: TableDefinition<&str, u64> =
    TableDefinition::new("schema_id_counter");

/// [`SCHEMA_ID_COUNTER_TABLE`] の唯一のキー。
const SCHEMA_ID_COUNTER_KEY: &str = "next_id";

/// 定義 blob の版。
const SCHEMA_DEF_VERSION: u8 = 1;

/// 定義 blob の固定長（版 1 + id 8 + owner_tag 1）。
const SCHEMA_DEF_LEN: usize = 1 + 8 + 1;

/// 所有者の予約領域。SQL-39（ロール）が入るまでは常に 0。
const OWNER_TAG_NONE: u8 = 0;

/// テナントあたりの SCHEMA 数の上限（[`MAX_LIST_TABLES`] と同じ既定値。DoS 対策。設計記録 D1）。
pub(crate) const MAX_SCHEMAS_PER_TENANT: usize = MAX_LIST_TABLES;

/// 利用者の SCHEMA 名として作れない組み込み名（大文字小文字を無視して比較する）。`public` は
/// 仮想 SCHEMA、他 2 つは PostgreSQL では常に存在する名前（設計記録 D1・D9）。
const BUILTIN_SCHEMA_NAMES: [&str; 3] = ["public", "pg_catalog", "information_schema"];

/// 予約名の接頭辞（`pg_`。大文字小文字を無視する）。
const RESERVED_PREFIX: &str = "pg_";

/// 予約名（`pg_` 接頭辞）か。lexer は大文字小文字を畳み込まず引用の有無も区別しないため、
/// PostgreSQL の未引用名（小文字に畳み込まれる）より狭くならないよう ASCII の大小を無視して
/// 拒否側に倒す。`sql::ddl` の `execute_create_schema` と [`Storage::create_schema`] が呼ぶ。
pub(crate) fn is_reserved_schema_name(name: &str) -> bool {
    name.len() >= RESERVED_PREFIX.len()
        && name
            .get(..RESERVED_PREFIX.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(RESERVED_PREFIX))
}

/// 組み込み名（`public`・`pg_catalog`・`information_schema`）か。ASCII の大小を無視する。
pub(crate) fn is_builtin_schema_name(name: &str) -> bool {
    BUILTIN_SCHEMA_NAMES
        .iter()
        .any(|b| name.eq_ignore_ascii_case(b))
}

/// `CREATE SCHEMA` の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CreateSchemaResult {
    /// 新しく作成した。
    Created,
    /// 既に存在したため何もしなかった（`IF NOT EXISTS`）。
    AlreadyExists,
}

/// `DROP SCHEMA` の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DropSchemaResult {
    /// 削除した。
    Dropped,
    /// 存在しなかったため何もしなかった（`IF EXISTS`）。
    NotFoundSkipped,
}

/// `DROP SCHEMA ... CASCADE` の write txn 内本体が、配下・依存の matview をどう扱うか（Issue #3554）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MatviewCascade {
    /// matview も同じ txn で消す（autocommit）。
    Drop,
    /// matview があれば何も書かずに [`DropSchemaCascade::MatviewBlocked`] を返す（明示・暗黙 Tx。受け皿は #3555）。
    Reject,
}

/// [`Storage::drop_schema_cascade_gated_in_txn`] の実行形態（matview の扱いと、走査・掃除の中断確認の有無。Issue #3707）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CascadeMode {
    /// 配下・依存の matview の扱い。
    pub(crate) matviews: MatviewCascade,
    /// 真なら走査・掃除のループで文の期限・切断を確認し、DDL 印の記録の直前に最終確認を置く（共有 write txn）。
    /// 偽は従来どおり中断しない（自動コミット）。
    pub(crate) interruptible: bool,
}

/// [`Storage::drop_schema_cascade_gated_in_txn`] の結果。
#[derive(Debug)]
pub(crate) enum DropSchemaCascade {
    /// 削除した。`sequence_ids` は道連れに消した SEQUENCE の内部 ID（commit 成功後に `evict_dropped` する）。
    Dropped { sequence_ids: Vec<u64> },
    /// 存在しなかったため何もしなかった（`IF EXISTS`）。
    NotFoundSkipped,
    /// matview があるため何も書かずに止めた（[`MatviewCascade::Reject`] のときだけ）。
    MatviewBlocked,
}

fn corrupt() -> CatalogError {
    CatalogError::CorruptSchema("invalid schema definition".to_string())
}

/// 定義 blob を符号化する（固定長・版バイト先頭）。
pub(super) fn encode_schema_def(id: u64) -> [u8; SCHEMA_DEF_LEN] {
    let mut out = [0u8; SCHEMA_DEF_LEN];
    out[0] = SCHEMA_DEF_VERSION;
    out[1..9].copy_from_slice(&id.to_le_bytes());
    out[9] = OWNER_TAG_NONE;
    out
}

/// 定義 blob を復号して内部 ID を返す。未知の版・長さ不一致・owner 予約領域の非零・id=0 は
/// `CorruptSchema`（固定文言。格納バイト列の断片を含めない）。
fn decode_schema_def(bytes: &[u8]) -> Result<u64> {
    if bytes.len() != SCHEMA_DEF_LEN || bytes.first() != Some(&SCHEMA_DEF_VERSION) {
        return Err(corrupt());
    }
    let id_bytes: [u8; 8] = bytes
        .get(1..9)
        .and_then(|b| b.try_into().ok())
        .ok_or_else(corrupt)?;
    let id = u64::from_le_bytes(id_bytes);
    if id == 0 || bytes.get(9) != Some(&OWNER_TAG_NONE) {
        return Err(corrupt());
    }
    Ok(id)
}

/// relation（表・ビュー・索引・matview・ENUM 型）の内部キー（設計記録 D2）。
///
/// `public` は従来の裸の名前、テナントの SCHEMA に属するものは `#<schema_id>.<name>`。`#` と `.` は
/// 識別子に現れないため両者は構造上衝突しない。正規形を 1 つに固定し、別名キーを作らせない。
///
/// 本 Issue では接頭辞の組み立て（[`RelationKey::schema_prefix`]）と単体テストだけが使う。
/// 既存の decode 側 `validate_identifier` 呼び出し点の置き換えは、`#<id>.` キーを書く経路を入れる
/// #1714／#1717 で行う（書き込み経路が無い段階で受理範囲を広げると fail-closed が弱まるため）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RelationKey {
    /// `public`（裸の名前）。
    Public(String),
    /// テナントの SCHEMA 配下。
    InSchema { schema_id: u64, name: String },
}

impl RelationKey {
    /// 内部キー文字列へ符号化する。
    pub(crate) fn encode(&self) -> String {
        match self {
            RelationKey::Public(name) => name.clone(),
            RelationKey::InSchema { schema_id, name } => format!("#{schema_id}.{name}"),
        }
    }

    /// 内部キー文字列を解析する。受理するのは「裸の識別子」と「`#` + 10 進数 + `.` + 識別子」
    /// だけ。先頭ゼロ・`#0`・`u64` あふれ・空名・`.` 欠落・不正な識別子は拒否する。
    pub(crate) fn parse(key: &str) -> Result<RelationKey> {
        let Some(rest) = key.strip_prefix('#') else {
            validate_identifier(key)?;
            return Ok(RelationKey::Public(key.to_string()));
        };
        let (digits, name) = rest
            .split_once('.')
            .ok_or_else(|| CatalogError::Invalid("malformed relation key".to_string()))?;
        let canonical = !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
            && !(digits.len() > 1 && digits.starts_with('0'));
        let schema_id: u64 = if canonical {
            digits.parse().ok().filter(|id| *id != 0)
        } else {
            None
        }
        .ok_or_else(|| CatalogError::Invalid("malformed relation key".to_string()))?;
        validate_identifier(name)?;
        Ok(RelationKey::InSchema {
            schema_id,
            name: name.to_string(),
        })
    }

    /// SCHEMA `schema_id` 配下のキーが共通して持つ接頭辞（`#<id>.`）。
    pub(crate) fn schema_prefix(schema_id: u64) -> String {
        format!("#{schema_id}.")
    }

    /// 接頭辞走査の上端（`.` の次の文字 `/` を使った排他的上端。`#1.` が `#12.` に一致しない）。
    fn schema_prefix_end(schema_id: u64) -> String {
        format!("#{schema_id}/")
    }
}

/// relation キーの名前部（`#<id>.<name>` の `<name>`。裸の名前はそのまま）。利用者向けの公開名
/// （修飾列参照の照合・エラー文言）に使い、内部 ID を出さない（ADR D2）。
pub(crate) fn relation_name_part(key: &str) -> &str {
    match key.strip_prefix('#').and_then(|rest| rest.split_once('.')) {
        Some((_, name)) => name,
        None => key,
    }
}

/// 既存の relation キー `existing` と同じ SCHEMA に属する、名前 `new_name`（裸の識別子）の
/// relation キーを返す。`ALTER ... RENAME TO <new>` は PostgreSQL と同じく SCHEMA を変えない
/// （新しい名前は修飾できない）ため、`s.t` の改名先は `#<id>.<new>` になる。`new_name` は
/// 厳格な識別子検証を通す（内部キー形式の直接指定を許さない）。
pub(crate) fn sibling_key(existing: &str, new_name: &str) -> Result<String> {
    validate_identifier(new_name)?;
    Ok(match RelationKey::parse(existing)? {
        RelationKey::Public(_) => new_name.to_string(),
        RelationKey::InSchema { schema_id, .. } => RelationKey::schema_prefix(schema_id) + new_name,
    })
}

/// `SEQUENCE` 定義のキー第 1 要素（`"#<schema_id>"`。ドットなし。設計記録 D2）。
fn sequence_schema_key(schema_id: u64) -> String {
    format!("#{schema_id}")
}

/// `(tenant_id, name)` の SCHEMA の内部 ID を返す（無ければ `None`）。表が未作成でも表を作らない。
/// 後続の名前解決（#1714）が 1 回引きで使う。`tenant_id` 以外のキーは構造上引けない。
pub(crate) fn schema_id_in_txn<R: ReadSource>(
    src: &R,
    tenant_id: &str,
    name: &str,
) -> Result<Option<u64>> {
    let table = match src.open_table(SCHEMAS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let found = table.get((tenant_id, name))?;
    match found {
        Some(v) => Ok(Some(decode_schema_def(v.value())?)),
        None => Ok(None),
    }
}

/// 関数キー等の relation キー `key` が SCHEMA 配下形（`#<id>.<name>`）なら、その SCHEMA が
/// **`tenant_id` のもの**として write txn の時点で生存していることを確認する（Issue #1920。
/// `CREATE FUNCTION s.f` の名前解決後に別セッションが `DROP SCHEMA s` を完了しても、削除済み ID 配下に
/// 関数が永続化されないよう、挿入と同じ txn で検査する）。`public` の裸の名前は常に生存扱い。不在
/// （他テナントの SCHEMA を含む）は区別なく `TableNotFound`（fail-closed）。
pub(crate) fn ensure_tenant_key_schema_alive_in_txn<R: ReadSource>(
    src: &R,
    tenant_id: &str,
    key: &str,
) -> Result<()> {
    ensure_tenant_key_schema_alive_with(src, tenant_id, key, false)
}

/// relation キー `key` が SCHEMA 配下形（`#<id>.<name>`）のとき、その SCHEMA を所有する生存中のテナントの集合を
/// 1 回の走査で返す（`public` の裸の名前は `Ok(None)`。「所有者で絞らない」の意味）。実体化の実行器の起動時の掃除
/// （Issue #3950）と実体化ジョブの再確認が、文脈の絞り込み（`materialization_contexts_for` と同じ「SCHEMA の所有者と
/// 同じテナントの文脈だけ」）を名前ごとに 1 回の走査で行うための読み取り専用の入口。復号できない行は
/// [`ensure_tenant_key_schema_alive_with`] と同じく読み飛ばす。SCHEMA 表が無ければ空集合（所有者なし）。
pub(crate) fn schema_owner_tenants_in<R: ReadSource>(
    src: &R,
    key: &str,
) -> Result<Option<Vec<String>>> {
    let RelationKey::InSchema { schema_id, .. } = RelationKey::parse(key)? else {
        return Ok(None);
    };
    let table = match src.open_table(SCHEMAS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Some(Vec::new())),
        Err(e) => return Err(e.into()),
    };
    let mut owners = Vec::new();
    for entry in table.iter()? {
        let (k, v) = entry?;
        if decode_schema_def(v.value()).is_ok_and(|id| id == schema_id) {
            owners.push(k.value().0.to_string());
        }
    }
    Ok(Some(owners))
}

/// [`ensure_tenant_key_schema_alive_in_txn`] の本体。`interruptible` が真なら全テナントの SCHEMA 定義の走査中に
/// 間引き付きで文の期限・切断検出を確認する（Issue #3552。SET SCHEMA 用。他の呼び出し元は偽）。
pub(crate) fn ensure_tenant_key_schema_alive_with<R: ReadSource>(
    src: &R,
    tenant_id: &str,
    key: &str,
    interruptible: bool,
) -> Result<()> {
    let RelationKey::InSchema { schema_id, .. } = RelationKey::parse(key)? else {
        return Ok(());
    };
    let table = match src.open_table(SCHEMAS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => {
            return Err(CatalogError::TableNotFound(String::new()))
        }
        Err(e) => return Err(e.into()),
    };
    for entry in table.iter()? {
        if interruptible {
            crate::interrupt::check_reason_at("schema_alive_scan_1")
                .map_err(CatalogError::Interrupted)?;
        }
        let (k, v) = entry?;
        if k.value().0 == tenant_id && decode_schema_def(v.value()).is_ok_and(|id| id == schema_id)
        {
            return Ok(());
        }
    }
    Err(CatalogError::TableNotFound(String::new()))
}

/// relation キー `key` が SCHEMA 配下形（`#<id>.<name>`）なら、その SCHEMA が write txn の時点で
/// 生存していることを確認する（Issue #1717。拡張クエリで Parse 後に `DROP SCHEMA` されると、
/// Bind 済みの内部キーが削除済み ID を指したまま作成できてしまうため。作成と同じ txn で検査して
/// TOCTOU を塞ぐ）。`public` の裸の名前は常に生存扱い。不在は `TableNotFound`（fail-closed。
/// 他テナントの SCHEMA か否かを区別しない）。SCHEMA ID は再利用されないため、全テナントの定義を
/// 走査して ID の一致を見る（DDL のみの経路。relation キーはテナントを持たないため行を直接引けず、
/// 件数上限も設けない。真偽以外は何も返さない）。他テナントの行が壊れていても無関係な作成を
/// 阻害しないよう、復号できない行は読み飛ばす（対象 SCHEMA 自身の行が壊れていれば一致せず
/// `TableNotFound` になるため fail-closed は保たれる）。
pub(crate) fn ensure_key_schema_alive_in_txn<R: ReadSource>(src: &R, key: &str) -> Result<()> {
    let RelationKey::InSchema { schema_id, .. } = RelationKey::parse(key)? else {
        return Ok(());
    };
    let table = match src.open_table(SCHEMAS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => {
            return Err(CatalogError::TableNotFound(key.to_string()))
        }
        Err(e) => return Err(e.into()),
    };
    for entry in table.iter()? {
        let (_, v) = entry?;
        if decode_schema_def(v.value()).is_ok_and(|id| id == schema_id) {
            return Ok(());
        }
    }
    Err(CatalogError::TableNotFound(key.to_string()))
}

/// `tenant_id` の SCHEMA 数を [`limit`] + 1 件で打ち切って数える。
fn count_schemas_capped<R: ReadSource>(src: &R, tenant_id: &str, limit: usize) -> Result<usize> {
    let table = match src.open_table(SCHEMAS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    let mut count = 0usize;
    for entry in table.range((tenant_id, "")..)? {
        let (k, _) = entry?;
        if k.value().0 != tenant_id {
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
fn allocate_schema_id_in_txn(write_txn: &redb::WriteTransaction) -> Result<u64> {
    let mut counter = write_txn.open_table_logged(SCHEMA_ID_COUNTER_TABLE)?;
    let current = counter
        .get(SCHEMA_ID_COUNTER_KEY)?
        .map(|v| v.value())
        .unwrap_or(1);
    let next = current
        .checked_add(1)
        .ok_or(CatalogError::TableGenerationCounterOverflow)?;
    counter.insert(SCHEMA_ID_COUNTER_KEY, next)?;
    Ok(current)
}

/// `&str` キーの表に `[start, end)` の範囲のキーが 1 件でもあるか（表が無ければ偽）。
fn str_key_range_nonempty<R: ReadSource>(
    src: &R,
    def: TableDefinition<&str, &[u8]>,
    start: &str,
    end: &str,
) -> Result<bool> {
    let table = match src.open_table(def) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let found = table.range(start..end)?.next().transpose()?.is_some();
    Ok(found)
}

/// SCHEMA `schema_id` に属するオブジェクトが 1 件でもあるか（`DROP SCHEMA ... RESTRICT` の
/// 空判定。設計記録 D8）。カタログ 5 表は `#<id>.` 接頭辞、SEQUENCE はキー第 1 要素
/// `#<id>`（ドットなし）の一致で見る。どの表も読み取り専用で開き、表が無ければ空と扱う。
pub(crate) fn schema_has_objects_in_txn<R: ReadSource>(
    src: &R,
    tenant_id: &str,
    schema_id: u64,
) -> Result<bool> {
    let start = RelationKey::schema_prefix(schema_id);
    let end = RelationKey::schema_prefix_end(schema_id);
    for def in [
        CATALOG_TABLE,
        VIEWS_TABLE,
        INDEX_CATALOG_TABLE,
        super::materialized::MATERIALIZED_VIEWS_TABLE,
        ENUM_TYPES_TABLE,
    ] {
        if str_key_range_nonempty(src, def, &start, &end)? {
            return Ok(true);
        }
    }
    // UDF（#1920）: 関数はテナント単位（scope = tenant_id）で `#<id>.<name>` キーを持つ。残すと
    // 利用者が内部キーを書けず DROP できない孤児になるため、RESTRICT では「オブジェクトあり」と数える。
    if super::function::functions_in_schema_exist_in_txn(src, tenant_id, &start)? {
        return Ok(true);
    }
    let seq_key = sequence_schema_key(schema_id);
    let seqs = match src.open_table(super::sequence::SEQUENCES_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let first = seqs.range((seq_key.as_str(), "")..)?.next().transpose()?;
    Ok(first.is_some_and(|(k, _)| k.value().0 == seq_key))
}

/// SCHEMA 配下のオブジェクトの列挙結果（[`enumerate_schema_objects_in_txn`]。各リストは内部キーの
/// 昇順で決定的）。
#[derive(Debug, Default)]
pub(crate) struct SchemaObjects {
    /// 表（`#<id>.<name>`）。
    pub(crate) tables: Vec<String>,
    /// ビュー。
    pub(crate) views: Vec<String>,
    /// MATERIALIZED VIEW（`#<id>.<name>`。Issue #3287）。
    pub(crate) matviews: Vec<String>,
    /// 索引（表と同じ SCHEMA に属する宣言。通常は表と一緒に消える）。
    pub(crate) indexes: Vec<String>,
    /// SEQUENCE（`#<id>.<name>`）。
    pub(crate) sequences: Vec<String>,
    /// ENUM 型（`#<id>.<name>`。Issue #3288）。`CASCADE` が表の後・SCHEMA 行の前に落とす。
    pub(crate) enum_types: Vec<String>,
    /// 現状 SCHEMA 配下には置けない種別（Issue #3287 で matview も置けるようになり、
    /// 現在は該当する種別が無い）が 1 件でもあるか。あれば
    /// `DROP SCHEMA ... CASCADE` は不整合として拒否する（fail-closed）。
    pub(crate) unsupported_kinds: bool,
}

/// `&str` キーの表の `[start, end)` のキーを上限つきで列挙する（表が無ければ空）。
fn str_keys_in_range<R: ReadSource>(
    src: &R,
    def: TableDefinition<&str, &[u8]>,
    start: &str,
    end: &str,
) -> Result<Vec<String>> {
    let table = match src.open_table(def) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for entry in table.range(start..end)? {
        if out.len() >= MAX_LIST_TABLES {
            return Err(CatalogError::Invalid(format!(
                "too many objects in schema: exceeds {MAX_LIST_TABLES}"
            )));
        }
        let (k, _) = entry?;
        out.push(k.value().to_string());
    }
    Ok(out)
}

/// SCHEMA `schema_id` に属するオブジェクトを種別ごとに列挙する（`DROP SCHEMA ... CASCADE` の根集合。
/// 設計記録 D8）。走査の形は [`schema_has_objects_in_txn`] と同じ（カタログ表は `#<id>.` 接頭辞の範囲、
/// SEQUENCE はキー第 1 要素 `#<id>` のタプル範囲）。各種別は [`MAX_LIST_TABLES`] 件で打ち切る。
pub(crate) fn enumerate_schema_objects_in_txn<R: ReadSource>(
    src: &R,
    schema_id: u64,
) -> Result<SchemaObjects> {
    enumerate_schema_objects_with(src, schema_id, None)
}

/// [`enumerate_schema_objects_in_txn`] の本体。`site` が `Some` なら SEQUENCE の走査ループで、その名前の確認点が
/// 文の期限・切断検出を確認する（Issue #3707。共有 write txn の `DROP SCHEMA ... CASCADE` が使う。他は `None`）。
fn enumerate_schema_objects_with<R: ReadSource>(
    src: &R,
    schema_id: u64,
    site: Option<&'static str>,
) -> Result<SchemaObjects> {
    let start = RelationKey::schema_prefix(schema_id);
    let end = RelationKey::schema_prefix_end(schema_id);
    let mut objects = SchemaObjects {
        tables: str_keys_in_range(src, CATALOG_TABLE, &start, &end)?,
        views: str_keys_in_range(src, VIEWS_TABLE, &start, &end)?,
        matviews: str_keys_in_range(
            src,
            super::materialized::MATERIALIZED_VIEWS_TABLE,
            &start,
            &end,
        )?,
        indexes: str_keys_in_range(src, INDEX_CATALOG_TABLE, &start, &end)?,
        enum_types: str_keys_in_range(src, ENUM_TYPES_TABLE, &start, &end)?,
        ..SchemaObjects::default()
    };
    let seq_key = sequence_schema_key(schema_id);
    match src.open_table(super::sequence::SEQUENCES_TABLE) {
        Ok(seqs) => {
            for entry in seqs.range((seq_key.as_str(), "")..)? {
                if let Some(site) = site {
                    crate::interrupt::check_reason_at(site).map_err(CatalogError::Interrupted)?;
                }
                let (k, _) = entry?;
                let (schema, name) = k.value();
                if schema != seq_key {
                    break;
                }
                if objects.sequences.len() >= MAX_LIST_TABLES {
                    return Err(CatalogError::Invalid(format!(
                        "too many objects in schema: exceeds {MAX_LIST_TABLES}"
                    )));
                }
                objects
                    .sequences
                    .push(super::sequence::sequence_entry_name((schema, name)));
            }
        }
        Err(redb::TableError::TableDoesNotExist(_)) => {}
        Err(e) => return Err(e.into()),
    }
    Ok(objects)
}

/// SCHEMA `schema_id` 配下の relation（表・ビュー・matview）のキーを列挙する（`GRANT ... ON ALL TABLES IN
/// SCHEMA` の展開元。Issue #2234）。SEQUENCE・索引・型は含めない（PostgreSQL の `ALL TABLES` と同じ）。
/// 呼び出し元の write txn のスナップショットで走査するため、「実行時点で既にあるもの」だけを返す。各種別は
/// [`MAX_LIST_TABLES`] 件で打ち切り（超過は `Invalid`）、重複は除く。
pub(crate) fn schema_relation_keys_in_txn<R: ReadSource>(
    src: &R,
    schema_id: u64,
) -> Result<Vec<String>> {
    let start = RelationKey::schema_prefix(schema_id);
    let end = RelationKey::schema_prefix_end(schema_id);
    let mut out: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for def in [
        CATALOG_TABLE,
        VIEWS_TABLE,
        super::materialized::MATERIALIZED_VIEWS_TABLE,
    ] {
        for key in str_keys_in_range(src, def, &start, &end)? {
            if seen.insert(key.clone()) {
                out.push(key);
            }
        }
    }
    Ok(out)
}

/// `CREATE SCHEMA` の writer を取る前の静的検査（識別子 → 予約名。DB を読まない。Issue #3315）。
/// autocommit と Tx 内の両方が writer 取得（`55P03`・Failed Tx の writer 保持）より前に呼ぶ。
pub(crate) fn precheck_create_schema(tenant_id: &str, name: &str) -> Result<()> {
    validate_tenant_id(tenant_id)?;
    validate_identifier(name)?;
    if is_reserved_schema_name(name) {
        return Err(CatalogError::ReservedSchemaName(name.to_string()));
    }
    Ok(())
}

/// `DROP SCHEMA`・`ALTER SCHEMA RENAME` の旧名について、writer を取る前の静的検査（識別子 → 組み込み名）。
/// `new` は `ALTER SCHEMA` の新名（識別子だけ検査する）。
pub(crate) fn precheck_schema_name_change(
    tenant_id: &str,
    old: &str,
    new: Option<&str>,
) -> Result<()> {
    validate_tenant_id(tenant_id)?;
    validate_identifier(old)?;
    if let Some(new) = new {
        validate_identifier(new)?;
    }
    if is_builtin_schema_name(old) {
        return Err(CatalogError::BuiltinSchema(old.to_string()));
    }
    Ok(())
}

/// 組み込み SCHEMA 名、または `tenant_id` に同名の SCHEMA が既にあるか（write txn 内の 1 回の get）。
fn schema_name_taken_in_txn(
    write_txn: &redb::WriteTransaction,
    tenant_id: &str,
    name: &str,
) -> Result<bool> {
    Ok(is_builtin_schema_name(name) || schema_id_in_txn(write_txn, tenant_id, name)?.is_some())
}

/// SCHEMA を作る write txn 内本体（識別子・予約名の再検証 → 組み込み名・同名の既存 `SchemaAlreadyExists` →
/// 件数上限 `ViewLimitExceeded` → ID 払い出しと保存 → OID の付与 → 所有者・既定 ACL の記録。begin・commit を含まない）。
/// 払い出した内部 ID を返す。`Err` の場合は呼び出し側が txn を破棄する。`Storage::create_schema_with_limit`
/// と、SCHEMA と全要素を 1 回の commit で作る要素つき `CREATE SCHEMA`（`core::schema_elements`。Issue #3286）が
/// 共有する。照会は `(tenant_id, name)` だけで、他テナントの SCHEMA は見えない。
pub(crate) fn create_schema_in_txn(
    write_txn: &redb::WriteTransaction,
    tenant_id: &str,
    name: &str,
    max_schemas: usize,
    owner: Option<u64>,
) -> Result<u64> {
    validate_tenant_id(tenant_id)?;
    validate_identifier(name)?;
    if is_reserved_schema_name(name) {
        return Err(CatalogError::ReservedSchemaName(name.to_string()));
    }
    if schema_name_taken_in_txn(write_txn, tenant_id, name)? {
        return Err(CatalogError::SchemaAlreadyExists(name.to_string()));
    }
    if count_schemas_capped(write_txn, tenant_id, max_schemas)? >= max_schemas {
        return Err(CatalogError::ViewLimitExceeded(
            "too many schemas".to_string(),
        ));
    }
    let id = allocate_schema_id_in_txn(write_txn)?;
    {
        let mut table = write_txn.open_table_logged(SCHEMAS_TABLE)?;
        table.insert((tenant_id, name), encode_schema_def(id).as_slice())?;
    }
    // SCHEMA 自体の OID。guard の無い直接呼び出しでは何もしない。
    super::oid_ddl::register_tenant_object_in_txn(
        write_txn,
        tenant_id,
        OidObjectKind::Schema,
        &super::oid_ddl::schema_ledger_key(id)?,
    )?;
    if let Some(owner) = owner {
        super::privilege::owner::set_owner_in_txn(
            write_txn,
            tenant_id,
            &super::privilege::PrivilegeObject::Schema(id),
            owner,
        )?;
        // 所有者（作成者）の `SCHEMAS` の既定権限を同じ txn で初期 ACL へ適用する（Issue #2237）。
        super::privilege::default_acl::apply_default_acl_to_schema_in_txn(
            write_txn, tenant_id, owner, id,
        )?;
    }
    Ok(id)
}

/// [`Storage::create_schema_owned`] の write txn 内本体（begin・commit を含まない。Issue #3315）。判定順は
/// 識別子 → 予約名（`IF NOT EXISTS` より先。`42939`）→ 組み込み名・同名の既存（`IF NOT EXISTS` なら
/// `AlreadyExists` の no-op、無ければ `SchemaAlreadyExists`）→ 件数上限 → ID 払い出しと保存。`AlreadyExists`
/// のときは何も書いていない。明示・暗黙 Tx の `CREATE SCHEMA`（SQL-80）と autocommit が共有する。
pub(crate) fn create_schema_if_absent_in_txn(
    write_txn: &redb::WriteTransaction,
    tenant_id: &str,
    name: &str,
    if_not_exists: bool,
    max_schemas: usize,
    owner: Option<u64>,
) -> Result<CreateSchemaResult> {
    validate_tenant_id(tenant_id)?;
    validate_identifier(name)?;
    if is_reserved_schema_name(name) {
        return Err(CatalogError::ReservedSchemaName(name.to_string()));
    }
    if if_not_exists && schema_name_taken_in_txn(write_txn, tenant_id, name)? {
        return Ok(CreateSchemaResult::AlreadyExists);
    }
    create_schema_in_txn(write_txn, tenant_id, name, max_schemas, owner)?;
    Ok(CreateSchemaResult::Created)
}

/// [`Storage::drop_schema_gated`] の write txn 内本体（begin・commit を含まない。Issue #3315）。
/// 所有者検査は存在判定の直後・空判定より前に write txn 上で行う。`NotFoundSkipped` のときは何も書いていない。
/// 占有の前の事前判定（Issue #4675）も同じ本体を通り、最初の書き込みの手前で止まる。
pub(crate) fn drop_schema_gated_in_txn(
    stage: &CatalogStage<'_>,
    tenant_id: &str,
    name: &str,
    if_exists: bool,
    gate: OwnerGate,
) -> Result<DropSchemaResult> {
    validate_tenant_id(tenant_id)?;
    validate_identifier(name)?;
    if is_builtin_schema_name(name) {
        return Err(CatalogError::BuiltinSchema(name.to_string()));
    }
    let Some(id) = schema_id_in_txn(stage, tenant_id, name)? else {
        return if if_exists {
            Ok(DropSchemaResult::NotFoundSkipped)
        } else {
            Err(CatalogError::SchemaNotFound(name.to_string()))
        };
    };
    gate.check(stage, tenant_id, &PrivilegeObject::Schema(id))?;
    if schema_has_objects_in_txn(stage, tenant_id, id)? {
        return Err(CatalogError::DependentObjectsStillExist(name.to_string()));
    }
    let write_txn = stage.writer()?;
    {
        let mut table = write_txn.open_table_logged(SCHEMAS_TABLE)?;
        table.remove((tenant_id, name))?;
    }
    super::oid_ddl::forget_tenant_object_in_txn(
        write_txn,
        tenant_id,
        OidObjectKind::Schema,
        &super::oid_ddl::schema_ledger_key(id)?,
    )?;
    remove_owner_in_txn(write_txn, tenant_id, &PrivilegeObject::Schema(id))?;
    // SCHEMA 単位の ACL 行を同じ txn で掃除する（残ると `DROP ROLE` が `2BP01` で永久に拒否される。#2234）。
    super::privilege::remove_schema_acl_in_txn(write_txn, tenant_id, id)?;
    // この SCHEMA 向けの既定権限（`ALTER DEFAULT PRIVILEGES ... IN SCHEMA`）も同じ txn で消す（#2237）。
    super::privilege::default_acl::remove_schema_default_acl_in_txn(write_txn, tenant_id, id)?;
    Ok(DropSchemaResult::Dropped)
}

/// [`Storage::rename_schema_gated`] の write txn 内本体（begin・commit を含まない。Issue #3315）。
pub(crate) fn rename_schema_gated_in_txn(
    stage: &CatalogStage<'_>,
    tenant_id: &str,
    old: &str,
    new: &str,
    gate: OwnerGate,
) -> Result<()> {
    validate_tenant_id(tenant_id)?;
    validate_identifier(old)?;
    validate_identifier(new)?;
    if is_builtin_schema_name(old) {
        return Err(CatalogError::BuiltinSchema(old.to_string()));
    }
    let Some(id) = schema_id_in_txn(stage, tenant_id, old)? else {
        return Err(CatalogError::SchemaNotFound(old.to_string()));
    };
    gate.check(stage, tenant_id, &PrivilegeObject::Schema(id))?;
    if is_builtin_schema_name(new) || schema_id_in_txn(stage, tenant_id, new)?.is_some() {
        return Err(CatalogError::SchemaAlreadyExists(new.to_string()));
    }
    if is_reserved_schema_name(new) {
        return Err(CatalogError::ReservedSchemaName(new.to_string()));
    }
    let write_txn = stage.writer()?;
    let mut table = write_txn.open_table_logged(SCHEMAS_TABLE)?;
    table.remove((tenant_id, old))?;
    table.insert((tenant_id, new), encode_schema_def(id).as_slice())?;
    Ok(())
}

impl Storage {
    /// `tenant_id` に SCHEMA `name` を作る。判定順は識別子 → 予約名（`IF NOT EXISTS` より先。
    /// `42939`）→ 組み込み名・同名の既存（`IF NOT EXISTS` なら成功の no-op、無ければ
    /// `SchemaAlreadyExists`）→ 件数上限 → ID 払い出しと保存を同一 write txn・1 回の commit で行う。
    /// `sql::ddl::execute_create_schema` から呼ばれる（権限ゲート通過後）。
    pub(crate) fn create_schema(
        &self,
        tenant_id: &str,
        name: &str,
        if_not_exists: bool,
    ) -> Result<CreateSchemaResult> {
        self.create_schema_owned(tenant_id, name, if_not_exists, None)
    }

    /// [`Self::create_schema`] に所有者の記録を足したもの（Issue #2236）。`owner` が `Some` なら、新規作成時に
    /// 同じ write txn でそのロールを所有者として記録する（`IF NOT EXISTS` で既存のときは何も書かない）。
    pub(crate) fn create_schema_owned(
        &self,
        tenant_id: &str,
        name: &str,
        if_not_exists: bool,
        owner: Option<u64>,
    ) -> Result<CreateSchemaResult> {
        self.create_schema_with_limit(
            tenant_id,
            name,
            if_not_exists,
            MAX_SCHEMAS_PER_TENANT,
            owner,
        )
    }

    /// [`Self::create_schema`] の本体（件数上限を引数にしてテストで小さい値を注入する）。
    fn create_schema_with_limit(
        &self,
        tenant_id: &str,
        name: &str,
        if_not_exists: bool,
        max_schemas: usize,
        owner: Option<u64>,
    ) -> Result<CreateSchemaResult> {
        // writer を取る前に静的検査を行う（拒否が writer 競合 `55P03` に化けない）。
        precheck_create_schema(tenant_id, name)?;
        let write_txn = self
            .begin_write_txn_for(WriterUse::Statement)
            .map_err(super::convert_storage_error)?;
        let result = create_schema_if_absent_in_txn(
            &write_txn,
            tenant_id,
            name,
            if_not_exists,
            max_schemas,
            owner,
        )?;
        // `IF NOT EXISTS` の no-op は commit せず返す（txn は破棄される）。
        if result == CreateSchemaResult::Created {
            crate::recovery::commit_boundary::commit(write_txn)
                .map_err(super::convert_storage_error)?;
        }
        Ok(result)
    }

    /// `tenant_id` の SCHEMA `name` を削除する（`RESTRICT`）。判定順は識別子 → 組み込み名
    /// （`IF EXISTS` でも `BuiltinSchema`）→ 存在（`(tenant_id, name)` の 1 回 get。他テナントの
    /// 同名は存在しない名前と同じ `SchemaNotFound`）→ 空判定（`DependentObjectsStillExist`。
    /// 名前を含めない）→ 削除。ID カウンタは巻き戻さない。
    /// `sql::ddl::execute_drop_schema` から呼ばれる（権限ゲート通過後）。
    pub(crate) fn drop_schema(
        &self,
        tenant_id: &str,
        name: &str,
        if_exists: bool,
    ) -> Result<DropSchemaResult> {
        self.drop_schema_gated(tenant_id, name, if_exists, OwnerGate::Skip)
    }

    /// [`Self::drop_schema`] に所有者検査（Issue #2236）を足したもの。検査は存在判定の直後・空判定より前に
    /// 同じ write txn で行う（所有者でない主体に SCHEMA の中身の有無を示さない）。
    pub(crate) fn drop_schema_gated(
        &self,
        tenant_id: &str,
        name: &str,
        if_exists: bool,
        gate: OwnerGate,
    ) -> Result<DropSchemaResult> {
        precheck_schema_name_change(tenant_id, name, None)?;
        let write_txn = self
            .begin_write_txn_for(WriterUse::Statement)
            .map_err(super::convert_storage_error)?;
        let result = drop_schema_gated_in_txn(
            &CatalogStage::Write(&write_txn),
            tenant_id,
            name,
            if_exists,
            gate,
        )?;
        if result == DropSchemaResult::Dropped {
            crate::recovery::commit_boundary::commit(write_txn)
                .map_err(super::convert_storage_error)?;
        }
        Ok(result)
    }

    /// `tenant_id` の SCHEMA `name` を `CASCADE` で削除する（TABLE-27・Issue #1717、設計記録 D8）。
    /// 判定順は [`Self::drop_schema`] の存在判定まで同じ。以降は**単一の write txn・1 回の commit**で、
    /// (1) SCHEMA 配下の表・ビューを根として外部の依存（別 SCHEMA のビュー・外部キー。public からの
    /// 依存は D7 で存在しない）を既存の依存列挙で求めて先に削除 → (2) 配下の matview・ビュー（キー昇順）→
    /// (3) 配下の表（既存の `DROP TABLE ... CASCADE` 本体。索引宣言・行ストア・世代・台帳・キャッシュ
    /// 世代・所有 SEQUENCE を継承）→ (4) 残りの SEQUENCE（キー昇順）→ (4b) 配下の ENUM 型（キー昇順。型を使う列が
    /// SCHEMA の外に残っていれば何も消さず `DependentObjectsStillExist`。Issue #3288）→ (5) SCHEMA 行の順に消す。
    /// 依存を正確に判定できない場合・外部の表が配下の SEQUENCE を `DEFAULT nextval` で参照している
    /// 場合は `DependentObjectsStillExist`（不可逆な連鎖削除をしない。fail-closed）。ID カウンタは
    /// 巻き戻さない。`sql::ddl::execute_drop_schema` から呼ばれる（権限ゲート通過後）。
    pub(crate) fn drop_schema_cascade(
        &self,
        tenant_id: &str,
        name: &str,
        if_exists: bool,
    ) -> Result<DropSchemaResult> {
        self.drop_schema_cascade_gated(tenant_id, name, if_exists, OwnerGate::Skip)
    }

    /// [`Self::drop_schema_cascade`] に所有者検査（Issue #2236）を足したもの。所有者でも運用者権限が無い主体は、
    /// 配下に共有カタログの relation（表・ビュー・SEQUENCE）がある `CASCADE` を実行できない
    /// （[`CatalogError::NotObjectOwner`]。共有定義の削除は運用者権限。ADR D6・O13）。
    pub(crate) fn drop_schema_cascade_gated(
        &self,
        tenant_id: &str,
        name: &str,
        if_exists: bool,
        gate: OwnerGate,
    ) -> Result<DropSchemaResult> {
        validate_tenant_id(tenant_id)?;
        validate_identifier(name)?;
        if is_builtin_schema_name(name) {
            return Err(CatalogError::BuiltinSchema(name.to_string()));
        }
        let write_txn = self
            .begin_write_txn_for(WriterUse::Statement)
            .map_err(super::convert_storage_error)?;
        let dropped_sequence_ids = match self.drop_schema_cascade_gated_in_txn(
            &CatalogStage::Write(&write_txn),
            tenant_id,
            name,
            if_exists,
            gate,
            CascadeMode {
                matviews: MatviewCascade::Drop,
                interruptible: false,
            },
        )? {
            DropSchemaCascade::NotFoundSkipped => return Ok(DropSchemaResult::NotFoundSkipped),
            DropSchemaCascade::Dropped { sequence_ids } => sequence_ids,
            // `MatviewCascade::Drop` では返らない。万一来たら何も書かずに拒否する（fail-closed）。
            DropSchemaCascade::MatviewBlocked => {
                return Err(CatalogError::DependentObjectsStillExist(name.to_string()))
            }
        };
        let allocator = self.sequence_allocator();
        crate::recovery::commit_boundary::commit_and_finish(write_txn, (), |()| {
            for id in &dropped_sequence_ids {
                allocator.evict_dropped(*id);
            }
            // CASCADE が配下の関数行も消すため、commit 成功後に UDF カタログの世代を進める
            // （他セッションの refresh が検知する。SQL-66・#1921）。
            self.bump_function_generation(tenant_id);
            crate::recovery::commit_boundary::PostCommitResult::Ok
        })
        .map_err(super::convert_storage_error)?;
        Ok(DropSchemaResult::Dropped)
    }

    /// [`Self::drop_schema_cascade_gated`] の write txn 内本体（begin・commit・commit 後の副作用を含まない。
    /// Issue #3554）。明示・暗黙 Tx は共有 write txn を渡し、commit 成功後に配下 SEQUENCE のメモリ上の現在値の
    /// 破棄（`evict_dropped`）と UDF カタログの世代の更新を呼び出し側が行う。判定順・削除順は autocommit と同じ。
    /// `matviews` が [`MatviewCascade::Reject`] のとき、配下または依存の閉包に matview があれば**何も書かずに**
    /// [`DropSchemaCascade::MatviewBlocked`] を返す（Tx 内の matview の DROP は未対応。受け皿は #3555）。
    /// 所有者・権限の検査（`42501`）はその判定より前に行うため、権限の無い主体へ matview の有無を返さない。
    /// 世代キャッシュは lookup も insert もしない（write txn から読んだ内容を載せない。V4）。
    ///
    /// commit_log のフレームへの DDL 印（`note_ddl`。取り消せない）は、本体の途中では記録せず候補として集め、
    /// 自分の最後の書き込み（所有者行の削除）の後に 1 回だけ記録する（Issue #3707）。`interruptible` が真
    /// （共有 write txn の `DROP SCHEMA ... CASCADE`）なら、配下の走査・連鎖削除・表の削除・SEQUENCE・ENUM 型・
    /// 索引宣言・トリガ・関数の掃除の各ループで間引き付きの確認点が文の期限・切断検出を確認し、記録の直前に
    /// 間引きなしの最終確認（`ddl_final`）を 1 回だけ置く。中断は commit 前の `CatalogError::Interrupted`
    /// （Tx は Failed・フレームは不変）。偽（自動コミット）は従来どおり中断せず、確認なしで記録する。
    pub(crate) fn drop_schema_cascade_gated_in_txn(
        &self,
        stage: &CatalogStage<'_>,
        tenant_id: &str,
        name: &str,
        if_exists: bool,
        gate: OwnerGate,
        mode: CascadeMode,
    ) -> Result<DropSchemaCascade> {
        let CascadeMode {
            matviews,
            interruptible,
        } = mode;
        validate_tenant_id(tenant_id)?;
        validate_identifier(name)?;
        if is_builtin_schema_name(name) {
            return Err(CatalogError::BuiltinSchema(name.to_string()));
        }
        let Some(id) = schema_id_in_txn(stage, tenant_id, name)? else {
            return if if_exists {
                Ok(DropSchemaCascade::NotFoundSkipped)
            } else {
                Err(CatalogError::SchemaNotFound(name.to_string()))
            };
        };
        gate.check(stage, tenant_id, &PrivilegeObject::Schema(id))?;
        let objects = if interruptible {
            enumerate_schema_objects_with(stage, id, Some("schema_objects_scan"))?
        } else {
            enumerate_schema_objects_in_txn(stage, id)?
        };
        if gate != OwnerGate::Skip
            && (!objects.tables.is_empty()
                || !objects.views.is_empty()
                || !objects.matviews.is_empty()
                || !objects.sequences.is_empty()
                || !objects.enum_types.is_empty()
                || objects.unsupported_kinds)
        {
            return Err(CatalogError::NotObjectOwner);
        }
        if objects.unsupported_kinds {
            return Err(CatalogError::DependentObjectsStillExist(name.to_string()));
        }
        if matviews == MatviewCascade::Reject && !objects.matviews.is_empty() {
            return Ok(DropSchemaCascade::MatviewBlocked);
        }
        // 連鎖先の列挙は write txn を前提にする。ここから先で拒否されるのは所有者・運用者だけなので、
        // 占有の前の事前判定（Issue #4675）はここで止める。
        let write_txn = stage.writer()?;
        // (1) 外部の依存（根集合に含まれない依存側）を求めて先に削除する。
        let roots: Vec<super::dependency::DropTarget> = objects
            .tables
            .iter()
            .map(|t| super::dependency::DropTarget::Table(t.clone()))
            .chain(
                objects
                    .views
                    .iter()
                    .map(|v| super::dependency::DropTarget::View(v.clone())),
            )
            .chain(
                objects
                    .matviews
                    .iter()
                    .map(|m| super::dependency::DropTarget::MaterializedView(m.clone())),
            )
            .collect();
        let mut ddl_notes: Vec<String> = Vec::new();
        if !roots.is_empty() {
            let closure = super::dependency::enumerate_drop_dependents_with(
                write_txn,
                &roots,
                interruptible,
            )?;
            if closure.conservative {
                return Err(CatalogError::DependentObjectsStillExist(name.to_string()));
            }
            if matviews == MatviewCascade::Reject
                && closure.objects.iter().any(|o| {
                    matches!(
                        o,
                        super::dependency::DependentObject::MaterializedView { .. }
                    )
                })
            {
                return Ok(DropSchemaCascade::MatviewBlocked);
            }
            let (_, cascade_notes) =
                super::apply_cascaded_objects_in_txn(write_txn, closure.objects, interruptible)?;
            ddl_notes.extend(cascade_notes);
        }
        // (2) 配下の matview（キー昇順。実体・索引宣言・ACL・所有者まで同じ txn。Issue #3287）→ ビュー。
        for mv in &objects.matviews {
            if interruptible {
                crate::interrupt::check_reason_at("schema_drop_matviews")
                    .map_err(CatalogError::Interrupted)?;
            }
            super::materialized::drop_materialized_view_with(write_txn, mv, interruptible)?;
            ddl_notes.push(mv.clone());
            super::bump_table_generation_in_txn(write_txn, mv)?;
        }
        for view in &objects.views {
            if interruptible {
                crate::interrupt::check_reason_at("schema_drop_views")
                    .map_err(CatalogError::Interrupted)?;
            }
            super::drop_view_in_txn(write_txn, view, &mut ddl_notes, interruptible)?;
        }
        // (3) 配下の表（所有 SEQUENCE も道連れ）。
        let mut dropped_sequence_ids: Vec<u64> = Vec::new();
        if !objects.tables.is_empty() {
            let outcome = self.drop_tables_collecting_sequences(
                write_txn,
                &objects.tables,
                false,
                super::DropBehavior::Cascade,
                interruptible,
            )?;
            dropped_sequence_ids.extend(outcome.sequence_ids);
            ddl_notes.extend(outcome.ddl_notes);
        }
        // (4) 残りの SEQUENCE（表に所有されていないもの）。
        for seq in &objects.sequences {
            if interruptible {
                crate::interrupt::check_reason_at("schema_drop_sequences")
                    .map_err(CatalogError::Interrupted)?;
            }
            if super::sequence::sequence_exists_in_txn(write_txn, seq)? {
                let seq_id = if interruptible {
                    super::sequence::drop_sequence_interruptible_in_txn(write_txn, seq)?
                } else {
                    super::sequence::drop_sequence_in_txn(write_txn, seq)?
                };
                dropped_sequence_ids.push(seq_id);
            }
        }
        // (4b) 配下の ENUM 型（Issue #3288）。配下の表を落とした後の `CATALOG_TABLE` を 1 回だけ走査し、
        // 配下の型を参照する列（配列要素を含む）が SCHEMA の外に残っていれば、型を消さず txn ごと破棄する
        // （fail-closed。列の型が宙に浮くため）。残っていなければ型を内部キーの昇順で消す。
        if !objects.enum_types.is_empty() {
            super::drop_schema_enum_types_in_txn(write_txn, &objects.enum_types, interruptible)?;
        }
        // 配下に残った索引宣言（表を失った孤児。通常は無い）も消す。
        let prefix = RelationKey::schema_prefix(id);
        super::retain_index_defs_with(
            write_txn,
            |def| !def.name.starts_with(&prefix),
            interruptible.then_some(super::SCHEMA_DROP_RETAIN_SITES),
        )?;
        // TRIGGER（#1722）: 配下の関数を実行するトリガ（`public` 表のものを含む）を、関数を消す前に
        // 同じ txn で消す（消えた関数を参照する孤児定義を作らない。自テナントの定義に限る）。
        super::trigger::remove_triggers_with_function_prefix_with(
            write_txn,
            tenant_id,
            &prefix,
            interruptible,
        )?;
        // UDF（#1920）: 配下の関数行も同じ txn で消す（自テナント・自 SCHEMA の接頭辞に限る）。
        super::function::remove_functions_with_prefix_with(
            write_txn,
            tenant_id,
            &prefix,
            interruptible,
        )?;
        // 個々の削除で消し損ねた台帳の行を、配下の閉じた範囲だけ読んで消す（安全網）。
        super::oid_ddl::forget_schema_objects_in_txn(write_txn, id, interruptible)?;
        // (5) SCHEMA 行。
        {
            let mut table = write_txn.open_table_logged(SCHEMAS_TABLE)?;
            table.remove((tenant_id, name))?;
        }
        super::oid_ddl::forget_tenant_object_in_txn(
            write_txn,
            tenant_id,
            OidObjectKind::Schema,
            &super::oid_ddl::schema_ledger_key(id)?,
        )?;
        // SCHEMA 単位の ACL 行も同じ txn で掃除する（#2234）。
        super::privilege::remove_schema_acl_in_txn(write_txn, tenant_id, id)?;
        // この SCHEMA 向けの既定権限（`ALTER DEFAULT PRIVILEGES ... IN SCHEMA`）も同じ txn で消す（#2237）。
        super::privilege::default_acl::remove_schema_default_acl_in_txn(write_txn, tenant_id, id)?;
        remove_owner_in_txn(write_txn, tenant_id, &PrivilegeObject::Schema(id))?;
        // 最後の書き込みの後に DDL 印を 1 回だけ記録する（Issue #3707）。共有 write txn は記録の直前に
        // 間引きなしの最終確認を置き、中断した文がフレームに印を残さないようにする。
        if interruptible {
            super::confirm_ddl_records_then_note(write_txn, &ddl_notes)?;
        } else {
            super::apply_ddl_records(write_txn, &ddl_notes);
        }
        Ok(DropSchemaCascade::Dropped {
            sequence_ids: dropped_sequence_ids,
        })
    }

    /// `tenant_id` の SCHEMA `old` を `new` へ改名する（TABLE-27 のポインタ、Issue #1716）。
    /// オブジェクトは内部 ID 経由で格納されるため、`schemas` 表の 1 行の付け替え（内部 ID は不変）
    /// だけで中のオブジェクトが追随する。判定順は識別子 → 旧名が組み込み名（`BuiltinSchema`）→
    /// 旧名の存在（`(tenant_id, old)` の 1 回 get。他テナントの同名は不在と同じ `SchemaNotFound`）→
    /// 新名が組み込み名・既存（`SchemaAlreadyExists`。同名への改名を含む）→ 新名が予約名
    /// （`ReservedSchemaName`）→ 付け替えを 1 回の commit で行う。
    /// `sql::ddl::execute_alter_schema` から呼ばれる（権限ゲート通過後）。
    pub(crate) fn rename_schema(&self, tenant_id: &str, old: &str, new: &str) -> Result<()> {
        self.rename_schema_gated(tenant_id, old, new, OwnerGate::Skip)
    }

    /// [`Self::rename_schema`] に所有者検査（Issue #2236）を足したもの（検査は旧名の解決の直後）。
    pub(crate) fn rename_schema_gated(
        &self,
        tenant_id: &str,
        old: &str,
        new: &str,
        gate: OwnerGate,
    ) -> Result<()> {
        precheck_schema_name_change(tenant_id, old, Some(new))?;
        let write_txn = self
            .begin_write_txn_for(WriterUse::Statement)
            .map_err(super::convert_storage_error)?;
        rename_schema_gated_in_txn(&CatalogStage::Write(&write_txn), tenant_id, old, new, gate)?;
        crate::recovery::commit_boundary::commit(write_txn)
            .map_err(super::convert_storage_error)?;
        Ok(())
    }

    /// `(tenant_id, name)` の SCHEMA の内部 ID（`ALTER TABLE SET SCHEMA` の移動先解決用。読み取り専用）。
    pub(crate) fn schema_id(&self, tenant_id: &str, name: &str) -> Result<Option<u64>> {
        let rt = self.db().begin_read()?;
        schema_id_in_txn(&rt, tenant_id, name)
    }

    /// `tenant_id` の SCHEMA の `内部 ID → 名前` 対応（エラー文言・EXPLAIN の表示変換用。読み取り専用。
    /// 件数は [`MAX_SCHEMAS_PER_TENANT`] で打ち切る）。逆引き表を新設しない（格納形式を増やさない）
    /// ため、冷えた経路（内部キーが利用者向けの文字列へ出る場合）だけが呼ぶ。
    pub(crate) fn schema_names_for_tenant(
        &self,
        tenant_id: &str,
    ) -> Result<std::collections::BTreeMap<u64, String>> {
        let rt = self.db().begin_read()?;
        schema_names_for_tenant_in_txn(&rt, tenant_id)
    }
}

/// [`Storage::schema_names_for_tenant`] の本体。`(tenant_id, "")..` の範囲走査で、他テナントの行には
/// 構造上触れない。
pub(crate) fn schema_names_for_tenant_in_txn<R: ReadSource>(
    src: &R,
    tenant_id: &str,
) -> Result<std::collections::BTreeMap<u64, String>> {
    let mut out = std::collections::BTreeMap::new();
    let table = match src.open_table(SCHEMAS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(out),
        Err(e) => return Err(e.into()),
    };
    for entry in table.range((tenant_id, "")..)? {
        let (k, v) = entry?;
        let (tenant, name) = k.value();
        if tenant != tenant_id || out.len() >= MAX_SCHEMAS_PER_TENANT {
            break;
        }
        out.insert(decode_schema_def(v.value())?, name.to_string());
    }
    Ok(out)
}

/// `tenant_id` の SCHEMA のうち、`wanted` に含まれる ID だけを集めて返す（生存確認用。名前は複製しない）。
/// 走査は [`schema_names_for_tenant_in_txn`] と同じ範囲・同じ [`MAX_SCHEMAS_PER_TENANT`] 打ち切りで、
/// `wanted` がすべて見つかった時点で止める。`recheck_prepared_schema_usage` が、ACL 判定と同じ読み取り
/// スナップショット上で参照先の生存を確かめるために呼ぶ（Issue #3532）。
pub(crate) fn alive_schema_ids_in_txn<R: ReadSource>(
    src: &R,
    tenant_id: &str,
    wanted: &[u64],
) -> Result<std::collections::BTreeSet<u64>> {
    let mut found = std::collections::BTreeSet::new();
    // 照合は集合で行い、走査の比較回数を SCHEMA 件数 × 参照先件数にしない。
    let want: std::collections::BTreeSet<u64> = wanted.iter().copied().collect();
    if want.is_empty() {
        return Ok(found);
    }
    let table = match src.open_table(SCHEMAS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(found),
        Err(e) => return Err(e.into()),
    };
    for (scanned, entry) in table.range((tenant_id, "")..)?.enumerate() {
        let (k, v) = entry?;
        let (tenant, _) = k.value();
        if tenant != tenant_id || scanned >= MAX_SCHEMAS_PER_TENANT {
            break;
        }
        let id = decode_schema_def(v.value())?;
        if want.contains(&id) {
            found.insert(id);
            if found.len() >= want.len() {
                break;
            }
        }
    }
    Ok(found)
}

/// `tenant_id` の形状検査（空は拒否。形式の詳細検証は `PolicyContext` が担うため多層防御の下限）。
fn validate_tenant_id(tenant_id: &str) -> Result<()> {
    if tenant_id.is_empty() {
        return Err(CatalogError::Invalid("tenant id is empty".to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use redb::ReadableDatabase;

    fn tmp_storage(label: &str) -> (Storage, crate::test_util::temp_db::CleanupGuard) {
        let path = crate::test_util::temp_db::unique_db_path(label);
        let guard = crate::test_util::temp_db::CleanupGuard(path.clone());
        (Storage::open(&path).expect("open storage"), guard)
    }

    #[test]
    fn blob_roundtrip_and_corruption_is_fail_closed() {
        let b = encode_schema_def(7);
        assert_eq!(decode_schema_def(&b).expect("decode"), 7);
        for bad in [
            vec![],
            b[..9].to_vec(),
            [b.as_slice(), &[0]].concat(),
            {
                let mut x = b;
                x[0] = 2;
                x.to_vec()
            },
            {
                let mut x = b;
                x[9] = 1;
                x.to_vec()
            },
            encode_schema_def(0).to_vec(),
        ] {
            assert!(matches!(
                decode_schema_def(&bad),
                Err(CatalogError::CorruptSchema(_))
            ));
        }
    }

    #[test]
    fn relation_key_roundtrip_and_rejections() {
        let public = RelationKey::parse("users").expect("public");
        assert_eq!(public, RelationKey::Public("users".to_string()));
        assert_eq!(public.encode(), "users");
        let k = RelationKey::parse("#12.t_1").expect("in schema");
        assert_eq!(
            k,
            RelationKey::InSchema {
                schema_id: 12,
                name: "t_1".to_string()
            }
        );
        assert_eq!(k.encode(), "#12.t_1");
        for bad in [
            "#01.t",
            "#0.t",
            "#.t",
            "#1",
            "#1.",
            "#1.1a",
            "#18446744073709551616.t",
            "#-1.t",
            "#1.a.b",
            "#+1.t",
            "",
            "1a",
            "a.b",
        ] {
            assert!(RelationKey::parse(bad).is_err(), "{bad:?} must be rejected");
        }
        assert!(RelationKey::parse("#18446744073709551615.t").is_ok());
    }

    /// `SET SCHEMA` の所有判定（`strip_prefix(schema_prefix(id))`）は接頭辞に `.` を含むため、
    /// スキーマ 1 の判定が `#12.`・`#10.` 配下のキーを自分のものと誤認しない（Issue #3198 の回帰）。
    #[test]
    fn schema_prefix_strip_does_not_match_longer_ids() {
        let p = RelationKey::schema_prefix(1);
        assert_eq!("#1.idx".strip_prefix(p.as_str()), Some("idx"));
        assert_eq!("#12.idx".strip_prefix(p.as_str()), None);
        assert_eq!("#10.seq".strip_prefix(p.as_str()), None);
        assert_eq!("#123.seq".strip_prefix(p.as_str()), None);
    }

    #[test]
    fn schema_prefix_range_excludes_longer_ids() {
        let start = RelationKey::schema_prefix(1);
        let end = RelationKey::schema_prefix_end(1);
        assert!(start.as_str() <= "#1.x" && "#1.x" < end.as_str());
        assert!(!("#12.x" >= start.as_str() && "#12.x" < end.as_str()));
        assert!(!("#10.x" >= start.as_str() && "#10.x" < end.as_str()));
    }

    #[test]
    fn name_classification_is_case_insensitive() {
        for n in ["pg_x", "PG_x", "Pg_catalog", "pg_"] {
            assert!(is_reserved_schema_name(n), "{n}");
        }
        for n in ["pgx", "p", "xpg_", "é"] {
            assert!(!is_reserved_schema_name(n), "{n}");
        }
        for n in ["public", "PUBLIC", "pg_catalog", "Information_Schema"] {
            assert!(is_builtin_schema_name(n), "{n}");
        }
        assert!(!is_builtin_schema_name("publicx"));
    }

    #[test]
    fn schema_tables_are_created_lazily() {
        let (s, _g) = tmp_storage("ns-lazy");
        let names = |s: &Storage| {
            use redb::TableHandle;
            let rt = s.db().begin_read().expect("read");
            rt.list_tables()
                .expect("list")
                .map(|h| h.name().to_string())
                .collect::<Vec<_>>()
        };
        assert!(!names(&s).iter().any(|n| n.starts_with("schema")));
        // 不在の DROP IF EXISTS と重複 no-op は表を作らない。
        assert_eq!(
            s.drop_schema("alice", "x", true).expect("drop"),
            DropSchemaResult::NotFoundSkipped
        );
        assert!(!names(&s).iter().any(|n| n.starts_with("schema")));
        s.create_schema("alice", "x", false).expect("create");
        assert!(names(&s).contains(&"schemas".to_string()));
    }

    #[test]
    fn create_and_drop_are_tenant_scoped() {
        let (s, _g) = tmp_storage("ns-tenant");
        assert_eq!(
            s.create_schema("alice", "s", false).expect("a"),
            CreateSchemaResult::Created
        );
        assert_eq!(
            s.create_schema("bob", "s", false).expect("b"),
            CreateSchemaResult::Created
        );
        assert!(matches!(
            s.create_schema("alice", "s", false),
            Err(CatalogError::SchemaAlreadyExists(_))
        ));
        assert_eq!(
            s.create_schema("alice", "s", true).expect("noop"),
            CreateSchemaResult::AlreadyExists
        );
        let a = s.schema_id("alice", "s").expect("id").expect("some");
        let b = s.schema_id("bob", "s").expect("id").expect("some");
        assert_ne!(a, b);
        assert_eq!(
            s.drop_schema("bob", "s", false).expect("drop"),
            DropSchemaResult::Dropped
        );
        assert!(matches!(
            s.drop_schema("bob", "s", false),
            Err(CatalogError::SchemaNotFound(_))
        ));
        assert!(s.schema_id("alice", "s").expect("id").is_some());
        // 作り直しても ID は再利用されない。
        s.create_schema("bob", "s", false).expect("recreate");
        let b2 = s.schema_id("bob", "s").expect("id").expect("some");
        assert!(b2 > b && b2 > a);
    }

    #[test]
    fn reserved_and_builtin_names_are_rejected_before_if_not_exists() {
        let (s, _g) = tmp_storage("ns-reserved");
        for n in ["pg_x", "PG_X", "pg_catalog"] {
            for ine in [false, true] {
                assert!(matches!(
                    s.create_schema("alice", n, ine),
                    Err(CatalogError::ReservedSchemaName(_))
                ));
            }
        }
        assert!(matches!(
            s.create_schema("alice", "public", false),
            Err(CatalogError::SchemaAlreadyExists(_))
        ));
        assert_eq!(
            s.create_schema("alice", "public", true).expect("noop"),
            CreateSchemaResult::AlreadyExists
        );
        assert!(matches!(
            s.create_schema("alice", "information_schema", false),
            Err(CatalogError::SchemaAlreadyExists(_))
        ));
        for ie in [false, true] {
            for n in ["public", "pg_catalog", "information_schema"] {
                assert!(matches!(
                    s.drop_schema("alice", n, ie),
                    Err(CatalogError::BuiltinSchema(_))
                ));
            }
        }
    }

    #[test]
    fn rename_keeps_internal_id_and_objects_follow() {
        let (s, _g) = tmp_storage("ns-rename");
        s.create_schema("alice", "a", false).expect("a");
        s.create_schema("bob", "a", false).expect("bob a");
        let id = s.schema_id("alice", "a").expect("id").expect("some");
        let bob_id = s.schema_id("bob", "a").expect("id").expect("some");
        // 中身（表）を内部 ID キーで直接置き、改名後も DROP が依存で拒否されること。
        {
            let w = s.begin_write_txn().expect("w");
            {
                let mut t = w.open_table(CATALOG_TABLE).expect("t");
                t.insert(format!("#{id}.x").as_str(), [0u8].as_slice())
                    .expect("ins");
            }
            crate::recovery::commit_boundary::commit(w).expect("commit");
        }
        s.rename_schema("alice", "a", "b").expect("rename");
        assert_eq!(s.schema_id("alice", "b").expect("id"), Some(id));
        assert_eq!(s.schema_id("alice", "a").expect("id"), None);
        assert_eq!(s.schema_id("bob", "a").expect("id"), Some(bob_id));
        assert!(matches!(
            s.drop_schema("alice", "b", false),
            Err(CatalogError::DependentObjectsStillExist(_))
        ));
    }

    #[test]
    fn rename_rejections_leave_catalog_unchanged() {
        let (s, _g) = tmp_storage("ns-rename-rej");
        // SCHEMA 未使用の DB では表を作らない。
        assert!(matches!(
            s.rename_schema("alice", "a", "b"),
            Err(CatalogError::SchemaNotFound(_))
        ));
        s.create_schema("alice", "a", false).expect("a");
        s.create_schema("alice", "c", false).expect("c");
        s.create_schema("bob", "only_bob", false).expect("bob");
        let id = s.schema_id("alice", "a").expect("id");
        for old in ["public", "PUBLIC", "pg_catalog", "information_schema"] {
            assert!(matches!(
                s.rename_schema("alice", old, "z"),
                Err(CatalogError::BuiltinSchema(_))
            ));
        }
        assert!(matches!(
            s.rename_schema("alice", "only_bob", "z"),
            Err(CatalogError::SchemaNotFound(_))
        ));
        for new in ["c", "a", "public", "information_schema"] {
            assert!(matches!(
                s.rename_schema("alice", "a", new),
                Err(CatalogError::SchemaAlreadyExists(_))
            ));
        }
        for new in ["pg_x", "PG_X"] {
            assert!(matches!(
                s.rename_schema("alice", "a", new),
                Err(CatalogError::ReservedSchemaName(_))
            ));
        }
        assert_eq!(s.schema_id("alice", "a").expect("id"), id);
        assert!(s.schema_id("alice", "z").expect("id").is_none());
    }

    #[test]
    fn per_tenant_limit_is_enforced() {
        let (s, _g) = tmp_storage("ns-limit");
        s.create_schema_with_limit("alice", "a", false, 2, None)
            .expect("1");
        s.create_schema_with_limit("alice", "b", false, 2, None)
            .expect("2");
        assert!(matches!(
            s.create_schema_with_limit("alice", "c", false, 2, None),
            Err(CatalogError::ViewLimitExceeded(_))
        ));
        // 他テナントの件数は数えない。
        s.create_schema_with_limit("bob", "a", false, 2, None)
            .expect("bob");
    }

    /// 各カタログ表の `#<id>.x` キーと sequences の `("#<id>", "s")` を手で書き、DROP が拒否
    /// されること、隣接 ID の種は空と判定されることを確かめる（DDL では tenant SCHEMA の中に
    /// オブジェクトを作れないため直接書く。設計記録 D8）。
    #[test]
    fn drop_refuses_non_empty_schema_for_every_catalog() {
        for kind in 0..6 {
            let (s, _g) = tmp_storage(&format!("ns-nonempty-{kind}"));
            s.create_schema("alice", "s", false).expect("create");
            let id = s.schema_id("alice", "s").expect("id").expect("some");
            let put = |id: u64| {
                let txn = s.begin_write_txn().expect("txn");
                let key = format!("#{id}.x");
                match kind {
                    0 => {
                        txn.open_table(CATALOG_TABLE)
                            .expect("t")
                            .insert(key.as_str(), [0u8].as_slice())
                            .expect("i");
                    }
                    1 => {
                        txn.open_table(VIEWS_TABLE)
                            .expect("t")
                            .insert(key.as_str(), [0u8].as_slice())
                            .expect("i");
                    }
                    2 => {
                        txn.open_table(INDEX_CATALOG_TABLE)
                            .expect("t")
                            .insert(key.as_str(), [0u8].as_slice())
                            .expect("i");
                    }
                    3 => {
                        txn.open_table(super::super::materialized::MATERIALIZED_VIEWS_TABLE)
                            .expect("t")
                            .insert(key.as_str(), [0u8].as_slice())
                            .expect("i");
                    }
                    4 => {
                        txn.open_table(ENUM_TYPES_TABLE)
                            .expect("t")
                            .insert(key.as_str(), [0u8].as_slice())
                            .expect("i");
                    }
                    _ => {
                        txn.open_table(super::super::sequence::SEQUENCES_TABLE)
                            .expect("t")
                            .insert((format!("#{id}").as_str(), "s"), [0u8].as_slice())
                            .expect("i");
                    }
                }
                crate::recovery::commit_boundary::commit(txn).expect("commit");
            };
            // 隣接 ID（10 倍・桁違い）の種は空と判定される。
            put(id + 10);
            put(id * 10 + 1);
            assert_eq!(
                s.drop_schema("alice", "s", false).expect("empty drop"),
                DropSchemaResult::Dropped,
                "kind {kind}"
            );
            s.create_schema("alice", "s2", false).expect("create2");
            let id2 = s.schema_id("alice", "s2").expect("id").expect("some");
            put(id2);
            assert!(
                matches!(
                    s.drop_schema("alice", "s2", false),
                    Err(CatalogError::DependentObjectsStillExist(_))
                ),
                "kind {kind}"
            );
            assert!(s.schema_id("alice", "s2").expect("id").is_some());
        }
    }

    /// 削除済み SCHEMA の ID を指す内部キーでは、表・SEQUENCE のいずれも作成できない
    /// （Parse 後に `DROP SCHEMA` されても同一 txn の生存検査で拒否する。Issue #1717）。
    #[test]
    fn creating_objects_under_a_dropped_schema_is_rejected() {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema};
        let (s, _g) = tmp_storage("ns-dropped");
        s.create_schema("alice", "a", false).expect("schema");
        let id = s.schema_id("alice", "a").expect("id").expect("exists");
        s.drop_schema("alice", "a", false).expect("drop");
        let key = RelationKey::InSchema {
            schema_id: id,
            name: "t".to_string(),
        }
        .encode();
        let cols = vec![ColumnDef::new("name", ColumnType::Text, true)];
        assert!(matches!(
            s.create_table(&TableSchema::new(key.clone(), cols)),
            Err(CatalogError::TableNotFound(_))
        ));
        let params = crate::catalog::sequence::SequenceParams {
            increment: 1,
            min_value: 1,
            max_value: 100,
            start: 1,
            cycle: false,
        };
        assert!(matches!(
            s.create_sequence(&key, &params),
            Err(CatalogError::TableNotFound(_))
        ));
    }

    /// 一覧 API（`list_tables`・`list_indexes`）は public の名前だけを返し、SCHEMA 配下の内部キー・内部 ID を
    /// 返さない（TABLE-27・Issue #1717。他テナントの SCHEMA の存在・名前を漏らさない）。
    #[test]
    fn list_apis_do_not_expose_schema_keys() {
        use crate::catalog::{ColumnDef, ColumnType, IndexDef, IndexKind, TableSchema};
        let (s, _g) = tmp_storage("ns-list");
        s.create_schema("alice", "a", false).expect("schema");
        let id = s.schema_id("alice", "a").expect("id").expect("exists");
        let key = RelationKey::InSchema {
            schema_id: id,
            name: "t".to_string(),
        }
        .encode();
        let cols = || vec![ColumnDef::new("name", ColumnType::Text, true)];
        s.create_table(&TableSchema::new(key.clone(), cols()))
            .expect("schema table");
        s.create_table(&TableSchema::new("pubt", cols()))
            .expect("public table");
        s.create_index(&IndexDef::new(
            RelationKey::InSchema {
                schema_id: id,
                name: "i".to_string(),
            }
            .encode(),
            key,
            IndexKind::Scalar,
            vec!["name".to_string()],
        ))
        .expect("schema index");
        assert_eq!(s.list_tables().expect("list"), vec!["pubt".to_string()]);
        assert!(s.list_indexes().expect("list").is_empty());
    }

    /// `alter_table_set_schema`（Issue #3198）は、移動元・移動先のどちらかが呼び出し元テナントの SCHEMA
    /// でなければ `TableNotFound` で拒否し（他テナントの SCHEMA と不在を区別しない）、何も変えない。
    /// 自テナントの SCHEMA 間なら索引キーも付け替わる。
    #[test]
    fn alter_table_set_schema_rejects_foreign_schemas_and_moves_indexes() {
        use crate::catalog::{
            AlterCheckError, ColumnDef, ColumnType, IndexDef, IndexKind, TableSchema,
        };
        let (s, _g) = tmp_storage("ns-set-schema");
        for (tenant, name) in [("alice", "a1"), ("alice", "a2"), ("bob", "b1")] {
            s.create_schema(tenant, name, false).expect("schema");
        }
        let key = |tenant: &str, schema: &str, name: &str| {
            RelationKey::InSchema {
                schema_id: s.schema_id(tenant, schema).expect("id").expect("exists"),
                name: name.to_string(),
            }
            .encode()
        };
        let (a1t, a2t, b1t) = (
            key("alice", "a1", "t"),
            key("alice", "a2", "t"),
            key("bob", "b1", "t"),
        );
        s.create_table(&TableSchema::new(
            a1t.clone(),
            vec![ColumnDef::new("name", ColumnType::Text, true)],
        ))
        .expect("table");
        s.create_index(&IndexDef::new(
            key("alice", "a1", "i"),
            a1t.clone(),
            IndexKind::Scalar,
            vec!["name".to_string()],
        ))
        .expect("index");
        let before = dump_non_schema_state(&s);
        for (tenant, old, new) in [
            ("bob", &a1t, &b1t),
            ("alice", &a1t, &b1t),
            ("bob", &a1t, &key("bob", "b1", "t")),
        ] {
            assert!(
                matches!(
                    s.alter_table_set_schema(tenant, old, new),
                    Err(AlterCheckError::Catalog(CatalogError::TableNotFound(_)))
                ),
                "{tenant}: {old} -> {new}"
            );
        }
        assert_eq!(
            dump_non_schema_state(&s),
            before,
            "rejections must not write"
        );
        s.alter_table_set_schema("alice", &a1t, &a2t).expect("move");
        let after = dump_non_schema_state(&s);
        assert!(after
            .iter()
            .any(|l| l.starts_with(&format!("catalog {a2t} "))));
        assert!(!after
            .iter()
            .any(|l| l.starts_with(&format!("catalog {a1t} "))));
        assert!(after.iter().any(|l| l.contains(&key("alice", "a2", "i"))));
        assert!(!after
            .iter()
            .any(|l| l.starts_with(&format!("index_catalog {} ", key("alice", "a1", "i")))));
    }

    /// 全 redb 表の (名前, 件数) と、型付きで読める SCHEMA 以外のカタログ表の全 key/value を dump する。
    fn dump_non_schema_state(s: &Storage) -> Vec<String> {
        use redb::{ReadableTableMetadata, TableHandle};
        let rt = s.db().begin_read().expect("read");
        let mut out = Vec::new();
        for h in rt.list_tables().expect("list") {
            let name = h.name().to_string();
            if name == "schemas" || name == "schema_id_counter" {
                continue;
            }
            let len = rt
                .open_untyped_table(h)
                .expect("untyped")
                .len()
                .expect("len");
            out.push(format!("table {name} len={len}"));
        }
        for (label, def) in [
            ("catalog", CATALOG_TABLE),
            ("views", VIEWS_TABLE),
            ("index_catalog", INDEX_CATALOG_TABLE),
            ("enum_types", ENUM_TYPES_TABLE),
        ] {
            if let Ok(t) = rt.open_table(def) {
                for e in t.iter().expect("iter") {
                    let (k, v) = e.expect("entry");
                    out.push(format!("{label} {} {:?}", k.value(), v.value()));
                }
            }
        }
        if let Ok(t) = rt.open_table(super::super::sequence::SEQUENCES_TABLE) {
            for e in t.iter().expect("iter") {
                let (k, v) = e.expect("entry");
                out.push(format!("sequences {:?} {:?}", k.value(), v.value()));
            }
        }
        if let Ok(t) = rt.open_table(super::super::sequence::SEQUENCE_STATE_TABLE) {
            for e in t.iter().expect("iter") {
                let (k, v) = e.expect("entry");
                out.push(format!("seq_state {:?} {:?}", k.value(), v.value()));
            }
        }
        out
    }

    /// AC2（Issue #1713）: SCHEMA の作成・削除・再オープンを経ても、既存カタログ（表・ビュー・
    /// 索引・SEQUENCE・ENUM 型・行ストア）のバイト列と表の構成が変わらない。
    #[test]
    fn schema_ddl_leaves_existing_catalog_bytes_unchanged() {
        use crate::core::EngineCore;
        use crate::kernel::CpuScalarProvider;
        use crate::policy::PolicyContext;
        use crate::sql::mode::SessionState;
        use crate::storage::Visibility;

        let path = crate::test_util::temp_db::unique_db_path("ns-bytes");
        let _guard = crate::test_util::temp_db::CleanupGuard(path.clone());
        let ctx = |t: &str| {
            PolicyContext::with_visibilities(t, [Visibility::Public, Visibility::Private])
                .expect("ctx")
        };
        let mut session = SessionState::default();
        session.allow_ddl();
        let core = EngineCore::from_storage(
            Storage::open(&path).expect("open"),
            Box::new(CpuScalarProvider),
        );
        for sql in [
            "CREATE TABLE t (id BIGINT PRIMARY KEY, embedding VECTOR(2), n BIGINT)",
            "CREATE VIEW v1 AS SELECT n FROM t",
            "CREATE INDEX idx1 ON t (n)",
            "CREATE SEQUENCE seq1",
            "CREATE TYPE mood AS ENUM ('a', 'b')",
        ] {
            core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        for (tenant, id) in [("alice", 1), ("bob", 2)] {
            core.execute_sql_in_session(
                &ctx(tenant),
                &mut session,
                &format!(
                    "INSERT INTO t (id, embedding, n) VALUES ({id}, '[0.1,0.2]', {id}) USING OPERATION_ID 'op-{id}'"
                ),
            )
            .expect("insert");
        }
        let before = dump_non_schema_state(core.storage_for_test());
        assert!(before.iter().any(|l| l.starts_with("table user_rows/t")));
        // SCHEMA を一度も使っていない DB に SCHEMA 用の表は無い。
        assert!(!before.iter().any(|l| l.contains("schema")));

        for (tenant, sql) in [
            ("alice", "CREATE SCHEMA s1"),
            ("bob", "CREATE SCHEMA s1"),
            ("alice", "CREATE SCHEMA IF NOT EXISTS s1"),
            ("alice", "CREATE SCHEMA s2"),
            ("alice", "DROP SCHEMA s2"),
            ("bob", "DROP SCHEMA IF EXISTS nothere"),
        ] {
            core.execute_sql_in_session(&ctx(tenant), &mut session, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        // 増えるのは OID 台帳の表だけ（残る SCHEMA 2 件の行と、2 テナントの払い出し状態）。
        let (ledger, rest): (Vec<_>, Vec<_>) = dump_non_schema_state(core.storage_for_test())
            .into_iter()
            .partition(|l| l.starts_with("table oid_ledger_"));
        assert_eq!(
            ledger,
            [
                "table oid_ledger_forward len=2",
                "table oid_ledger_reverse len=2",
                "table oid_ledger_scope len=2",
            ]
        );
        assert_eq!(before, rest);
        let after = dump_non_schema_state(core.storage_for_test());
        drop(core);
        let reopened = Storage::open(&path).expect("reopen");
        assert_eq!(after, dump_non_schema_state(&reopened));
        // 再オープン後も SCHEMA は残る（AC1）。
        assert!(reopened.schema_id("alice", "s1").expect("id").is_some());
        assert!(reopened.schema_id("bob", "s1").expect("id").is_some());
        assert!(reopened.schema_id("alice", "s2").expect("id").is_none());
    }

    /// ENUM 型の `DROP SCHEMA ... CASCADE`（Issue #3288）: 配下の型を落とし、同名の public の型・隣接 ID の型は
    /// 巻き込まない。型を使う列が SCHEMA の外に残る場合は何も消さず `DependentObjectsStillExist`。
    #[test]
    fn cascade_drops_schema_types_and_refuses_while_a_column_still_uses_one() {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema};
        let labels = |l: &[&str]| l.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let (s, _g) = tmp_storage("ns-enum-cascade");
        s.create_schema("alice", "s", false).expect("schema");
        let id = s.schema_id("alice", "s").expect("id").expect("some");
        let key = format!("#{id}.mood");
        s.create_enum_type("mood", labels(&["p"])).expect("public");
        s.create_enum_type(&key, labels(&["a", "b"]))
            .expect("in schema");
        // 隣接 ID（10 倍・桁違い）の型は SCHEMA `s` の持ち物ではない。ID が `id * 10 + 1` の SCHEMA が
        // できるまで他テナントの SCHEMA を作る（`s` の ID は 1。ID は 1 始まりで再利用されない）。
        assert_eq!(id, 1);
        for n in 0..10 {
            s.create_schema("bob", &format!("x{n}"), false)
                .expect("filler");
        }
        assert_eq!(s.schema_id("bob", "x9").expect("id"), Some(id * 10 + 1));
        let neighbour = format!("#{}.mood", id * 10 + 1);
        s.create_enum_type(&neighbour, labels(&["n"]))
            .expect("neighbour");
        // 往復と独立性。
        assert_eq!(s.get_enum_type(&key).expect("get").labels(), ["a", "b"]);
        assert_eq!(s.get_enum_type("mood").expect("get").labels(), ["p"]);
        // `#<id>.int4` 等の予約名は名前部で拒否される。
        for bad in ["int4", "text", "INT4"] {
            assert!(
                matches!(
                    s.create_enum_type(&format!("#{id}.{bad}"), labels(&["a"])),
                    Err(CatalogError::Invalid(_))
                ),
                "{bad}"
            );
        }
        // SQL・Storage API のどちらでも、列は SCHEMA 配下の型（内部キー）を参照できない（列の型名は厳格な
        // 識別子検証）。CASCADE の依存走査は、その前提が将来崩れても型を孤児にしないための多層防御なので、
        // 走査関数を直接呼んで検証する: 型を使う列が残っていれば何も消さず `DependentObjectsStillExist`。
        let public_def = s.get_enum_type("mood").expect("public def");
        s.create_table(&TableSchema::new(
            "t",
            vec![ColumnDef::new("m", ColumnType::Enum(public_def), false)],
        ))
        .expect("table using the public type");
        let before = dump_non_schema_state(&s);
        {
            let txn = s.begin_write_txn().expect("txn");
            let r = super::super::drop_schema_enum_types_in_txn(&txn, &["mood".to_string()], false);
            assert!(matches!(
                r,
                Err(CatalogError::DependentObjectsStillExist(_))
            ));
            // commit せず破棄する（呼び出し元の `drop_schema_cascade_gated` と同じ）。
            drop(txn);
        }
        assert_eq!(before, dump_non_schema_state(&s));
        // 配下の型（内部キー）を参照する列は無いので、CASCADE は通る。
        s.drop_table("t").expect("drop table");
        // CASCADE は型を落とし、public の型と隣接 ID の型は残る。
        assert_eq!(
            s.drop_schema_cascade("alice", "s", false).expect("cascade"),
            DropSchemaResult::Dropped
        );
        assert!(matches!(
            s.get_enum_type(&key),
            Err(CatalogError::TypeNotFound(_))
        ));
        assert!(s.get_enum_type("mood").is_ok());
        assert!(s.get_enum_type(&neighbour).is_ok());
        assert!(s.schema_id("alice", "s").expect("id").is_none());
    }
}
