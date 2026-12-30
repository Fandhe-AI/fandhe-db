//! 持ち越したカーソル（`WITH HOLD`）の前提を、操作ごとに **1 つの読み取り源** で照合し直す再検査のコア
//! （ADR `docs/design/sql-cursor-with-hold.md` D4「権限・定義・可視性の再検査」と「照合の基準」・Issue #3573）。
//!
//! 宣言時の前提（参照先の定義の指紋・権限の要求・可視性の指紋・読み手のロール）を [`HeldCursorPremise`] に
//! 記録し、`FETCH`／`MOVE`／Describe／中断 portal の再開のたびに「ロール・コンテキスト → 定義 → 切替先ロール →
//! 権限 → 可視性」の順で照合し直す。全段は入口で開いた読み取り源 `src` を受け取り、段の内側で読み取り Tx を
//! 開かない（段ごとに別の読み取りを使うと、定義の狭め置換と `SELECT` 付与が同じ commit で確定したとき、どの
//! 確定状態でも許されなかった組で照合が通って保持行を返す: P0）。
//!
//! 呼び出し元: `DECLARE ... WITH HOLD` が [`capture_premise_in_txn`] を呼び（#4401）、held 登録簿の個体への
//! `FETCH`／`MOVE`（Tx 外・明示 Tx 内）が [`recheck_at_operation`] を呼ぶ（#4402）。Describe・最初の Execute・
//! 中断 portal の再開は `EngineCore` の公開入口経由で同じ照合を呼ぶ（#4405）。
//!
//! 契約（spec: WIRE-27・RLS-7・SQL-40）:
//! - 失敗は [`HeldCursorInvalidated`] で、行は返さない。閉じる失敗（`42501`・`55000`）とカーソルを残す
//!   ロールの不一致（`RoleMismatch`、`34000`）を型で分ける。
//! - 照合できなかった場合（読み取りの失敗・上限超過）は「変化なし」に倒さず `55000` で閉じる（fail-closed）。
//!   内部の原因は載せない（relation 名・ロール ID・テナントを含めない）。
//! - カタログ由来の入力は必ず引数の読み取り源から読む。
//! - テナントは宣言したセッションのもの。他テナントの状態は結果を変えず、`table_generation` は使わない
//!   （他テナントの書き込みの有無を観測させない）。

use crate::catalog::policy::PolicyCommand;
use crate::catalog::privilege::owner::{is_owner_in_txn, InheritedOwnership};
use crate::catalog::privilege::PrivilegeObject;
use crate::catalog::privilege::{
    relation_definition_fingerprint_in_txn, relation_exists_in_txn, schema_privileges_in_txn,
    RelationFingerprintEntry, RelationIdentity, MAX_IDENTITY_BYTES, MAX_IDENTITY_RELATIONS,
};
use crate::catalog::relation_revision::RELATION_REVISION_RETAINED_BYTES;
use crate::catalog::role::{
    role_set_reachability_in_txn, roles_exist_by_ids_in_txn, SetReachability,
};
use crate::catalog::row_security::row_security_state_in_txn;
use crate::catalog::visibility_revision::{
    visibility_revisions_in_txn, VISIBILITY_REVISIONS_RETAINED_BYTES,
};
use crate::catalog::CatalogError;
use crate::policy::PolicyContext;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::lexer::Token;
use crate::sql::mode::SessionState;
use crate::sql::policy_applicability::{decide, PolicyActor, PolicyDecision};
use crate::sql::privilege_gate::columns::Want;
use crate::sql::privilege_gate::read::GateRecord;
use crate::sql::privilege_gate::{read, Principal};
use crate::sql::udf_call::ExprArith;
use crate::storage::read_source::ReadSource;
use crate::storage::Storage;

/// 再検査の結果のうち `Ok` 以外。結線側が追加の状態を持たずに ADR D4 の結果へ写せるよう、カーソルを閉じるもの
/// （[`Self::PrivilegeLost`] `42501`・[`Self::PremiseChanged`] `55000`）と、残すもの（[`Self::RoleMismatch`] `34000`）を
/// 型で分ける。閉じるか否かは [`Self::closes_cursor`] が返す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeldCursorInvalidated {
    /// 権限・切替先ロールの資格が失われた（固定文言の `42501`。カーソルを閉じる）。
    PrivilegeLost,
    /// 参照先の消失・定義の変化・可視性の変化、または照合できなかった（固定文言の `55000`。カーソルを閉じる）。
    PremiseChanged,
    /// 操作したセッションのロールが宣言時のロールと異なる（`34000`。不在と同じ扱いで、**カーソルを残す**。存在情報を
    /// 漏らさないため、他のロールのカーソルを閉じも `42501`・`55000` にもしない。行は返さない）。
    RoleMismatch,
}

impl HeldCursorInvalidated {
    /// 利用者へ返すエラー。文言は固定で、カーソル名・relation 名・ロール ID・テナントを含めない。
    pub(crate) fn into_error(self) -> SqlSurfaceError {
        match self {
            Self::PrivilegeLost => SqlSurfaceError::RelationPermissionDenied,
            Self::PremiseChanged => SqlSurfaceError::CursorNoLongerValid,
            Self::RoleMismatch => SqlSurfaceError::invalid_cursor_name(),
        }
    }

