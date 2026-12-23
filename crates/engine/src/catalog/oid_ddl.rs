//! SCHEMA 配下の作成・削除を OID 台帳へ結線するスコープ guard とフック（設計記録:
//! `docs/design/system-catalog-tenant-boundary.md` D4、Issue #4376。親 #3344 の I1）。
//!
//! 役割: 作成本体の write txn の中で OID を払い出して台帳の正引き・逆引きを書き、削除本体で行を消す。
//! 作成・削除の本体は `&Storage` もテナントも取らないため、スコープ（テナント）は文の入口が
//! [`arm_oid_ddl_scope`] で現スレッドへ張る guard から受け取る（`PENDING_OWNER` と同じ RAII の形）。
//! schema_id からテナントを引くと全テナントの行を読むことになるため、その経路は使わない。
//!
//! 対象: SCHEMA 配下（キーが `#` で始まる）の表・ビュー・索引・matview・SEQUENCE・ENUM 型と、その従属物（制約・既定値・
//! 行型・配列型。鍵は親の OID を含み、親の削除で消える。Issue #4379）。SCHEMA 自体（鍵は [`schema_ledger_key`]）は
//! 作成・削除の本体が点操作で扱う。共有の `public`
//! には付けない（D1。方式は #4384）。guard が無い・無効（レプリカ・一時 DB・不正なスコープ・[`suspend_oid_ddl_scope`]
//! の区間）ならフックは何もしない。起動時の移行・復元・掃除ジョブは guard を張らないため作成時には OID を持たず、
//! 後から [`backfill_object_in_txn`]（起動時の後付け。Issue #4380）が払い出す。
//!
//! 失敗: 払い出しの失敗は guard へ記録し、カタログへは固定文言の `CorruptSchema` を返す。文の入口が
//! [`OidDdlScopeGuard::map_result`] で本来の `54000` などへ置き換える（`CatalogError` を増やさない）。
//! 削除は行を消すだけで墓標は置かない。値の再利用は `oid_ledger_scope` のカウンタが防ぐ（R4）。

use std::cell::RefCell;
use std::sync::Arc;

use crate::sql::allowlist::SqlSurfaceError;
use crate::storage::read_source::ReadSource;
use crate::storage::Storage;

use super::oid_alloc::{
    allocate_with_in_txn, ensure_oid_headroom_with, OidAllocError, OidAllocator, MAX_OIDS_PER_CALL,
    OID_TXN_RESERVE,
};
use super::oid_ledger::{self, OidObjectKind};
use super::role::validate_tenant;
use super::{CatalogError, Result};

/// 範囲削除 1 回あたりの最大件数。
const FORGET_BATCH: usize = 1024;

/// 払い出しの失敗を `CorruptSchema` に載せる固定文言（スコープ・OID・鍵を含めない）。
const ALLOC_FAILED: &str = "object identifier allocation failed";

/// SCHEMA 配下の鍵を持ちうる OID の対象種別（`DROP SCHEMA` の安全網が範囲で消す種別）。SCHEMA 自体の
/// `Schema` は鍵が範囲の外なので含めず、削除本体が点削除する。
const SCHEMA_KINDS: [OidObjectKind; 9] = [
    OidObjectKind::Table,
    OidObjectKind::View,
    OidObjectKind::MaterializedView,
    OidObjectKind::Index,
    OidObjectKind::Sequence,
    OidObjectKind::EnumType,
    OidObjectKind::Function,
    OidObjectKind::Trigger,
    OidObjectKind::Policy,
];

/// スコープ不一致の拒否に載せる固定文言（スコープ・鍵を含めない）。
const SCOPE_MISMATCH: &str = "object identifier scope mismatch";

struct Active {
    scope: Box<str>,
    alloc: Arc<OidAllocator>,
    /// 張った時点で払い出せない理由（停止中・印の読み取り失敗）。OID を要る作成だけが失敗する。
    blocked: Option<OidAllocError>,
}

struct Frame {
    active: Option<Active>,
    failure: Option<OidAllocError>,
}

thread_local! {
    static STACK: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
}

/// スコープの寿命を表す guard。drop で 1 つ前の状態へ戻す（エラー・panic でも残さない）。
#[must_use = "dropping the guard immediately disarms the oid ddl scope"]
pub(crate) struct OidDdlScopeGuard(());

impl Drop for OidDdlScopeGuard {
    fn drop(&mut self) {
        STACK.with(|s| {
            s.borrow_mut().pop();
        });
    }
}

fn push(active: Option<Active>) -> OidDdlScopeGuard {
    STACK.with(|s| {
        s.borrow_mut().push(Frame {
            active,
            failure: None,
        })
    });
    OidDdlScopeGuard(())
}

