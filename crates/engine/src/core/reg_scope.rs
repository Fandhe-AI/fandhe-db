//! OID 別名型（`regtype`・`regproc`・`regnamespace`）の解決スコープを張る入口（Issue #4386）。
//!
//! - 対象は最上位の FROM なし定数 SELECT の実行だけ。DML・FROM つき SELECT・EXPLAIN・入れ子の実行では
//!   張らず、束縛が `0A000` で拒否する。
//! - 可視集合は文と同じ読み取り元（明示 Tx では共有 write txn）から、自テナントのキーだけを引いて作る。
//!   キャッシュ・準備済み文への保存はしない。

use super::EngineCore;
use crate::catalog::oid_ledger::{lookup_oid_in_txn, OidObjectKind};
use crate::policy::PolicyContext;
use crate::sql::allowlist::{SqlSurfaceError, ValidatedConstSelect};
use crate::sql::mode::SessionState;
use crate::sql::reg_resolve::{EnumEntry, RegMode, RegScope, RegSnapshot, MAX_REG_SNAPSHOT_ENUMS};
use crate::storage::read_source::ReadSource;

fn limit_exceeded() -> SqlSurfaceError {
    SqlSurfaceError::payload_too_large("too many visible objects for reg type resolution")
}

/// 可視集合の読み取り元。明示 Tx では文の読み取り元（`TxnReadSource`）に合わせる。
#[derive(Clone, Copy)]
pub(crate) enum RegSrc<'a> {
    /// 文ごとの確定済みスナップショット。
    Committed,
    /// `BEGIN` 時点のスナップショット。
    Snapshot(&'a redb::ReadTransaction),
    /// 共有 write txn（未 commit の変更が見える）。
    Writer(&'a redb::WriteTransaction),
}

impl EngineCore {
    /// 自テナントの可視集合を `src` から作る。`visible` は SCHEMA の USAGE 判定（不可視は載せない）。
    fn build_reg_snapshot<R: ReadSource>(
        &self,
        src: &R,
        tenant: &str,
        session: &SessionState,
        visible: &dyn Fn(&str) -> Result<bool, SqlSurfaceError>,
    ) -> Result<RegSnapshot, SqlSurfaceError> {
        let to_surface = crate::catalog::table_lookup_error;
        let mut snap = RegSnapshot::default();
        for elem in session.search_path().elems() {
            if let Some(n) = crate::sql::search_path::expand_elem(session, elem) {
                if !snap.search_path.contains(&n) {
                    snap.search_path.push(n);
                }
            }
        }
        snap.udf_names = session.udfs().lowercase_names();
        let schemas = crate::catalog::namespace::schema_names_for_tenant_in_txn(src, tenant)
            .map_err(to_surface)?;
        let mut push_enums =
            |schema: &str, schema_id: Option<u64>| -> Result<(), SqlSurfaceError> {
                let remaining = MAX_REG_SNAPSHOT_ENUMS.saturating_sub(snap.enums.len());
                let keys = crate::catalog::list_enum_type_keys_in(src, schema_id, remaining)
                    .map_err(to_surface)?
                    .ok_or_else(limit_exceeded)?;
                for key in keys {
                    let name = crate::catalog::namespace::relation_name_part(&key).to_string();
                    let (oid, array_oid) = if schema_id.is_some() {
                        let oid = lookup_oid_in_txn(src, tenant, OidObjectKind::EnumType, &key)
                            .map_err(to_surface)?;
                        let array = match oid {
                            Some(o) => lookup_oid_in_txn(
                                src,
                                tenant,
                                OidObjectKind::ArrayType,
                                &crate::catalog::oid_ddl::oid_key(o),
                            )
                            .map_err(to_surface)?,
                            None => None,
                        };
                        (oid, array)
                    } else {
                        (None, None)
                    };
                    snap.enums.push(EnumEntry {
                        schema: schema.to_string(),
                        name,
                        oid,
                        array_oid,
                    });
                }
                Ok(())
            };
        push_enums("public", None)?;
        let mut names = Vec::new();
        for (id, name) in &schemas {
            if crate::catalog::namespace::is_builtin_schema_name(name) || !visible(name)? {
                continue;
            }
            push_enums(name, Some(*id))?;
            names.push(name.clone());
        }
        snap.schemas = names;
        Ok(snap)
    }

    /// OID 別名型を含む最上位の FROM なし定数 SELECT のスコープを張る（含まない文は何もしない）。
    /// - 前提: `writer` があれば文と同じ共有 write txn（未 commit の型も見える）
    /// - エラー: 副作用がありうる呼び出し（採番・ルーチン）と同居する文は `0A000`（状態を変える前に拒否）
    pub(crate) fn enter_reg_scope(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        validated: &ValidatedConstSelect,
        src: RegSrc<'_>,
    ) -> Result<Option<RegScope>, SqlSurfaceError> {
        if !crate::sql::const_select::uses_reg_types(validated) {
            return Ok(None);
        }
        if crate::sql::const_select::calls_routine(validated, session.udfs()) {
            return Err(SqlSurfaceError::feature_not_supported(
                "reg type input and output cannot be combined with function calls that may write",
            ));
        }
        let tenant = ctx.tenant_id();
        let writer = match src {
            RegSrc::Writer(w) => Some(w),
            _ => None,
        };
        let visible = |name: &str| self.schema_visible_for_src(ctx, session, name, writer);
        let snap = match src {
            RegSrc::Writer(w) => self.build_reg_snapshot(w, tenant, session, &visible)?,
            RegSrc::Snapshot(r) => self.build_reg_snapshot(r, tenant, session, &visible)?,
            RegSrc::Committed => {
                let rt = self
                    .storage
                    .begin_read()
                    .map_err(|_| SqlSurfaceError::Internal {
                        detail: "internal error".to_string(),
                    })?;
                self.build_reg_snapshot(rt.raw_txn(), tenant, session, &visible)?
            }
        };
        Ok(Some(RegScope::enter(RegMode::Values(std::sync::Arc::new(
            snap,
        )))))
    }

    /// 最上位の FROM なし定数 SELECT の実行（OID 別名型のスコープを張ってから本体へ渡す）。
    pub(crate) fn execute_const_select_top(
        &self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        validated: &ValidatedConstSelect,
        writer: Option<&redb::WriteTransaction>,
        reg_src: RegSrc<'_>,
    ) -> Result<crate::sql::SqlOutcome, SqlSurfaceError> {
        let _reg = self.enter_reg_scope(ctx, session, validated, reg_src)?;
        self.execute_const_select_src(ctx, session, validated, writer)
    }
}