    /// 失敗したカーソルを閉じるか。ロールの不一致（`34000`）だけは残し、他は閉じる。
    pub(crate) const fn closes_cursor(self) -> bool {
        !matches!(self, Self::RoleMismatch)
    }
}

/// 可視性の指紋 1 件（表 1 つ分）。利用者ポリシーを適用するかの判定とその入力、適用しうるポリシー定義の符号化。
#[derive(Debug, Clone, PartialEq, Eq)]
struct VisibilityPrint {
    relation: String,
    /// 行セキュリティの `ENABLE`／`FORCE`（ADR D4。判定が同じ結果でも `FORCE` の切替を見逃さない）。
    enabled: bool,
    forced: bool,
    /// 現在のロールが表の所有者か（所有者表を `src` から引く。旧所有者に明示 `SELECT` が残る所有者変更で
    /// ACL・可視性が同じでも失効させる）。
    is_owner: bool,
    /// 現在のロールが INHERIT の閉包で表の所有者に届くか（権限側の所有者の暗黙権限と同じ規則。メンバーシップの
    /// 剥奪を検知する。判定 `decide` へは渡さない: 読み取り側も所有者を常に偽とするため）。
    inherits_owner: bool,
    /// RLS の状態（`ENABLE`／`FORCE`）が実際に変わるたびに進む版（元に戻す変更を検知する。#4503）。
    state_revision: u64,
    /// 読み取りに効くポリシーの変更で進む版。判定が `Apply` でない表は 0 に固定する。
    policy_revision: u64,
    /// 判定入力の `actor.bypass_rls`。
    bypass_rls: bool,
    /// 判定入力の `actor.row_security`（宣言時と再検査時の値を比較に含める。行セキュリティが無効な表でも切替を見逃さない）。
    row_security: bool,
    /// `policy_applicability::decide` の結果（0: Skip、1: Apply、2: RejectRowSecurityOff）。
    decision: u8,
    /// `SELECT` の可視性に効くポリシー定義の符号化（読み取り側の `compose_layer` が SELECT で拾う `SELECT`／`ALL` のみ。
    /// 判定が `Apply` の表だけ記録し、`Skip`・拒否の表と書き込み専用ポリシーは記録しない）。
    policies: Vec<Vec<u8>>,
}

/// 宣言時の前提の記録。held 登録簿のカーソルが持ち、操作ごとに [`recheck_in_txn`] へ渡す。
#[derive(Debug, Clone)]
pub(crate) struct HeldCursorPremise {
    tenant: String,
    /// 宣言時の行可視性のコンテキスト（テナントと許可可視性）。操作時のコンテキストと完全一致するときだけ再検査へ進む
    /// （許可可視性が `Private` を含む宣言から `Public` のみへ狭まったセッションが、宣言時の行を読み続けない）。
    ctx: PolicyContext,
    /// 宣言時に権限ゲートが ACL を引く主体だったか（`Principal::needs_acl_lookup`）。操作時と違えば `RoleMismatch`
    /// （所有者相当・未束縛だった宣言を、権限を引く主体で再検査して要求の欠けた記録で通さない）。
    needs_acl: bool,
    session_role_id: Option<u64>,
    current_role_id: Option<u64>,
    /// 内側 SELECT が名指しした relation（ビューは展開前の名前）。定義の指紋の起点。
    roots: Vec<String>,
    /// 定義の指紋（起点から入れ子まで辿った全 relation の同一性・実表の定義・定義の版。#3600 の
    /// `relation_definition_fingerprint_in_txn`）。版は作成・定義変更のたびに進むので、同じ定義で作り直した
    /// relation（`DROP` → `CREATE`）や、定義を置き換えて元へ戻した場合も食い違う。保持量は [`MAX_IDENTITY_BYTES`] で打ち切る。
    fingerprint: Vec<RelationFingerprintEntry>,
    /// 利用者が書いた名前（起点）が属する SCHEMA（`#<id>.` キーのもの。宣言時に USAGE を確認した対象。展開先は含めない）。操作ごとに USAGE を
    /// 引き直す。
    schema_ids: Vec<u64>,
    /// 権限ゲートへ渡した要求。`evaluate_in_txn` へそのまま渡す。
    wants: Vec<Want>,
    tokens: Vec<Token>,
    parsed_relations: Vec<String>,
    visibility: Vec<VisibilityPrint>,
    /// 記録全体の概算保持バイト数（取得時に計算。ADR D5 の課金）。
    retained_bytes: usize,
}

impl HeldCursorPremise {
    /// 再検査用の記録全体（定義・権限の要求・トークン列・可視性の指紋・relation のキー）の概算保持バイト数。
    /// #3340 の `DECLARE` が、行集合の生成前に接続の 16 MiB 予算（`remaining_bytes`）から差し引く。
    pub(crate) fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }
}

/// `String` 1 件の概算（ヘッダ＋確保容量）。内容の長さではなく `capacity()` を課金する（入力 `String` は確保容量ごと
/// 保持するため、余剰容量も実保持量に数える）。
fn string_bytes(s: &String) -> usize {
    std::mem::size_of::<String>().saturating_add(s.capacity())
}

/// `Vec` の余剰容量（`capacity - len` 要素分）のバイト数。要素ごとの概算は `len` 件分しか数えないため、確保済みで
/// 未使用の領域をここで足す。
fn spare_bytes(capacity: usize, len: usize, elem_size: usize) -> usize {
    capacity.saturating_sub(len).saturating_mul(elem_size)
}