/// `tenant`（サーバー側で導出したスコープ）の SCHEMA 配下の作成・削除を台帳へ結線する区間を張る。
/// レプリカ・一時 DB・不正なテナント名は無効の guard（フックは何もしない）。
pub(crate) fn arm_oid_ddl_scope(storage: &Storage, tenant: &str) -> OidDdlScopeGuard {
    if storage.is_read_replica() || storage.is_temp_scoped() || validate_tenant(tenant).is_err() {
        return push(None);
    }
    let blocked = match storage.oid_allocator().is_suspended(storage) {
        Ok(false) => None,
        Ok(true) => Some(OidAllocError::Suspended),
        Err(e) => Some(e),
    };
    push(Some(Active {
        scope: tenant.into(),
        alloc: Arc::clone(storage.oid_allocator()),
        blocked,
    }))
}

/// 区間の間だけフックを無効にする（一時 DB の DDL を実行する区間用）。
pub(crate) fn suspend_oid_ddl_scope() -> OidDdlScopeGuard {
    push(None)
}

impl OidDdlScopeGuard {
    /// `r` が `Err` で、この区間に払い出しの失敗が記録されていれば、その失敗の SQLSTATE へ置き換える。
    pub(crate) fn map_result<T>(
        &self,
        r: std::result::Result<T, SqlSurfaceError>,
    ) -> std::result::Result<T, SqlSurfaceError> {
        match r {
            Ok(v) => Ok(v),
            Err(e) => Err(take_failure().map_or(e, SqlSurfaceError::from)),
        }
    }
}

fn take_failure() -> Option<OidAllocError> {
    STACK.with(|s| s.borrow_mut().last_mut().and_then(|f| f.failure.take()))
}

fn record_failure(e: OidAllocError) {
    STACK.with(|s| {
        if let Some(f) = s.borrow_mut().last_mut() {
            f.failure = Some(e);
        }
    });
}

/// 現在の区間が有効ならスコープと払い出し器を返す。
fn current() -> Option<(Box<str>, Arc<OidAllocator>, Option<OidAllocError>)> {
    STACK.with(|s| {
        s.borrow()
            .last()
            .and_then(|f| f.active.as_ref())
            .map(|a| (a.scope.clone(), Arc::clone(&a.alloc), a.blocked.clone()))
    })
}

fn is_schema_key(key: &str) -> bool {
    key.starts_with('#')
}

/// SCHEMA 配下の `kind`・`key` を **新規に作った**直後に呼ぶ。OID を 1 個払い出して正引き・逆引きを書く。
/// `public` のキー・無効な区間では何もしない。同じ対象の行が残っていれば取り残しとして消してから新しい OID で書く。
pub(crate) fn register_created_in_txn(
    write_txn: &redb::WriteTransaction,
    kind: OidObjectKind,
    key: &str,
) -> Result<()> {
    if !is_schema_key(key) {
        return Ok(());
    }
    let Some((scope, alloc, blocked)) = current() else {
        return Ok(());
    };
    allocate_and_write(write_txn, &scope, &alloc, blocked, kind, key)
}

/// 払い出して台帳へ書く共通部。停止中・払い出しの失敗は guard へ記録し、固定文言の `CorruptSchema` を返す。
fn allocate_and_write(
    write_txn: &redb::WriteTransaction,
    scope: &str,
    alloc: &OidAllocator,
    blocked: Option<OidAllocError>,
    kind: OidObjectKind,
    key: &str,
) -> Result<()> {
    if let Some(e) = blocked {
        record_failure(e);
        return Err(CatalogError::CorruptSchema(ALLOC_FAILED.to_string()));
    }
    if let Some(stale) = oid_ledger::remove_in_txn(write_txn, scope, kind, key)? {
        forget_dependents_in_txn(write_txn, scope, kind, stale)?;
    }
    let extra = u32::from(has_row_type(kind)) + u32::from(has_array_type(kind));
    let mut block = allocate_with_in_txn(alloc, write_txn, scope, 1 + extra).map_err(|e| {
        record_failure(e);
        CatalogError::CorruptSchema(ALLOC_FAILED.to_string())
    })?;
    let oid = block
        .take()
        .ok_or_else(|| CatalogError::CorruptSchema(ALLOC_FAILED.to_string()))?;
    oid_ledger::insert_in_txn(write_txn, scope, kind, key, oid)?;
    // 親の直後に行型・配列型を同じ block から続けて払い出す（順番は親 → 行型 → 配列型）。
    let mut element = oid;
    if has_row_type(kind) {
        let row_type = take_oid(&mut block)?;
        oid_ledger::insert_in_txn(
            write_txn,
            scope,
            OidObjectKind::RowType,
            &oid_key(oid),
            row_type,
        )?;
        element = row_type;
    }
    if has_array_type(kind) {
        let array_type = take_oid(&mut block)?;
        oid_ledger::insert_in_txn(
            write_txn,
            scope,
            OidObjectKind::ArrayType,
            &oid_key(element),
            array_type,
        )?;
    }
    Ok(())
}

