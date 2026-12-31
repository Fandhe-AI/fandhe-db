//! 利用者定義の行セキュリティポリシー（`CREATE POLICY ... USING`）を読み取り・UPDATE・DELETE の対象行選択へ
//! 適用する評価段（RLS-13。設計記録: `docs/design/row-security-policy-composition.md`）。
//!
//! - 各実行器（`sql::scan`・`sql::aggregate`・`sql::group_by`・`sql::window`・`sql::relation_snapshot`、
//!   `tenant` の述語形 DML 列挙・id 形 DML・`core` の点取得）が、行を読むのと同じスナップショットから
//!   [`resolve_row_policy`] で [`BoundRowPolicy`] を 1 回だけ解決し、各行へ [`BoundRowPolicy::passes`] を
//!   適用する。評価順は「テナント境界（`PolicyContext::is_visible`）→ ポリシー → 利用者の `WHERE`」で、
//!   ポリシーは常にテナント境界の内側で AND され、行を狭めることしかできない。
//! - ポリシーは文の `WHERE` の AST へ混ぜない。混ぜると、評価順（利用者のエラーを起こしうる式が先に走ると
//!   隠れた行の存在がエラーで推測できる）と台帳の内容ハッシュ（文の AST から出す）の両方が崩れるため。
//!   式の評価は `sql::where_tree` の既存評価器を再利用する。
//! - 合成規則は PostgreSQL 17 と同じ。`(PERMISSIVE の OR) AND RESTRICTIVE の AND`、適用される PERMISSIVE が
//!   1 件も無ければ全行拒否、式の NULL は偽。式を省略した PERMISSIVE は TRUE の分岐として OR に加わる。
//! - `TO <ロール>` は `policy_applicability::retain_applicable` が定義の選択前に適用する（現在ロールの継承込み）。
//! - 所有者の扱いは暫定で、常に「所有者ではない」として適用する（狭める側＝fail-closed）。初期ロールの
//!   `BYPASSRLS`・所有者除外・`row_security` は #2278 がこの前段へ足す。
//! - ランキング付き検索（距離順・ハイブリッド）は `sql::exec` の行フック（`on_visible_row`）が RLS 段の
//!   直後で適用する。適用できない経路（Rust API の検索・`USING PLAN` の辞書構築）は、適用表に限り
//!   [`reject_if_policies_apply`] で固定文言の `0A000` として拒否し、ポリシーを黙って素通りさせない。

use crate::catalog::policy::{list_policies_in_source, PolicyCommand, PolicyDef};
use crate::catalog::row_security::row_security_state_in_txn;
use crate::catalog::TableSchema;
use crate::policy::PolicyContext;
use crate::row_codec::ScalarRef;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::expr_program::StackValue;
use crate::sql::policy_applicability::{retain_applicable, NotApplicable, MSG_ROLE_UNBOUND};
use crate::sql::privilege_gate::writer_recheck::note_policy_read;
use crate::sql::where_tree::{is_row_value_error, BoundConjunction, BoundOrGroup};
use crate::storage::read_source::ReadSource;

/// 適用できない経路を拒否するときの固定文言（表名・ポリシー名・式を含めない）。
const MSG_NOT_SUPPORTED: &str =
    "row-level security policies are not yet supported for this query form";
/// ポリシーの解決・再束縛に失敗したときの固定文言（`XX000`。式本文や名前を含めない）。
const MSG_UNRESOLVABLE: &str = "row-level security policy could not be applied";

/// ポリシーを選ぶ文の種別。UPDATE・DELETE は、既存行を読む（`WHERE` が列を参照する・`RETURNING` がある・
/// `SET` の右辺が列を参照する）ときに限り、SELECT のポリシーも AND で加わる（PostgreSQL 17 と同じ）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PolicyCmd {
    Select,
    Update { reads_existing: bool },
    Delete { reads_existing: bool },
}

impl PolicyCmd {
    /// 評価の層ごとのコマンド（`FOR ALL` は各層へ常に加わる）。評価する順に並べ、`SELECT` の層を先にする（読めない行で
    /// UPDATE・DELETE のポリシーの式を評価しない）。
    fn layers(self) -> Vec<PolicyCommand> {
        match self {
            Self::Select => vec![PolicyCommand::Select],
            Self::Update { reads_existing } => {
                Self::with_select_first(PolicyCommand::Update, reads_existing)
            }
            Self::Delete { reads_existing } => {
                Self::with_select_first(PolicyCommand::Delete, reads_existing)
            }
        }
    }

    fn with_select_first(command: PolicyCommand, reads_existing: bool) -> Vec<PolicyCommand> {
        if reads_existing {
            vec![PolicyCommand::Select, command]
        } else {
            vec![command]
        }
    }
}