/// トークン 1 件の概算（enum 本体＋文字列を持つ variant の確保容量）。
fn token_bytes(t: &Token) -> usize {
    // 文字列を所有する variant を網羅する。`_` を使わず全 variant を列挙し、variant の追加時にコンパイルで計上漏れを検出する。
    let heap = match t {
        Token::Ident(s)
        | Token::QuotedBoolWord(s)
        | Token::QuotedCollationName(s)
        | Token::StringLiteral(s)
        | Token::Number(s)
        | Token::QuotedNull(s)
        | Token::TimeValue(s)
        | Token::QualifiedStar { qualifier: s } => s.capacity(),
        Token::QualifiedIdent { qualifier, name } => {
            qualifier.capacity().saturating_add(name.capacity())
        }
        Token::Keyword(_)
        | Token::QuotedDollarUser
        | Token::SessionValue(_)
        | Token::Punct(_)
        | Token::NamedArgArrow
        | Token::Arrow
        | Token::ArrowText
        | Token::HashArrow
        | Token::HashArrowText
        | Token::HashMinus
        | Token::JsonContains
        | Token::JsonPathExists
        | Token::JsonPathMatch
        | Token::JsonContainedBy
        | Token::JsonExists
        | Token::JsonExistsAny
        | Token::JsonExistsAll
        | Token::ArrayOverlap
        | Token::RegexMatch
        | Token::RegexMatchCi
        | Token::RegexNotMatch
        | Token::RegexNotMatchCi
        | Token::TypeCast
        | Token::Concat
        | Token::DistanceOp(_)
        | Token::BitDistanceOp(_)
        | Token::Le
        | Token::Ge
        | Token::Param(_) => 0,
    };
    std::mem::size_of::<Token>().saturating_add(heap)
}

/// 権限の要求 1 件の概算（列名の一覧を含む）。
fn want_bytes(w: &Want) -> usize {
    let cols = match &w.cols {
        crate::sql::privilege_gate::columns::ColumnSpec::Names(names) => names
            .iter()
            .fold(0usize, |a, n| a.saturating_add(string_bytes(n)))
            .saturating_add(spare_bytes(
                names.capacity(),
                names.len(),
                std::mem::size_of::<String>(),
            )),
        _ => 0,
    };
    std::mem::size_of::<Want>()
        .saturating_add(w.relation.capacity())
        .saturating_add(cols)
}

/// 記録の各フィールドの概算を合算する（飽和加算）。保持する `Vec`・`String` は確保容量（`capacity()`）で課金する
/// （宣言時の入力を確保容量ごと保持するため、長さだけで数えると余剰容量の分だけ接続の予算を超えうる）。
fn estimate_retained_bytes(p: &HeldCursorPremise) -> usize {
    let mut total = std::mem::size_of::<HeldCursorPremise>()
        .saturating_add(p.tenant.capacity())
        .saturating_add(p.ctx.tenant_id().len());
    for v in [&p.roots, &p.parsed_relations] {
        for r in v {
            total = total.saturating_add(string_bytes(r));
        }
        total = total.saturating_add(spare_bytes(
            v.capacity(),
            v.len(),
            std::mem::size_of::<String>(),
        ));
    }
    for e in &p.fingerprint {
        total = total
            .saturating_add(e.name.capacity())
            .saturating_add(std::mem::size_of::<RelationFingerprintEntry>())
            .saturating_add(match &e.identity {
                RelationIdentity::View(b) | RelationIdentity::MaterializedView(b) => b.capacity(),
                RelationIdentity::Missing
                | RelationIdentity::Table
                | RelationIdentity::TableSchema(_) => 0,
            })
            .saturating_add(e.table_definition.capacity());
    }
    total = total.saturating_add(spare_bytes(
        p.fingerprint.capacity(),
        p.fingerprint.len(),
        std::mem::size_of::<RelationFingerprintEntry>(),
    ));
    total = total.saturating_add(
        p.schema_ids
            .capacity()
            .saturating_mul(std::mem::size_of::<u64>()),
    );
    total = p
        .wants
        .iter()
        .fold(total, |a, w| a.saturating_add(want_bytes(w)))
        .saturating_add(spare_bytes(
            p.wants.capacity(),
            p.wants.len(),
            std::mem::size_of::<Want>(),
        ));
    total = p
        .tokens
        .iter()
        .fold(total, |a, t| a.saturating_add(token_bytes(t)))
        .saturating_add(spare_bytes(
            p.tokens.capacity(),
            p.tokens.len(),
            std::mem::size_of::<Token>(),
        ));
    for v in &p.visibility {
        total = total
            .saturating_add(std::mem::size_of::<VisibilityPrint>())
            .saturating_add(v.relation.capacity());
        for pol in &v.policies {
            total = total
                .saturating_add(std::mem::size_of::<Vec<u8>>())
                .saturating_add(pol.capacity());
        }
        total = total.saturating_add(spare_bytes(
            v.policies.capacity(),
            v.policies.len(),
            std::mem::size_of::<Vec<u8>>(),
        ));
    }
    total.saturating_add(spare_bytes(
        p.visibility.capacity(),
        p.visibility.len(),
        std::mem::size_of::<VisibilityPrint>(),
    ))
}

