//! 準備済み文の再 Parse の照合（`EngineCore::refresh_prepared_src_view`）が `$n` の型の食い違いを見つけたとき、
//! 拒否の SQLSTATE を PostgreSQL の再計画に揃えて細かくする診断（Issue #3824・SQL-80 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md`）。
//!
//! 呼び出し元は `refresh_prepared_src_view` の `param_types` 食い違いの分岐だけで、Bind・Describe(S) が通る。
//! ここは拒否を別の拒否へ置き換えるだけで、受理は一切広げない（fail-closed）。判定順は次のとおり。
//!
//! 1. Parse 時に列へ解決していた `$n` が再 Parse で列に解決できなくなった（列を引けない出現がある）なら、名前を含まない
//!    固定文言の `42703`（[`SqlSurfaceError::PreparedColumnVanished`]）。
//! 2. Parse 時の型を宣言として再 Parse し直し、返ったエラーが型の食い違い（`42804`・`42883`）ならそれを返す。
//! 3. それ以外（再 Parse が成功する・許可リスト外のエラー・宣言へ写せない型）は従来どおり `0A000`。
//!
//! 判定に使うのは再 Parse が自テナントの重ね見で計算した結果だけで、新しいカタログ照会を足さない
//! （他テナントの存在情報を応答へ出さない）。

use super::{EngineCore, PathSnap, PreparedSql};
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::exec::ColumnMeta;
use crate::sql::mode::SessionState;
use crate::sql::params::{DeclaredParamType, PreparedParamType};
use crate::sql::txn_overlay::NonTableProbe;

/// 列に解決していたスロットが、再 Parse で列に解決できなくなった（`Text`・`Declared`・`VectorText` へ倒れた）か。
/// 倒れたスロットが列を引けなかった出現を持つ（`new_unresolved`）ときだけ「消えた」と認める。共有 `$n` の型の統合失敗
/// （列は在るが種別が割れた）でも `Text` へ倒れるため、型の変化だけでは消失と推定しない。
/// 件数が違う場合は判定しない（`false`）。
pub(super) fn vanished_param_column(
    old: &[PreparedParamType],
    new: &[PreparedParamType],
    new_unresolved: &[bool],
) -> bool {
    old.len() == new.len()
        && old.len() == new_unresolved.len()
        && old.iter().zip(new).zip(new_unresolved).any(|((o, n), u)| {
            *u && matches!(o, PreparedParamType::Column(ColumnMeta::Scalar { .. }))
                && !matches!(n, PreparedParamType::Column(_))
        })
}

/// Parse 時に公告した型を宣言型へ写す（wire-server が公告する OID と同じ規則）。宣言があればそれを優先する。
/// 写せない型（ベクトル系・配列・ENUM・BIT・式列）は `None`（再解析を諦めて `0A000` に倒す）。
pub(super) fn declared_from_advertised(
    advertised: &PreparedParamType,
    declared: Option<DeclaredParamType>,
) -> Option<DeclaredParamType> {
    use crate::catalog::ColumnType as C;
    use DeclaredParamType as D;
    if declared.is_some() {
        return declared;
    }
    match advertised {
        PreparedParamType::Text => Some(D::Text),
        PreparedParamType::VectorText => None,
        PreparedParamType::Declared(d) => Some(*d),
        PreparedParamType::Column(ColumnMeta::Id) => Some(D::Numeric),
        PreparedParamType::Column(ColumnMeta::Scalar { ty, .. }) => match ty {
            C::Text => Some(D::Text),
            C::Varchar(_) => Some(D::Varchar),
            C::Bpchar(_) => Some(D::Bpchar),
            C::SmallInt => Some(D::Int2),
            C::Integer => Some(D::Int4),
            C::BigInt => Some(D::Int8),
            C::Real => Some(D::Float4),
            C::Double => Some(D::Float8),
            C::Boolean => Some(D::Bool),
            C::Numeric { .. } => Some(D::Numeric),
            C::Date => Some(D::Date),
            C::Timestamp => Some(D::Timestamp),
            C::TimestampTz => Some(D::TimestampTz),
            C::Interval => Some(D::Interval),
            C::Time => Some(D::Time),
            C::Bytea => Some(D::Bytea),
            C::Uuid => Some(D::Uuid),
            C::Json => Some(D::Json),
            C::Jsonb => Some(D::Jsonb),
            _ => None,
        },
        PreparedParamType::Column(_) => None,
    }
}

/// 再解析のエラーのうち、そのまま返してよい型の食い違い（名前を含まない `$n` と型名だけの文言）。
pub(super) fn is_passthrough_type_error(e: &SqlSurfaceError) -> bool {
    matches!(
        e,
        SqlSurfaceError::DatatypeMismatch { .. } | SqlSurfaceError::UndefinedFunction { .. }
    )
}