fn take_oid(block: &mut super::oid_alloc::OidBlock) -> Result<u32> {
    block
        .take()
        .ok_or_else(|| CatalogError::CorruptSchema(ALLOC_FAILED.to_string()))
}

/// 表・ビュー・matview だけが行型を持つ（索引・SEQUENCE は持たない。一時表は guard が無効で来ない）。
fn has_row_type(kind: OidObjectKind) -> bool {
    matches!(
        kind,
        OidObjectKind::Table | OidObjectKind::View | OidObjectKind::MaterializedView
    )
}

/// 配列型は行型と ENUM 型だけが持つ。
fn has_array_type(kind: OidObjectKind) -> bool {
    has_row_type(kind) || kind == OidObjectKind::EnumType
}

/// 親の OID を 10 桁の 10 進数にした従属物の鍵の先頭。桁数が固定なので、後ろに `/` を含む名前が続いても鍵は単射になる。
pub(crate) fn oid_key(oid: u32) -> String {
    format!("{oid:010}")
}

/// 親 `oid` の従属物（制約・既定値）の鍵の範囲 `<oid>/`..`<oid>0`（`0` は `/` の次の文字。終端は排他の半開区間）。
fn dependent_range(oid: u32) -> (String, String) {
    let p = oid_key(oid);
    (format!("{p}/"), format!("{p}0"))
}

/// 親 `parent_kind`・`oid` の従属物の行を消す（カウンタは戻さない）。
fn forget_dependents_in_txn(
    write_txn: &redb::WriteTransaction,
    scope: &str,
    parent_kind: OidObjectKind,
    oid: u32,
) -> Result<()> {
    if parent_kind == OidObjectKind::Table {
        let (start, end) = dependent_range(oid);
        for kind in [OidObjectKind::Constraint, OidObjectKind::ColumnDefault] {
            loop {
                let n = oid_ledger::remove_range_in_txn(
                    write_txn,
                    scope,
                    kind,
                    &start,
                    &end,
                    FORGET_BATCH,
                )?;
                if n < FORGET_BATCH {
                    break;
                }
            }
        }
    }
    let mut element = oid;
    if has_row_type(parent_kind) {
        let removed =
            oid_ledger::remove_in_txn(write_txn, scope, OidObjectKind::RowType, &oid_key(oid))?;
        match removed {
            Some(row_type) => element = row_type,
            None => return Ok(()),
        }
    }
    if has_array_type(parent_kind) {
        oid_ledger::remove_in_txn(
            write_txn,
            scope,
            OidObjectKind::ArrayType,
            &oid_key(element),
        )?;
    }
    Ok(())
}

/// 1 つの表の従属物の走査上限（PK 1 + UNIQUE・CHECK・FK 各 32 + 既定値 256 = 353 に余裕を足す）。
const DEPENDENT_SCAN_LIMIT: usize = 512;