/// 起点・要求の名前の件数が閉包の上限（`MAX_IDENTITY_RELATIONS`）を超えたときの `54000`。
fn too_many_relations() -> SqlSurfaceError {
    SqlSurfaceError::payload_too_large("referenced relation definitions exceed the limit")
}

/// 定義の指紋の取得で起きたカタログエラーの写像。件数・合計バイトの上限超過は他の件数上限と同じ `54000`。
fn lookup_error(e: CatalogError) -> SqlSurfaceError {
    match e {
        CatalogError::ViewLimitExceeded(_) => {
            SqlSurfaceError::payload_too_large("referenced relation definitions exceed the limit")
        }
        other => crate::catalog::table_lookup_error(other),
    }
}

/// 定義の指紋が占める保持量（同一性・実表の定義・版）。可視性の指紋の予算の起点になり、指紋全体で 1 つの上限
/// （ADR D5。[`MAX_IDENTITY_BYTES`]）に収める。指紋の計算自体が同じ上限で打ち切るため、ここでは合算だけを行う。
fn fingerprint_bytes(entries: &[RelationFingerprintEntry]) -> usize {
    entries.iter().fold(0usize, |a, e| {
        a.saturating_add(e.identity.retained_bytes())
            .saturating_add(e.table_definition.len())
            .saturating_add(RELATION_REVISION_RETAINED_BYTES)
    })
}

/// 可視性の指紋と読み取りの適用判定に渡す判定主体。宣言時（[`capture_premise_in_txn`]）と再検査
/// （[`recheck_in_txn`]）が必ずこの関数を通す唯一の取得点。
///
/// 前提（結線条件）: 現状 `PolicyActor::from_session` は `bypass_rls` を常に `false`（利用者ポリシーを適用する側）
/// にし、読み取り側の判定も同じ値を使う。`BYPASSRLS` のロール属性が読み取りの判定に効くようになる際は、
/// 読み取り判定とこの関数が同じ読み取り源（`src`）から実属性を取得する処理を共有しなければならない。
/// 再検査だけ固定値のままだと、属性の剥奪の前後で指紋が同じになり検知できない。
fn visibility_actor(session: &SessionState) -> PolicyActor {
    PolicyActor::from_session(session)
}

/// 読み取りの可視性に効くポリシー定義の符号化。読み取り側 `compose_layer` が SELECT で評価する入力（PERMISSIVE／
/// RESTRICTIVE の別と `USING` 式とその計算の版）だけを含め、`WITH CHECK`・名前・内部 ID・対象ロール・参照列は含めない
/// （書き込み専用の変更で `ALL` ポリシーの `WITH CHECK` が変わっても、読み取りの可視性は変わらないため閉じない）。
fn encode_select_visibility(def: &crate::catalog::policy::PolicyDef) -> Vec<u8> {
    let mut out = vec![u8::from(def.permissive)];
    match &def.using_sql {
        Some(sql) => {
            // 式の有無（0 は無し）を、計算の版ごとに別の値で表す。
            out.push(match def.arith {
                ExprArith::Float => 1,
                ExprArith::Typed => 2,
            });
            out.extend_from_slice(&(sql.len() as u64).to_le_bytes());
            out.extend_from_slice(sql.as_bytes());
        }
        None => out.push(0),
    }
    out
}