impl EngineCore {
    /// `$n` の型が Parse 時から変わった準備済み文の拒否を、PostgreSQL の再計画に揃えた SQLSTATE にする。
    /// `fallback` は従来の拒否（`0A000`）。受理へは倒さない。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn diagnose_param_type_change(
        &self,
        session: &SessionState,
        prepared: &PreparedSql,
        new_types: &[PreparedParamType],
        new_unresolved: &[bool],
        source_sql: &str,
        path_src: Option<PathSnap<'_>>,
        probe: Option<&dyn NonTableProbe>,
        fallback: SqlSurfaceError,
    ) -> SqlSurfaceError {
        if vanished_param_column(&prepared.param_types, new_types, new_unresolved) {
            return SqlSurfaceError::PreparedColumnVanished;
        }
        if prepared.param_types.len() != prepared.declared.len() {
            return fallback;
        }
        let mut parse_time = Vec::with_capacity(prepared.param_types.len());
        for (adv, decl) in prepared.param_types.iter().zip(&prepared.declared) {
            match declared_from_advertised(adv, *decl) {
                Some(d) => parse_time.push(Some(d)),
                None => return fallback,
            }
        }
        let _session_tz_scope =
            crate::datetime::SessionTimeZoneScope::enter(session.time_zone().clone());
        match self.parse_sql_prepared_in_session_inner(
            session,
            source_sql,
            &parse_time,
            path_src,
            probe,
            &std::cell::Cell::new(false),
        ) {
            Err(e) if is_passthrough_type_error(&e) => e,
            _ => fallback,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::ColumnType;

    fn scalar(ty: ColumnType) -> PreparedParamType {
        PreparedParamType::Column(ColumnMeta::Scalar {
            name: "k".to_string(),
            ty,
        })
    }

    #[test]
    fn vanished_when_a_scalar_column_slot_falls_back_with_an_unresolved_occurrence() {
        let old = [
            PreparedParamType::Column(ColumnMeta::Id),
            scalar(ColumnType::Text),
        ];
        let hit = [false, true];
        assert!(vanished_param_column(
            &old,
            &[
                PreparedParamType::Column(ColumnMeta::Id),
                PreparedParamType::Text
            ],
            &hit
        ));
        assert!(vanished_param_column(
            &old,
            &[
                PreparedParamType::Column(ColumnMeta::Id),
                PreparedParamType::Declared(DeclaredParamType::Text)
            ],
            &hit
        ));
        // 列を引けない出現が無い（共有 `$n` の統合失敗）・列のまま・件数違いは「消えた」ではない。
        assert!(!vanished_param_column(
            &old,
            &[
                PreparedParamType::Column(ColumnMeta::Id),
                PreparedParamType::Text
            ],
            &[false, false]
        ));
        assert!(!vanished_param_column(
            &old,
            &[PreparedParamType::Text, scalar(ColumnType::BigInt)],
            &[true, true]
        ));
        assert!(!vanished_param_column(
            &old,
            &[PreparedParamType::Text],
            &[true]
        ));
        assert!(!vanished_param_column(
            &[PreparedParamType::Text],
            &[PreparedParamType::VectorText],
            &[true]
        ));
    }

    #[test]
    fn declared_mapping_follows_the_advertised_oid_rules() {
        use DeclaredParamType as D;
        let m = |t: ColumnType| declared_from_advertised(&scalar(t), None);
        assert_eq!(m(ColumnType::Integer), Some(D::Int4));
        assert_eq!(m(ColumnType::BigInt), Some(D::Int8));
        assert_eq!(m(ColumnType::SmallInt), Some(D::Int2));
        assert_eq!(m(ColumnType::Text), Some(D::Text));
        assert_eq!(m(ColumnType::Varchar(None)), Some(D::Varchar));
        assert_eq!(m(ColumnType::Boolean), Some(D::Bool));
        assert_eq!(m(ColumnType::Vector(3)), None);
        assert_eq!(
            declared_from_advertised(&PreparedParamType::Column(ColumnMeta::Id), None),
            Some(D::Numeric)
        );
        assert_eq!(
            declared_from_advertised(&PreparedParamType::Text, None),
            Some(D::Text)
        );
        assert_eq!(
            declared_from_advertised(&PreparedParamType::VectorText, None),
            None
        );
        // 宣言があれば推論型より優先する。
        assert_eq!(
            declared_from_advertised(&scalar(ColumnType::Text), Some(D::Int8)),
            Some(D::Int8)
        );
    }

    #[test]
    fn only_type_mismatch_errors_pass_through() {
        assert!(is_passthrough_type_error(
            &SqlSurfaceError::DatatypeMismatch {
                detail: String::new()
            }
        ));
        assert!(!is_passthrough_type_error(
            &SqlSurfaceError::PreparedColumnVanished
        ));
        assert!(!is_passthrough_type_error(
            &EngineCore::refresh_incompatible()
        ));
    }
}