/// 表 `table_key` のスキーマが書かれた直後に呼ぶ。制約・既定値の従属物の台帳の行を、スキーマから導いた鍵の集合に合わせる。
/// - 前提: 文の入口の guard があり、`table_key` が guard のスコープで OID を持つ表であること
/// - 動作: 足りない鍵は払い出して書き、余った鍵は消し、両方にある鍵は OID を保つ（冪等）
/// - 何もしない: guard が無い・`public`・OID の無い表（以前に作られた表）
pub(crate) fn sync_table_dependents_in_txn(
    write_txn: &redb::WriteTransaction,
    table_key: &str,
) -> Result<()> {
    if !is_schema_key(table_key) {
        return Ok(());
    }
    let Some((scope, alloc, blocked)) = current() else {
        return Ok(());
    };
    let Some(table_oid) =
        oid_ledger::lookup_oid_in_txn(write_txn, &scope, OidObjectKind::Table, table_key)?
    else {
        return Ok(());
    };
    let schema =
        match super::require_table_schema_write_any_identity_impl(write_txn, table_key, false) {
            Ok(schema) => schema,
            Err(CatalogError::TableNotFound(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
    let (constraints, defaults) = desired_dependent_keys(table_oid, &schema)?;
    let diff = diff_dependents(write_txn, &scope, table_oid, constraints, defaults)?;
    for (kind, key) in &diff.remove {
        oid_ledger::remove_in_txn(write_txn, &scope, *kind, key)?;
    }
    if diff.add.is_empty() {
        return Ok(());
    }
    if let Some(e) = blocked {
        record_failure(e);
        return Err(CatalogError::CorruptSchema(ALLOC_FAILED.to_string()));
    }
    add_dependents(write_txn, &alloc, &scope, &diff.add).map_err(|e| match e {
        OidWriteError::Alloc(a) => {
            record_failure(a);
            CatalogError::CorruptSchema(ALLOC_FAILED.to_string())
        }
        OidWriteError::Catalog(c) => c,
    })
}

/// 従属物の台帳の行と、あるべき鍵の集合との差分。
struct DependentDiff {
    remove: Vec<(OidObjectKind, String)>,
    add: Vec<(OidObjectKind, String)>,
}

/// 親 `table_oid` の従属物について、台帳の既存の行とあるべき鍵（`constraints`・`defaults`）を突き合わせる。
fn diff_dependents<R: ReadSource>(
    src: &R,
    scope: &str,
    table_oid: u32,
    constraints: Vec<String>,
    defaults: Vec<String>,
) -> Result<DependentDiff> {
    let (start, end) = dependent_range(table_oid);
    let mut diff = DependentDiff {
        remove: Vec::new(),
        add: Vec::new(),
    };
    for (kind, desired) in [
        (OidObjectKind::Constraint, constraints),
        (OidObjectKind::ColumnDefault, defaults),
    ] {
        let existing = oid_ledger::scan_forward_range_in_txn(
            src,
            scope,
            kind,
            &start,
            &end,
            DEPENDENT_SCAN_LIMIT,
        )?;
        for (key, _) in &existing {
            if !desired.contains(key) {
                diff.remove.push((kind, key.clone()));
            }
        }
        for key in desired {
            if !existing.iter().any(|(k, _)| *k == key) {
                diff.add.push((kind, key));
            }
        }
    }
    Ok(diff)
}

/// `add` の鍵へ、まとめて払い出した OID を順に書く。
fn add_dependents(
    write_txn: &redb::WriteTransaction,
    alloc: &OidAllocator,
    scope: &str,
    add: &[(OidObjectKind, String)],
) -> std::result::Result<(), OidWriteError> {
    let n = u32::try_from(add.len()).map_err(|_| OidWriteError::Alloc(OidAllocError::Invalid))?;
    let mut block =
        allocate_with_in_txn(alloc, write_txn, scope, n).map_err(OidWriteError::Alloc)?;
    for (kind, key) in add {
        let oid = block
            .take()
            .ok_or(OidWriteError::Alloc(OidAllocError::Invalid))?;
        oid_ledger::insert_in_txn(write_txn, scope, *kind, key, oid)?;
    }
    Ok(())
}

/// スキーマから、あるべき従属物の鍵（制約・既定値）を決まった順序で作る。制約名が未確定なら固定文言で拒否する。
fn desired_dependent_keys(
    table_oid: u32,
    schema: &super::TableSchema,
) -> Result<(Vec<String>, Vec<String>)> {
    let p = oid_key(table_oid);
    let mut constraints = Vec::new();
    if schema.primary_key().is_some() {
        constraints.push(checked_key(format!("{p}/p"))?);
    }
    let named = |tag: char, name: &str| -> Result<String> {
        if name.is_empty() {
            return Err(CatalogError::CorruptSchema(ALLOC_FAILED.to_string()));
        }
        checked_key(format!("{p}/{tag}/{name}"))
    };
    for u in schema.unique_constraints() {
        constraints.push(named('u', u.name())?);
    }
    for c in schema.checks() {
        constraints.push(named('c', &c.name)?);
    }
    for f in schema.foreign_keys() {
        constraints.push(named('f', f.name())?);
    }
    let mut defaults = Vec::new();
    for (slot, entry) in schema.physical_slots().enumerate() {
        if let super::PhysicalSlot::Live(_, col) = entry {
            if col.generated.is_some()
                || matches!(&col.default_expr, Some(d) if !matches!(d, super::ColumnDefault::Identity { .. }))
            {
                defaults.push(checked_key(format!("{p}/{slot}"))?);
            }
        }
    }
    Ok((constraints, defaults))
}

/// UDF・ロール・トリガ・ポリシー用の台帳の鍵を作る。鍵は呼び出し元が単射を保証する不透明な文字列で、
/// 長さが [`oid_ledger::MAX_OBJECT_KEY_LEN`] を超えたら固定文言で拒否する（fail-closed）。
fn checked_key(key: String) -> Result<String> {
    if key.is_empty() || key.len() > oid_ledger::MAX_OBJECT_KEY_LEN {
        return Err(CatalogError::CorruptSchema(ALLOC_FAILED.to_string()));
    }
    Ok(key)
}

/// SCHEMA 自体の台帳の鍵 `#<内部 ID>`。改名で変わらず単射で、配下の範囲 `#<id>.`..`#<id>/` に入らない。
/// 内部 ID は全テナント共有の値なので、鍵の外（応答・エラー・ログ・付与順）へ出さない。
pub(crate) fn schema_ledger_key(schema_id: u64) -> Result<String> {
    checked_key(format!("#{schema_id}"))
}

/// [`schema_ledger_key`] の逆変換。その形でない鍵は `None`。
pub(crate) fn schema_id_from_ledger_key(key: &str) -> Option<u64> {
    let id: u64 = key.strip_prefix('#')?.parse().ok()?;
    schema_ledger_key(id).ok().filter(|k| k == key).map(|_| id)
}

/// UDF の台帳の鍵（正規化済みの `function_key`）。同じ名前の定義は 1 件までなので単射。多重定義に
/// 対応するときは引数シグネチャを含めて付け直す。
pub(crate) fn function_ledger_key(function_key: &str) -> Result<String> {
    checked_key(function_key.to_string())
}

/// ロールの台帳の鍵（ロール名のみ）。ログイン識別子・`role_id` は鍵にも値にも入れない（他テナントへ漏らさない）。
pub(crate) fn role_ledger_key(role_name: &str) -> Result<String> {
    checked_key(role_name.to_string())
}

/// トリガ・ポリシーの台帳の鍵 `<table_key>/<name>`。表の鍵・名前とも識別子由来で `/` を含まないため単射で、
/// SCHEMA 配下の表なら `#<id>.` で始まり `DROP SCHEMA` の範囲削除に入る。
pub(crate) fn relation_child_ledger_key(table_key: &str, name: &str) -> Result<String> {
    checked_key(format!("{table_key}/{name}"))
}

/// テナントのオブジェクト（UDF・ロール・トリガ・ポリシー。鍵が `public` 形でも対象）を新規に作った直後に呼ぶ。
/// - 前提: `scope` は文の入口が張った guard のスコープと一致すること。違えば固定文言で拒否する（fail-closed）
/// - 無効な区間では何もしない。停止中・払い出し失敗は [`register_created_in_txn`] と同じ扱い
pub(crate) fn register_tenant_object_in_txn(
    write_txn: &redb::WriteTransaction,
    scope: &str,
    kind: OidObjectKind,
    key: &str,
) -> Result<()> {
    let Some((guard_scope, alloc, blocked)) = current() else {
        return Ok(());
    };
    if &*guard_scope != scope {
        return Err(CatalogError::CorruptSchema(SCOPE_MISMATCH.to_string()));
    }
    allocate_and_write(write_txn, scope, &alloc, blocked, kind, key)
}

/// テナントのオブジェクトの鍵を `old` から `new` へ付け替えた直後に呼ぶ。払い出さず、同じ OID のまま行の
/// `scope` で付け替える。行が無ければ何もしない（停止中でも通る）。
/// `scope` は掃除された行が持つスコープでよい。表の改名・削除は全テナントの子オブジェクトの鍵を動かすため、
/// guard のスコープでは他テナントの行が追随しない。点操作だけで、値・カウンタは変えない。
pub(crate) fn move_tenant_object_in_txn(
    write_txn: &redb::WriteTransaction,
    scope: &str,
    kind: OidObjectKind,
    old: &str,
    new: &str,
) -> Result<()> {
    if current().is_none() || validate_tenant(scope).is_err() || old == new {
        return Ok(());
    }
    let Some(oid) = oid_ledger::remove_in_txn(write_txn, scope, kind, old)? else {
        return Ok(());
    };
    oid_ledger::remove_in_txn(write_txn, scope, kind, new)?;
    oid_ledger::insert_in_txn(write_txn, scope, kind, new, oid)
}

/// テナントのオブジェクトを削除した直後に呼ぶ。行の `scope` で点削除する（カウンタは戻さない）。
/// `scope` の扱いは [`move_tenant_object_in_txn`] と同じ。行が無い・無効な区間では何もしない。
pub(crate) fn forget_tenant_object_in_txn(
    write_txn: &redb::WriteTransaction,
    scope: &str,
    kind: OidObjectKind,
    key: &str,
) -> Result<()> {
    if current().is_none() || validate_tenant(scope).is_err() {
        return Ok(());
    }
    oid_ledger::remove_in_txn(write_txn, scope, kind, key)?;
    Ok(())
}

/// 改名・`SET SCHEMA` でキーを `old` から `new` へ付け替えた直後に、同じ write txn で呼ぶ。
/// - 旧キーの行があれば消し、新キーが SCHEMA 配下なら同じ OID で書き直す（OID は変えない）
/// - 新キーに残る取り残しの行は消す。`public` から移った対象は OID を持たないまま（新たに払い出さない）
/// - 無効な区間では何もしない
pub(crate) fn move_renamed_in_txn(
    write_txn: &redb::WriteTransaction,
    kind: OidObjectKind,
    old: &str,
    new: &str,
) -> Result<()> {
    if !is_schema_key(old) && !is_schema_key(new) {
        return Ok(());
    }
    let Some((scope, _, _)) = current() else {
        return Ok(());
    };
    let oid = if is_schema_key(old) {
        oid_ledger::remove_in_txn(write_txn, &scope, kind, old)?
    } else {
        None
    };
    if !is_schema_key(new) {
        // `public` へ移る対象は OID を持たなくなる。従属物の行を孤児にしない。
        if let Some(oid) = oid {
            forget_dependents_in_txn(write_txn, &scope, kind, oid)?;
        }
        return Ok(());
    }
    if let Some(stale) = oid_ledger::remove_in_txn(write_txn, &scope, kind, new)? {
        forget_dependents_in_txn(write_txn, &scope, kind, stale)?;
    }
    match oid {
        Some(oid) => oid_ledger::insert_in_txn(write_txn, &scope, kind, new, oid),
        None => Ok(()),
    }
}

/// SCHEMA 配下の `kind`・`key` を削除した直後に呼ぶ。台帳の行を消す（カウンタは戻さない）。
/// 行が無いとき（本 Issue より前に作られた対象）・`public`・無効な区間では何もしない。
pub(crate) fn forget_dropped_in_txn(
    write_txn: &redb::WriteTransaction,
    kind: OidObjectKind,
    key: &str,
) -> Result<()> {
    if !is_schema_key(key) {
        return Ok(());
    }
    let Some((scope, _, _)) = current() else {
        return Ok(());
    };
    if let Some(oid) = oid_ledger::remove_in_txn(write_txn, &scope, kind, key)? {
        forget_dependents_in_txn(write_txn, &scope, kind, oid)?;
    }
    Ok(())
}

/// `DROP SCHEMA ... CASCADE` の安全網。`#<schema_id>.` 配下の 9 種別の残りの行を、閉じた範囲だけを読んで消す。
/// `interruptible` なら件数ごとに文の期限の確認点を置く。
pub(crate) fn forget_schema_objects_in_txn(
    write_txn: &redb::WriteTransaction,
    schema_id: u64,
    interruptible: bool,
) -> Result<()> {
    let Some((scope, _, _)) = current() else {
        return Ok(());
    };
    let start = format!("#{schema_id}.");
    let end = format!("#{schema_id}/");
    for kind in SCHEMA_KINDS {
        loop {
            if interruptible {
                crate::interrupt::check_reason_at("oid_ledger_forget")
                    .map_err(CatalogError::Interrupted)?;
            }
            let removed = oid_ledger::remove_range_collect_in_txn(
                write_txn,
                &scope,
                kind,
                &start,
                &end,
                FORGET_BATCH,
            )?;
            for oid in &removed {
                forget_dependents_in_txn(write_txn, &scope, kind, *oid)?;
            }
            if removed.len() < FORGET_BATCH {
                break;
            }
        }
    }
    Ok(())
}

/// 後付けの払い出しの失敗。払い出しの失敗は、カタログの失敗と分けて呼び出し元が扱う。
#[derive(Debug)]
pub(crate) enum OidWriteError {
    Catalog(CatalogError),
    Alloc(OidAllocError),
}

impl From<CatalogError> for OidWriteError {
    fn from(e: CatalogError) -> Self {
        Self::Catalog(e)
    }
}

/// 1 つのオブジェクトの台帳の現状（親・行型・配列型）。
struct ObjectState {
    parent: Option<u32>,
    row_type: Option<u32>,
    array_present: bool,
}

impl ObjectState {
    /// 付けるべき不足分（親・行型・配列型）の個数。
    fn missing(&self, kind: OidObjectKind) -> u32 {
        u32::from(self.parent.is_none())
            + u32::from(has_row_type(kind) && self.row_type.is_none())
            + u32::from(has_array_type(kind) && !self.array_present)
    }
}

fn object_state<R: ReadSource>(
    src: &R,
    scope: &str,
    kind: OidObjectKind,
    key: &str,
) -> Result<ObjectState> {
    let parent = oid_ledger::lookup_oid_in_txn(src, scope, kind, key)?;
    let row_type = match parent {
        Some(p) if has_row_type(kind) => {
            oid_ledger::lookup_oid_in_txn(src, scope, OidObjectKind::RowType, &oid_key(p))?
        }
        _ => None,
    };
    let element = if has_row_type(kind) { row_type } else { parent };
    let array_present = match element {
        Some(e) if has_array_type(kind) => {
            oid_ledger::lookup_oid_in_txn(src, scope, OidObjectKind::ArrayType, &oid_key(e))?
                .is_some()
        }
        _ => false,
    };
    Ok(ObjectState {
        parent,
        row_type,
        array_present,
    })
}

/// 表 `key`（OID `table_oid`）の足りない従属物。スキーマが復号できない・鍵を作れない表は空（アクセス時に
/// 既存の経路が拒否する）。読み取りの失敗（`Backend`）と台帳側の失敗は返す。
fn missing_dependents<R: ReadSource>(
    src: &R,
    scope: &str,
    table_oid: u32,
    key: &str,
) -> Result<Vec<(OidObjectKind, String)>> {
    // スキーマの読取・復号と鍵の導出の失敗だけを吸収する。台帳側（diff_dependents）の失敗は台帳の破損を
    // 含むため、そのまま返して呼び出し元がテナントを見送れるようにする（fail-closed）。
    let planned = || -> Result<(Vec<_>, Vec<_>)> {
        let schema = super::table_schema_any_identity_in_src(src, key)?;
        desired_dependent_keys(table_oid, &schema)
    };
    match planned() {
        Err(CatalogError::Backend(e)) => Err(CatalogError::Backend(e)),
        Err(_) => Ok(Vec::new()),
        Ok((constraints, defaults)) => {
            Ok(diff_dependents(src, scope, table_oid, constraints, defaults)?.add)
        }
    }
}

/// `kind`・`key` に、後付けで払い出すべき OID（親・行型・配列型・表の従属物）があるか。何も書かない。
pub(crate) fn backfill_needed<R: ReadSource>(
    src: &R,
    scope: &str,
    kind: OidObjectKind,
    key: &str,
) -> Result<bool> {
    let state = object_state(src, scope, kind, key)?;
    if state.missing(kind) > 0 {
        return Ok(true);
    }
    match (kind, state.parent) {
        (OidObjectKind::Table, Some(oid)) => {
            Ok(!missing_dependents(src, scope, oid, key)?.is_empty())
        }
        _ => Ok(false),
    }
}

/// 起動時の後付け: 既に作られている `kind`・`key` へ、無い OID だけを払い出して台帳へ書く。guard は使わず、
/// `scope` を明示する（`public` 形の鍵も受ける。対象の選別は呼び出し元が行う）。
/// - 既存の行は消さず、値も変えない（冪等。[`register_created_in_txn`] と違い取り残しを払い直さない）
/// - 順序は作成時と同じ（親 → 行型 → 配列型 → 制約・既定値）
/// - 払い出した個数を返す
pub(crate) fn backfill_object_in_txn(
    write_txn: &redb::WriteTransaction,
    alloc: &OidAllocator,
    scope: &str,
    kind: OidObjectKind,
    key: &str,
) -> std::result::Result<usize, OidWriteError> {
    let state = object_state(write_txn, scope, kind, key)?;
    let mut assigned = 0usize;
    let mut parent = state.parent;
    let n = state.missing(kind);
    if n > 0 {
        let mut block =
            allocate_with_in_txn(alloc, write_txn, scope, n).map_err(OidWriteError::Alloc)?;
        let next = |block: &mut super::oid_alloc::OidBlock| {
            block
                .take()
                .ok_or(OidWriteError::Alloc(OidAllocError::Invalid))
        };
        let oid = match parent {
            Some(p) => p,
            None => {
                let oid = next(&mut block)?;
                oid_ledger::insert_in_txn(write_txn, scope, kind, key, oid)?;
                parent = Some(oid);
                oid
            }
        };
        let mut element = oid;
        if has_row_type(kind) {
            element = match state.row_type {
                Some(r) => r,
                None => {
                    let r = next(&mut block)?;
                    oid_ledger::insert_in_txn(
                        write_txn,
                        scope,
                        OidObjectKind::RowType,
                        &oid_key(oid),
                        r,
                    )?;
                    r
                }
            };
        }
        if has_array_type(kind) && !state.array_present {
            let a = next(&mut block)?;
            oid_ledger::insert_in_txn(
                write_txn,
                scope,
                OidObjectKind::ArrayType,
                &oid_key(element),
                a,
            )?;
        }
        assigned += n as usize;
    }
    if let (OidObjectKind::Table, Some(oid)) = (kind, parent) {
        let add = missing_dependents(write_txn, scope, oid, key)?;
        if !add.is_empty() {
            add_dependents(write_txn, alloc, scope, &add)?;
            assigned += add.len();
        }
    }
    Ok(assigned)
}

/// 利用者の txn が writer を取る前に、`tenant` の払い出しの先取りを確保する（[`ensure_oid_headroom`] の呼び出し側
/// の失敗の扱いを 1 か所に集める）。
///
/// 読み取りレプリカ・一時 DB・不正なテナント・writer 保持中は何もしない。範囲が尽きたときは 1 個で再試行し、
/// それでも尽きていれば払い出し側の判定に委ねる（範囲を進める DDL だけが `54000` になる）。待ち上限超過は
/// `55P03`（期限切れなら `57014`）、保存先の失敗は固定文言の `XX000`。
pub(crate) fn prefetch_oid_headroom(
    storage: &Storage,
    tenant: &str,
    want: u32,
) -> std::result::Result<(), SqlSurfaceError> {
    prefetch_with(storage, tenant, want, true)
}

/// [`prefetch_oid_headroom`] の待たない版（`NOWAIT`・`SKIP LOCKED`）。writer を他者が保持していれば
/// 何もせず `Ok`（後続の待たない取得が競合を報告する）。
pub(crate) fn prefetch_oid_headroom_nowait(
    storage: &Storage,
    tenant: &str,
    want: u32,
) -> std::result::Result<(), SqlSurfaceError> {
    prefetch_with(storage, tenant, want, false)
}

/// 明示 Tx が writer を取る文の、先取りの分類。`None`（文脈なし）と [`Self::Always`] は常に先取りする。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OidPrefetchClass {
    /// 払い出しを起こしうる文（DDL・`DO`・ルーチン呼び出し等）。常に先取りする。
    Always,
    /// DML・ロックだけの文。払い出しは起こらず、SCHEMA を持たないテナントでは先取りを省ける。
    SchemaDependent,
}

/// 明示 Tx の writer 取得前の先取り。省ける場合（`SchemaDependent` で、枠が足りず、自テナントに未充足の
/// 要求も SCHEMA も無い）は何も書かない。省いた後に払い出しが要る文は、Tx 中の超過の契約（`54000`・要求量の
/// 記録）で拒否され、再試行では未充足の要求があるため先取りする。判定は自テナントの状態だけで行い、
/// 読み取りに失敗したら先取りする側へ倒す。
pub(crate) fn prefetch_oid_headroom_for_writer(
    storage: &Storage,
    tenant: &str,
    class: Option<OidPrefetchClass>,
    want: u32,
    wait: bool,
) -> std::result::Result<(), SqlSurfaceError> {
    if class == Some(OidPrefetchClass::SchemaDependent) && can_skip_prefetch(storage, tenant, want)
    {
        return Ok(());
    }
    prefetch_with(storage, tenant, want, wait)
}

fn can_skip_prefetch(storage: &Storage, tenant: &str, want: u32) -> bool {
    if validate_tenant(tenant).is_err() {
        return false;
    }
    let alloc = storage.oid_allocator();
    let want = want.clamp(1, MAX_OIDS_PER_CALL);
    if alloc.has_pending_demand(tenant) || alloc.headroom_satisfied(tenant, want) {
        return false;
    }
    storage
        .schema_names_for_tenant(tenant)
        .is_ok_and(|names| names.is_empty())
}

fn prefetch_with(
    storage: &Storage,
    tenant: &str,
    want: u32,
    wait: bool,
) -> std::result::Result<(), SqlSurfaceError> {
    if storage.is_read_replica() || storage.is_temp_scoped() || validate_tenant(tenant).is_err() {
        return Ok(());
    }
    let want = want.clamp(1, MAX_OIDS_PER_CALL);
    match ensure_oid_headroom_with(storage, tenant, want, wait) {
        Ok(()) => Ok(()),
        Err(OidAllocError::Exhausted) => match ensure_oid_headroom_with(storage, tenant, 1, wait) {
            Ok(()) | Err(OidAllocError::Exhausted) => Ok(()),
            Err(e) => prefetch_failure(e, wait),
        },
        Err(e) => prefetch_failure(e, wait),
    }
}

fn prefetch_failure(e: OidAllocError, wait: bool) -> std::result::Result<(), SqlSurfaceError> {
    match e {
        // この文脈では先取りできない（writer を保持している等）。払い出し側の判定に委ねる。
        // 停止中も委ねる（OID を要る作成だけが `55000`。DML・`public` 向け DDL は拒否しない）。
        OidAllocError::Unavailable | OidAllocError::ReadOnly | OidAllocError::Suspended => Ok(()),
        OidAllocError::LockNotAvailable if !wait => Ok(()),
        // 待機中に文の期限が来ていたら `55P03` ではなく `57014`（writer 取得と同じ写像）。
        OidAllocError::LockNotAvailable => Err(crate::interrupt::lock_wait_error()),
        other => Err(SqlSurfaceError::from(other)),
    }
}

/// 文の入口が先取りする標準の個数。
pub(crate) const PREFETCH_WANT: u32 = OID_TXN_RESERVE;

#[cfg(test)]
mod tests;