/// 可視性の指紋を `src` で計算する。宣言時（[`capture_premise_in_txn`]）と再検査（[`recheck_in_txn`]）が共有する
/// 唯一の計算点。判定は `policy_applicability::decide` を通す。所有者は現在ロールから同じ読み取り源で引く（ロール未束縛は非所有者）。
fn visibility_in_txn<R: ReadSource>(
    src: &R,
    tenant: &str,
    actor: &PolicyActor,
    entries: &[RelationFingerprintEntry],
    used_bytes: usize,
) -> Result<Vec<VisibilityPrint>, SqlSurfaceError> {
    let mut out = Vec::new();
    let mut total_bytes = used_bytes;
    // INHERIT の閉包は 1 回の照合につき 1 回だけ、同じ読み取り源から作る（表が無ければ引かない）。
    let mut ownership: Option<InheritedOwnership> = None;
    for RelationFingerprintEntry { name, identity, .. } in entries {
        // ポリシーが付くのは表だけ。ビュー・matview は基底表の指紋が覆う。
        if !matches!(identity, RelationIdentity::Table) {
            continue;
        }
        total_bytes = total_bytes.saturating_add(VISIBILITY_REVISIONS_RETAINED_BYTES);
        if total_bytes > MAX_IDENTITY_BYTES {
            return Err(SqlSurfaceError::payload_too_large(
                "referenced relation definitions exceed the limit",
            ));
        }
        let state = row_security_state_in_txn(src, tenant, name).map_err(lookup_error)?;
        // 所有者判定は宣言時・再検査時とも同じ読み取り源から引く。ロール未束縛は所有者でない（fail-closed 側）。
        let is_owner = match actor.current_role_id {
            Some(role) => is_owner_in_txn(src, tenant, &PrivilegeObject::Table(name.clone()), role)
                .map_err(lookup_error)?,
            None => false,
        };
        if ownership.is_none() {
            ownership = Some(
                InheritedOwnership::for_role_in_txn(src, tenant, actor.current_role_id)
                    .map_err(lookup_error)?,
            );
        }
        let inherits_owner = match &ownership {
            Some(o) => o
                .owns_in_txn(src, tenant, &PrivilegeObject::Table(name.clone()))
                .map_err(lookup_error)?,
            None => false,
        };
        let (state_revision, policy_revision_raw) =
            visibility_revisions_in_txn(src, name, tenant).map_err(lookup_error)?;
        // 読み取り側 `row_policy::policies_apply` も所有者を常に偽にする。所有者の免除を結線するなら、両側が
        // `InheritedOwnership` を同じ読み取り源で使うこと（再検査だけ真を渡すとゲートが読み取りより緩む）。
        let decision = match decide(state, actor, false) {
            PolicyDecision::Skip => 0u8,
            PolicyDecision::Apply => 1,
            PolicyDecision::RejectRowSecurityOff => 2,
        };
        let mut policies = Vec::new();
        // 利用者ポリシーを適用しない表（Skip・拒否）は読み取りの可視性に定義が効かないので記録しない。
        let defs = if decision == 1 {
            let listed = crate::catalog::policy::list_policies_in_source(src, tenant, name)
                .map_err(lookup_error)?;
            // 読み取りと同じ判定点で、現在ロールに効かない定義を除く。メンバーシップの変更は指紋に現れる。
            crate::sql::policy_applicability::retain_applicable_for(
                src,
                tenant,
                actor.current_role_id,
                listed,
                &[PolicyCommand::Select],
            )
            .map_err(|e| match e {
                crate::sql::policy_applicability::NotApplicable::RoleUnbound => {
                    SqlSurfaceError::feature_not_supported(
                        crate::sql::policy_applicability::MSG_ROLE_UNBOUND,
                    )
                }
                crate::sql::policy_applicability::NotApplicable::Unresolvable => {
                    SqlSurfaceError::Internal {
                        detail: "row-level security policy could not be applied".to_string(),
                    }
                }
            })?
        } else {
            Vec::new()
        };
        for def in &defs {
            // 読み取り側 `compose_layer` の SELECT と同じ適用条件（書き込み専用ポリシーは除く）。
            if def.command != PolicyCommand::Select && def.command != PolicyCommand::All {
                continue;
            }
            let bytes = encode_select_visibility(def);
            total_bytes = total_bytes.saturating_add(bytes.len());
            if total_bytes > MAX_IDENTITY_BYTES {
                return Err(SqlSurfaceError::payload_too_large(
                    "referenced relation definitions exceed the limit",
                ));
            }
            policies.push(bytes);
        }
        let policy_revision = if decision == 1 {
            policy_revision_raw
        } else {
            0
        };
        // 名前順の並びは改名で入れ替わる。適用ポリシーは集合として比較するため符号化済みの定義で整列する。
        policies.sort();
        out.push(VisibilityPrint {
            relation: name.clone(),
            enabled: state.enabled,
            forced: state.forced,
            is_owner,
            inherits_owner,
            state_revision,
            policy_revision,
            bypass_rls: actor.bypass_rls,
            row_security: actor.row_security,
            decision,
            policies,
        });
    }
    Ok(out)
}