/// 文に適用されるポリシーの式の、計算の版の組（Issue #4647）。複数のチャンクに分けて commit する分割 DML が、途中で
/// ポリシーを作り直されて 1 つの文の中で計算が変わるのを見つけるために使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PolicyAriths {
    /// 式を持つポリシーが適用されない。
    None,
    /// 倍精度だけ。
    Float,
    /// 型付きの計算だけ。
    Typed,
    /// 両方（版の違うポリシーが同じ表に並ぶ、正当な状態）。どのポリシーがどの版かの一覧（内部 ID と版。ID の昇順）の
    /// ダイジェストを持つ。両方が残ったまま 1 件だけ版が変わったことも見つけるため。
    Mixed([u8; 32]),
}

impl PolicyAriths {
    /// `defs` のうち `commands` の層で評価される定義の組。`WITH CHECK` だけを持つ定義も数える（版は 1 件で 1 つ）。
    fn of(defs: &[PolicyDef], commands: &[PolicyCommand]) -> Self {
        use crate::sql::udf_call::ExprArith;
        let mut applied: Vec<(u64, bool)> = defs
            .iter()
            .filter(|d| {
                (d.using_sql.is_some() || d.check_sql.is_some())
                    && (d.command == PolicyCommand::All || commands.contains(&d.command))
            })
            .map(|d| (d.id, d.arith == ExprArith::Typed))
            .collect();
        let has = |typed| applied.iter().any(|(_, t)| *t == typed);
        match (has(false), has(true)) {
            (false, false) => Self::None,
            (true, false) => Self::Float,
            (false, true) => Self::Typed,
            (true, true) => {
                applied.sort_unstable();
                let mut b = Vec::with_capacity(applied.len().saturating_mul(9));
                for (id, typed) in applied {
                    b.extend_from_slice(&id.to_le_bytes());
                    b.push(u8::from(typed));
                }
                Self::Mixed(crate::crypto::sha256::digest(&b))
            }
        }
    }

    /// `src` の現在の定義から組を求める（式は束縛しない）。分割 DML の再送が、実行中の記録と照合するために使う。
    /// 解決できない状態は `None`（組なし）とし、拒否はポリシーを適用する段（[`resolve_row_policy`]）に任せる。
    pub(crate) fn current<R: ReadSource>(
        src: &R,
        ctx: &PolicyContext,
        table_key: &str,
        cmd: PolicyCmd,
    ) -> Self {
        applicable_defs(src, ctx, table_key, cmd)
            .ok()
            .flatten()
            .map_or(Self::None, |defs| Self::of(&defs, &cmd.layers()))
    }

    /// 前のチャンクまでの組 `self` に、次のチャンクの組 `next` を続けた結果。式を評価しなかったチャンクはどの組とも
    /// 混ざらない。計算が変わる組み合わせは `None`（呼び出し元は拒否する）。
    pub(crate) fn followed_by(self, next: Self) -> Option<Self> {
        match (self, next) {
            (a, Self::None) => Some(a),
            (Self::None, b) => Some(b),
            (a, b) if a == b => Some(a),
            _ => None,
        }
    }
}

/// 束縛済みの利用者ポリシー（1 文・1 表・1 テナント分）。各層は 1 本の連言へ畳み済みで、全層を満たした
/// 行だけが通る。層が 1 つでも「適用される PERMISSIVE なし」なら全行拒否。
#[derive(Debug)]
pub(crate) struct BoundRowPolicy {
    deny_all: bool,
    layers: Vec<BoundConjunction>,
    ariths: PolicyAriths,
}

/// ポリシー段が行のデコードへ求める列・embedding。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PolicyNeeds {
    /// スカラー列を 1 つ以上参照する（`scalar_mask` へ反映した）。
    pub(crate) scalar: bool,
    /// `VECTOR` 列を参照する式を持つ（embedding のデコードが要る）。
    pub(crate) embedding: bool,
}

impl BoundRowPolicy {
    /// ポリシー段が参照するスカラー列を `mask` へ反映し、必要なデコード段階を返す。マスク外の列を実 NULL と
    /// 取り違えさせない（fail-closed）ため、各走査はポリシー適用時に必ず通す。
    pub(crate) fn mark_needs(&self, mask: &mut [bool]) -> PolicyNeeds {
        let mut needs = PolicyNeeds::default();
        for layer in &self.layers {
            layer.visit_column_indices(&mut |i| {
                if let Some(slot) = mask.get_mut(i) {
                    *slot = true;
                }
                needs.scalar = true;
            });
            if layer.references_embedding() {
                needs.embedding = true;
            }
        }
        needs
    }