/// 宣言時の前提を、宣言と同じ読み取り源 `src` 1 つで記録する（#3340 の `DECLARE` が、行の生成と同じ読み取り源で呼ぶ）。
/// **契約**: 読み取り源は、ゲートの記録 `record` が持つ `src`（宣言時のゲートが評価した読み取り源。型で結ばれ、別の読み取り源は渡せない）。
/// その `src` が、カーソルの行を生成した読み取り源と同一であること（行の生成との一致は #3340 の結線の責務。別の・古い読み取り源だと、
/// 実際に読んだ表が不在扱いになって要求から外れ、ACL の再検査の対象にならない）。`roots` には利用者が書いた名前を過不足なく渡す（SCHEMA の USAGE の再検査は `roots` だけから導く）。
/// `parsed_relations` だけに入れた名前（ビューの展開先など）は USAGE の再検査の対象にならないため、利用者が書いた
/// `sc.t` を `parsed_relations` にだけ渡すと、`sc` の USAGE の取り消しを検知できない（結線側 #3340 の責務）。
/// 起点が解決できない（`Missing`）なら `55000`、保持量の上限超過は `54000`（`DECLARE` を失敗させる）。
pub(crate) fn capture_premise_in_txn<R: ReadSource>(
    ctx: &PolicyContext,
    session: &SessionState,
    roots: Vec<String>,
    record: GateRecord<'_, R>,
) -> Result<HeldCursorPremise, SqlSurfaceError> {
    // 読み取り源は記録が持つ（宣言時のゲートが評価した `src`）。別の読み取り源を渡す引数は無い。
    let src = record.src();
    let tenant = ctx.tenant_id();
    let needs_acl = Principal::from_session(session).needs_acl_lookup();
    // 権限ゲートが ACL を引く主体（束縛済みで運用者権限なし）では、ゲートが評価した全参照先（記録の `names`。解決済みトークン列から
    // 収集した名前 ∪ 解析が確認した名前）と、呼び出し元が渡した起点のそれぞれに `SELECT` の要求が記録されていること。要求が欠けた
    // 記録は、`REVOKE` 後も再検査が空の要求で通ってしまう（fail-closed に拒否する）。ここでは名前を導き直さず、記録だけを見る。
    if needs_acl
        && roots
            .iter()
            .map(String::as_str)
            .chain(record.parsed_relations().iter().map(String::as_str))
            .chain(record.names().iter().map(String::as_str))
            .any(|n| !record.has_select_requirement(n))
    {
        return Err(SqlSurfaceError::Internal {
            detail: "cursor premise lacks a privilege requirement".to_string(),
        });
    }
    // SCHEMA の `USAGE` の再検査の対象は、ゲートが評価した名前から導いて記録した SCHEMA（`record.schema_ids()`）。ビューの展開先は
    // ゲートが評価しないので含まれない（展開先の `USAGE` は呼び出し時に要求されず、含めると宣言が通るのに最初の再検査が `42501` になる）。
    let schema_ids = record.schema_ids().to_vec();
    let (wants, tokens, parsed_relations) = record.into_parts();
    // 権限の要求の件数・列数の上限は、宣言時のゲートと同じ検査を通す（untrusted 入力）。
    read::recorded_relation_names(&wants)?;
    crate::sql::privilege_gate::columns::check_explicit_count(&wants)?;
    // 起点は呼び出し元が渡した名前、解析が実在を確認した名前、権限の要求の名前のうち同じ読み取り源で実在が確認できたものの和に
    // する（ADR D4）。権限の再判定が見る relation の定義・可視性も同じ閉包で照合するため、要求に現れる名前が閉包から漏れない。
    // トークン走査由来の名前候補は構文語・別名の誤分類がありうるので、権限ゲート（`evaluate_in_txn`）と同じく、解析が実在を
    // 確認しておらずカタログにも無い候補は起点に加えない（加えると `Missing` で宣言が失敗する）。件数は閉包の上限で縛る。
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut origin_roots: Vec<String> = Vec::new();
    for name in roots.into_iter().chain(parsed_relations.iter().cloned()) {
        // 上限は重複を除いた名前の数に適用し、集合の構築中に打ち切る（同じ表を何度も参照する正当な文は拒否しない）。
        if seen.insert(name.clone()) {
            if origin_roots.len() >= MAX_IDENTITY_RELATIONS {
                return Err(too_many_relations());
            }
            origin_roots.push(name);
        }
    }
    let mut roots = origin_roots;
    // 権限の要求の名前は、同じ読み取り源で実在を確認できたものだけを起点に加え、要求にも残す。解析が確認しておらずカタログに
    // も無い候補（トークン走査由来の構文語・別名の誤分類）は、起点から外すだけでなく要求からも除く（ACL の再検査と定義の
    // 照合の対象を揃える。後から同名の無関係な表が作られても、その表の権限で閉じない）。
    let mut absent: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut kept_wants: Vec<Want> = Vec::with_capacity(wants.len());
    for want in wants {
        let name = want.relation.as_str();
        if seen.contains(name) {
            kept_wants.push(want);
            continue;
        }
        if absent.contains(name) {
            continue;
        }
        // 実在は、権限ゲートの ACL 照会と同じ根拠（表・ビュー・matview のいずれかとして登録済み）で判定する。
        // 定義の複製は予算つきの指紋取得に集約するため、ここでは存在だけを引く。
        if !relation_exists_in_txn(src, name).map_err(lookup_error)? {
            absent.insert(name.to_string());
            continue;
        }
        if roots.len() >= MAX_IDENTITY_RELATIONS {
            return Err(too_many_relations());
        }
        seen.insert(name.to_string());
        roots.push(name.to_string());
        kept_wants.push(want);
    }
    let wants = kept_wants;
    let fingerprint = relation_definition_fingerprint_in_txn(src, &roots).map_err(lookup_error)?;
    if fingerprint
        .iter()
        .any(|e| matches!(e.identity, RelationIdentity::Missing))
    {
        return Err(SqlSurfaceError::CursorNoLongerValid);
    }
    let used_bytes = fingerprint_bytes(&fingerprint);
    let actor = visibility_actor(session);
    let visibility = visibility_in_txn(src, tenant, &actor, &fingerprint, used_bytes)?;
    let mut premise = HeldCursorPremise {
        tenant: tenant.to_string(),
        ctx: ctx.clone(),
        needs_acl,
        session_role_id: session.session_role_id(),
        current_role_id: session.current_role_id(),
        roots,
        fingerprint,
        schema_ids,
        wants,
        tokens,
        parsed_relations,
        visibility,
        retained_bytes: 0,
    };
    premise.retained_bytes = estimate_retained_bytes(&premise);
    Ok(premise)
}

/// 宣言時のロール・行可視性のコンテキストとの照合（ADR D4 の判定順の先頭）。宣言時と異なるロール（ログインロール・現在ロールの
/// どちらか一方でも）や、宣言時と一致しない `PolicyContext`（別テナント・許可可視性の変化。狭まった場合を含む）は、不在と同じ
/// `34000` でカーソルを残し、読み取り Tx の開設・定義・権限の判定より先に返す（他のコンテキストのカーソルの存在や状態を、
/// 読み取りの失敗や `42501`・`55000` の応答差で漏らさない。宣言時の `premise.tenant` だけでカタログを照会する経路は残さない）。
pub(crate) fn check_caller(
    premise: &HeldCursorPremise,
    session: &SessionState,
    ctx: &PolicyContext,
) -> Result<(), HeldCursorInvalidated> {
    if session.session_role_id() != premise.session_role_id
        || session.current_role_id() != premise.current_role_id
        || *ctx != premise.ctx
        || Principal::from_session(session).needs_acl_lookup() != premise.needs_acl
    {
        return Err(HeldCursorInvalidated::RoleMismatch);
    }
    Ok(())
}

/// ロールの照合だけを行う（`ctx` を取らない多層防御。`ctx` を含む完全な照合は [`check_caller`]）。
pub(crate) fn role_matches(premise: &HeldCursorPremise, session: &SessionState) -> bool {
    session.session_role_id() == premise.session_role_id
        && session.current_role_id() == premise.current_role_id
        && Principal::from_session(session).needs_acl_lookup() == premise.needs_acl
}

/// 再検査の定義の段（ADR D4 の 1）。ロールの食い違いと、記録した relation の解決・定義（実表の定義を含む）の照合だけを
/// 行い、通れば現在の relation の解決結果と実表定義の保持量を返す。権限・可視性には進まない（呼び出し元の Tx 側の
/// 定義変更を、確定済み側の権限失効より先に扱うため、[`recheck_at_operation`] が段ごとに両読み取り源へ適用する）。
fn recheck_definitions_in_txn<R: ReadSource>(
    src: &R,
    premise: &HeldCursorPremise,
    session: &SessionState,
    ctx: &PolicyContext,
) -> Result<(Vec<RelationFingerprintEntry>, usize), HeldCursorInvalidated> {
    use HeldCursorInvalidated::PremiseChanged;
    // 入口（`recheck_at_operation`）が済ませたロールの照合を、契約違反への防御としてもう一度行う。
    check_caller(premise, session, ctx)?;
    // 1. 記録した relation の解決と定義の照合。解決できなければ権限ゲートを呼ばず `55000`（`42P01`・`42501` にしない）。
    // 比較できなければ（上限超過・読み取り失敗）`55000`。版を含むので、同じ定義で作り直した relation も食い違う。
    let now =
        relation_definition_fingerprint_in_txn(src, &premise.roots).map_err(|_| PremiseChanged)?;
    if now
        .iter()
        .any(|e| matches!(e.identity, RelationIdentity::Missing))
        || now != premise.fingerprint
    {
        return Err(PremiseChanged);
    }
    let used_bytes = fingerprint_bytes(&now);
    Ok((now, used_bytes))
}

/// 再検査の権限の段（ADR D4 の 1b〜3: ロール実在 → 切替先ロール → SCHEMA の USAGE → 記録した要求の権限）。
fn recheck_privileges_in_txn<R: ReadSource>(
    src: &R,
    premise: &HeldCursorPremise,
    session: &SessionState,
) -> Result<(), HeldCursorInvalidated> {
    use HeldCursorInvalidated::{PremiseChanged, PrivilegeLost};
    // 1b. 束縛済みのログインロール・現在ロールが実在するか（`DROP ROLE` は既存セッションの記録 ID を変えず、ACL 判定は
    // ロールの実在を見ずに PUBLIC の付与を合算するため、ここで明示的に閉じる）。不在は `42501`、照会失敗は `55000`。
    let mut bound: Vec<u64> = Vec::new();
    for id in [premise.session_role_id, premise.current_role_id]
        .into_iter()
        .flatten()
    {
        if !bound.contains(&id) {
            bound.push(id);
        }
    }
    // 両 ID を同じ読み取り源の 1 回の走査で照合する（ロール一覧を保持せず、切替ごとの走査を 1 回にする）。
    match roles_exist_by_ids_in_txn(src, &premise.tenant, &bound) {
        Ok(exist) if exist.iter().all(|e| *e) => {}
        Ok(_) => return Err(PrivilegeLost),
        Err(_) => return Err(PremiseChanged),
    }
    // 2. `SET ROLE` 中なら、セッションのロールから現在ロールへ引き続き切り替えられるか（`SET ROLE` の認可と同じ判定）。
    if premise.current_role_id != premise.session_role_id {
        let (Some(from), Some(to)) = (premise.session_role_id, premise.current_role_id) else {
            return Err(PrivilegeLost);
        };
        // 探索の上限超過は資格の失効ではなく照合不能（`55000`）。
        match role_set_reachability_in_txn(src, &premise.tenant, from, to) {
            Ok(SetReachability::Reachable) => {}
            Ok(SetReachability::Unreachable) => return Err(PrivilegeLost),
            Ok(SetReachability::LimitExceeded) | Err(_) => return Err(PremiseChanged),
        }
    }
    // 2b. 到達した relation が属する SCHEMA の USAGE（宣言時の解決器と同じ判定 `check_schema_usage`）。
    // 取り消されていれば `42501`。ACL を読めなければ照合不能として `55000`。
    for schema_id in &premise.schema_ids {
        let lookup_failed = std::cell::Cell::new(false);
        let verdict = crate::sql::schema_privilege::check_schema_usage(session, &|role| {
            schema_privileges_in_txn(src, &premise.tenant, *schema_id, &[role]).map_err(|_| {
                lookup_failed.set(true);
                SqlSurfaceError::InsufficientPrivilege
            })
        });
        if lookup_failed.get() {
            return Err(PremiseChanged);
        }
        if verdict.is_err() {
            return Err(PrivilegeLost);
        }
    }
    // 3. 記録した要求を宣言時と同じ関数で判定する。解決は 1. で済んでいるので、残る `42P01` 等は `55000` に揃える。
    let principal = Principal::from_session(session);
    read::recheck_recorded_in_txn(
        &principal,
        src,
        &premise.tenant,
        &premise.wants,
        &premise.tokens,
        &premise.parsed_relations,
    )
    .map_err(|e| {
        if e.wire_code() == "42501" {
            PrivilegeLost
        } else {
            PremiseChanged
        }
    })?;
    Ok(())
}