    /// 行がポリシーを通るか。`scanned` は [`Self::mark_needs`] を反映したマスクでデコードした値。
    /// 式の NULL は偽（`where_tree` の既存評価器の契約）。
    ///
    /// 式の評価が行の値を原因とするエラー（`22003`・`22012`・`54000` など。[`is_row_value_error`]）になっても、ほかの条件が偽なら、行は通らない（`Ok(false)`）。
    /// 隠れる行の値が、評価の順しだいで応答に現れるのを防ぐ（Issue #4647。設計記録:
    /// `docs/design/row-security-policy-composition.md` の「評価エラーと隠れた行」節）。どの条件も偽でなければエラーを返す。
    /// 確かめ直すのはエラーになった行だけで、エラーを真とみなすことは無い（通る行は増えない）。
    pub(crate) fn passes(
        &self,
        scanned: &[Option<ScalarRef<'_>>],
        id: u64,
        embedding: &[f32],
        dim: usize,
        scratch: &mut Vec<StackValue>,
    ) -> Result<bool, SqlSurfaceError> {
        if self.deny_all {
            return Ok(false);
        }
        for layer in &self.layers {
            match layer.matches(scanned, id, embedding, dim, scratch) {
                Ok(true) => {}
                Ok(false) => return Ok(false),
                Err(e) if is_row_value_error(&e) => {
                    for layer in &self.layers {
                        if layer.is_false_ignoring_row_errors(scanned, id, embedding, scratch)? {
                            return Ok(false);
                        }
                    }
                    return Err(e);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    /// 適用されるポリシーの計算の版の組。
    pub(crate) fn ariths(&self) -> PolicyAriths {
        self.ariths
    }

    /// 全行を拒否するポリシーか（テスト・計画判定用）。
    #[cfg(test)]
    pub(crate) fn is_deny_all(&self) -> bool {
        self.deny_all
    }
}

fn unresolvable() -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: MSG_UNRESOLVABLE.to_string(),
    }
}

/// `scope`（テナント）の表 `table_key` に利用者ポリシーが適用されるか。判定は書き込みと同じ単一の判定点
/// （`policy_applicability::decide`）で行い、RLS 有効かつ `row_security = off` のときは行の探索・返却より前に
/// `42501`（`RowSecurityOffRejected`）で拒否する（部分的な結果を黙って返さない。RLS-13・Issue #2278）。
/// 所有者の扱いは暫定で常に `false`（モジュールドキュメント参照）。
pub(crate) fn policies_apply<R: ReadSource>(
    src: &R,
    ctx: &PolicyContext,
    table_key: &str,
) -> Result<bool, SqlSurfaceError> {
    note_policy_read(src, ctx.tenant_id(), table_key)?;
    applies(src, ctx, table_key)
}

/// [`policies_apply`] の判定だけ。行を読むためでない呼び出し（計算の版の照合）は、占有の後に照合する控えを作らない。
fn applies<R: ReadSource>(
    src: &R,
    ctx: &PolicyContext,
    table_key: &str,
) -> Result<bool, SqlSurfaceError> {
    use crate::sql::policy_applicability::PolicyDecision;
    let state =
        row_security_state_in_txn(src, ctx.tenant_id(), table_key).map_err(|_| unresolvable())?;
    match crate::sql::policy_eval::user_policies_decision_for_write(state) {
        PolicyDecision::Skip => Ok(false),
        PolicyDecision::Apply => Ok(true),
        PolicyDecision::RejectRowSecurityOff => Err(SqlSurfaceError::RowSecurityOffRejected {
            table: table_key.to_string(),
        }),
    }
}

/// ポリシーを適用できない経路の入口に置く。適用表なら固定文言の `0A000`、そうでなければ何もしない。
pub(crate) fn reject_if_policies_apply<R: ReadSource>(
    src: &R,
    ctx: &PolicyContext,
    table_key: &str,
) -> Result<(), SqlSurfaceError> {
    if policies_apply(src, ctx, table_key)? {
        return Err(SqlSurfaceError::feature_not_supported(MSG_NOT_SUPPORTED));
    }
    Ok(())
}

/// 保存済みの正規化テキストを untrusted として、そのポリシーの計算の版 `arith` で再解析・再束縛し、連言
/// 1 本にする（版が違うポリシーが同じ表に並んでも、式ごとに別に束縛してから合成する）。
fn bind_conjunction(
    sql: &str,
    schema: &TableSchema,
    arith: crate::sql::udf_call::ExprArith,
) -> Result<BoundConjunction, SqlSurfaceError> {
    let preds =
        crate::sql::allowlist::parse_index_predicate_text(sql).map_err(|_| unresolvable())?;
    let mut budget = crate::sql::udf_call::MAX_EXPR_NODES;
    let (metadata, exprs, rls_present, or_filters) =
        crate::sql::parser::bind_stored_predicates(&preds, schema, &mut budget, arith)
            .map_err(|_| unresolvable())?;
    // 部分クエリ・`visible()` は DDL が拒否済み。出てきたら破損として拒否する（fail-closed）。
    if rls_present {
        return Err(unresolvable());
    }
    Ok(BoundConjunction::new(metadata, exprs, or_filters))
}

/// 1 層（1 コマンド分）を合成する。`None` は全行拒否（適用される PERMISSIVE が無い）。
///
/// 評価の順は PostgreSQL 17 と同じく、RESTRICTIVE（名前順。`defs` の並び）を先、PERMISSIVE の OR を後にする。
fn compose_layer(
    defs: &[PolicyDef],
    command: PolicyCommand,
    schema: &TableSchema,
) -> Result<Option<BoundConjunction>, SqlSurfaceError> {
    let mut permissive: Vec<BoundConjunction> = Vec::new();
    let mut restrictive: Vec<BoundConjunction> = Vec::new();
    for def in defs {
        if def.command != command && def.command != PolicyCommand::All {
            continue;
        }
        // 式を省略した適用ポリシーは TRUE として合成する（書き込み側 `sql::policy_eval` と同じ意味）。
        // PERMISSIVE の TRUE は OR を恒真にして「適用される PERMISSIVE なし」の既定拒否と区別する。
        // RESTRICTIVE の TRUE は AND に何も足さないので捨てる。
        let Some(sql) = def.using_sql.as_deref() else {
            if def.permissive {
                permissive.push(BoundConjunction::new(Vec::new(), Vec::new(), Vec::new()));
            }
            continue;
        };
        let conj = bind_conjunction(sql, schema, def.arith)?;
        if def.permissive {
            permissive.push(conj);
        } else {
            restrictive.push(conj);
        }
    }
    if permissive.is_empty() {
        return Ok(None);
    }
    let mut groups: Vec<BoundOrGroup> = restrictive
        .into_iter()
        .map(|r| BoundOrGroup::new(vec![r]))
        .collect();
    groups.push(BoundOrGroup::new(permissive));
    Ok(Some(BoundConjunction::new(Vec::new(), Vec::new(), groups)))
}

/// 表 `table_key` に適用するポリシーの定義（名前順）。利用者ポリシーを適用しない表なら `None`。
fn applicable_defs<R: ReadSource>(
    src: &R,
    ctx: &PolicyContext,
    table_key: &str,
    cmd: PolicyCmd,
) -> Result<Option<Vec<PolicyDef>>, SqlSurfaceError> {
    if !applies(src, ctx, table_key)? {
        return Ok(None);
    }
    let defs =
        list_policies_in_source(src, ctx.tenant_id(), table_key).map_err(|_| unresolvable())?;
    // `TO <ロール>` が現在ロールに効かない定義を除く（#4371）。未束縛で該当すれば文を拒否する。
    retain_applicable(src, ctx.tenant_id(), defs, &cmd.layers())
        .map(Some)
        .map_err(|e| match e {
            NotApplicable::RoleUnbound => SqlSurfaceError::feature_not_supported(MSG_ROLE_UNBOUND),
            NotApplicable::Unresolvable => unresolvable(),
        })
}

/// `src` から `ctx` のテナントの表 `table_key` のポリシーを解決する。適用されなければ `None`。
///
/// 行を読むのと同じスナップショット（読み取り txn・書き込み txn・明示トランザクションの窓口）から
/// 有効化状態と定義を引くため、TOCTOU を作らない。再束縛の失敗・破損は固定文言の `XX000` で拒否し、
/// ポリシーを無視して素通しにはしない。`schema` はその表の現行スキーマ。
pub(crate) fn resolve_row_policy<R: ReadSource>(
    src: &R,
    ctx: &PolicyContext,
    schema: &TableSchema,
    table_key: &str,
    cmd: PolicyCmd,
) -> Result<Option<BoundRowPolicy>, SqlSurfaceError> {
    note_policy_read(src, ctx.tenant_id(), table_key)?;
    let Some(defs) = applicable_defs(src, ctx, table_key, cmd)? else {
        return Ok(None);
    };
    let mut layers = Vec::new();
    let mut deny_all = false;
    for command in cmd.layers() {
        match compose_layer(&defs, command, schema)? {
            Some(layer) => layers.push(layer),
            None => {
                deny_all = true;
                break;
            }
        }
    }
    if deny_all {
        layers.clear();
    }
    Ok(Some(BoundRowPolicy {
        deny_all,
        layers,
        ariths: PolicyAriths::of(&defs, &cmd.layers()),
    }))
}

#[cfg(test)]
mod tests;