/// 再検査の可視性の段（ADR D4 の 4）。`defs` は定義の段の結果（現在の relation の解決結果と実表定義の保持量）。
fn recheck_visibility_in_txn<R: ReadSource>(
    src: &R,
    premise: &HeldCursorPremise,
    session: &SessionState,
    (now, used_bytes): (Vec<RelationFingerprintEntry>, usize),
) -> Result<(), HeldCursorInvalidated> {
    use HeldCursorInvalidated::PremiseChanged;
    let actor = visibility_actor(session);
    let visibility = visibility_in_txn(src, &premise.tenant, &actor, &now, used_bytes)
        .map_err(|_| PremiseChanged)?;
    if visibility != premise.visibility {
        return Err(PremiseChanged);
    }
    Ok(())
}

/// 再検査の段の並べ方（唯一の実装。[`recheck_in_txn`] と [`recheck_at_operation`] が共有する）。判定順は ADR D4 のとおり、
/// ロールの照合（[`check_caller`]。`34000`） → 定義 → 切替先ロール → 権限 → 可視性。段ごとに確定済み側 `committed` →
/// 呼び出し元の Tx 側 `own` の順に通し、前の段が両方通ってから次の段へ進む。どちらかの定義変更（`55000`）はどちらかの権限失効
/// （`42501`）より先に、どちらかの権限失効は可視性の差（`55000`）より先に返る。各段の読み取り源は 1 つのまま（段の内側で
/// 読み取り Tx を開かない）。同じ段で両方失敗なら確定済み側の誤りを返す。
fn recheck_stages<A: ReadSource, B: ReadSource>(
    committed: &A,
    own: Option<&B>,
    premise: &HeldCursorPremise,
    session: &SessionState,
    ctx: &PolicyContext,
) -> Result<(), HeldCursorInvalidated> {
    let committed_defs = recheck_definitions_in_txn(committed, premise, session, ctx)?;
    let own_defs = match own {
        Some(w) => Some(recheck_definitions_in_txn(w, premise, session, ctx)?),
        None => None,
    };
    recheck_privileges_in_txn(committed, premise, session)?;
    if let Some(w) = own {
        recheck_privileges_in_txn(w, premise, session)?;
    }
    recheck_visibility_in_txn(committed, premise, session, committed_defs)?;
    match (own, own_defs) {
        (Some(w), Some(defs)) => recheck_visibility_in_txn(w, premise, session, defs),
        _ => Ok(()),
    }
}

/// 読み取り源 1 つに対する再検査（単体テストと、呼び出し元の Tx を持たない呼び出し用）。読み取り源は `src` の 1 つだけで、
/// `&Storage`・`&EngineCore` を取らない。ロールの照合を先頭で行う。
#[cfg(test)]
pub(crate) fn recheck_in_txn<R: ReadSource>(
    src: &R,
    premise: &HeldCursorPremise,
    session: &SessionState,
    ctx: &PolicyContext,
) -> Result<(), HeldCursorInvalidated> {
    check_caller(premise, session, ctx)?;
    recheck_stages::<R, R>(src, None, premise, session, ctx)
}

/// 操作ごとの入口。確定済みカタログの読み取り Tx を **入口で 1 回だけ** 開いて [`recheck_stages`] へ渡す。
/// 呼び出し元の Tx が未 commit の変更を持つ（`own_txn` が `Some`）場合は、同じ段をその Tx の見え方でも通し、
/// 両方が通るときだけ `Ok` にする（厳しい側）。読み取り Tx を開けなければ「変化なし」に倒さず `55000` で閉じる。
/// ロールの照合は読み取り Tx の開設より前に行う。
pub(crate) fn recheck_at_operation(
    storage: &Storage,
    own_txn: Option<&redb::WriteTransaction>,
    premise: &HeldCursorPremise,
    session: &SessionState,
    ctx: &PolicyContext,
) -> Result<(), HeldCursorInvalidated> {
    use redb::ReadableDatabase;
    recheck_at_operation_with(
        || storage.db().begin_read().map_err(|_| ()),
        own_txn,
        premise,
        session,
        ctx,
    )
}

/// [`recheck_at_operation`] の本体。確定済みの読み取り源の開設 `open` を引数に取り、ロールの照合が開設より前であること
/// （別ロールの操作が、読み取りの失敗で `55000` になってカーソルの存在を知らせない）を単体テストで固定できるようにする。
fn recheck_at_operation_with<A: ReadSource, B: ReadSource>(
    open: impl FnOnce() -> Result<A, ()>,
    own_txn: Option<&B>,
    premise: &HeldCursorPremise,
    session: &SessionState,
    ctx: &PolicyContext,
) -> Result<(), HeldCursorInvalidated> {
    check_caller(premise, session, ctx)?;
    let committed = open().map_err(|_| HeldCursorInvalidated::PremiseChanged)?;
    recheck_stages(&committed, own_txn, premise, session, ctx)
}

#[cfg(test)]
mod tests;
