//! 論理ダンプの復元で、式を持つ定義（`CHECK`・式索引・部分索引・行ポリシー）を元の計算の版のまま作る入口
//! （RECOVER-16 のポインタ。Issue #4647。設計記録: `docs/design/stored-definition-arithmetic.md` §7）。
//!
//! 役割: wire-server の `dump-restore` は、表・索引・ポリシーを作る枠をすべて [`EngineCore::restore_definition`] へ渡す。
//! 版の出所は [`RestoredArithmetic`] で、ダンプの形式の版ごとに決まる。版は解析済みの文に付け、セッションや DB には
//! 残さない。通常の SQL（簡易・拡張クエリ、`COPY`、関数の本体、`DO`）は `CREATE` 文を解析するだけなので、
//! 版を付ける手段を持たない。
//!
//! 不変条件（fail-closed）:
//! - 文が作る式つきの定義の集合と、指示・印の対象の集合が過不足なく一致したときだけ実行する。違えば実行より前に
//!   [`RestoreDefinitionError::Rejected`] を返し、何も書かない。
//! - 失敗の文言は固定で、どの名前が余った・欠けたか、指した SCHEMA がほかのテナントにあるかを示さない。

use std::fmt;

use super::{session_time_zone_scope, EngineCore, ParsedSql};
use crate::catalog::ddl_export::restore_directive::{ArithTarget, ArithmeticDirectives, Rel};
use crate::catalog::namespace::{relation_name_part, RelationKey};
use crate::catalog::{table_lookup_error, validate_identifier};
use crate::policy::PolicyContext;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::SessionState;
use crate::sql::privilege_gate::writer_recheck::WriterRecheckScope;
use crate::sql::udf_call::ExprArith;

/// 復元する定義の計算の版の出所。
#[derive(Debug, Clone, Copy)]
pub enum RestoredArithmetic<'a> {
    /// 版を運ばない形式のダンプ（ヘッダ `v2`）。その頃の定義はすべて倍精度で計算していた。
    Unrecorded,
    /// 版を運ぶ形式のダンプ（ヘッダ `v3`）。式を持つ定義 1 件につき、指示か印がちょうど 1 つ要る。
    Declared(&'a ArithmeticDirectives),
}

/// 式を持つ定義を作らないはずの枠が受理する文の形（[`EngineCore::restore_statement`]）。同じ綴りで始まる文が式つきの
/// 定義も作れる枠だけを挙げる（残りの枠は、文の種類が先頭の語で決まる）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoredStatement {
    /// `CREATE SCHEMA <名前>` だけ。スキーマ要素・`IF NOT EXISTS`・`AUTHORIZATION` は不可。
    CreateSchema,
    /// `ALTER TABLE` による外部キーの追加 1 件。
    AddForeignKey,
    /// `ALTER TABLE ... ENABLE|FORCE ROW LEVEL SECURITY`。
    EnableRowSecurity,
}

impl RestoredStatement {
    fn matches(self, parsed: &ParsedSql) -> bool {
        use crate::catalog::row_security::RowSecurityAction;
        use crate::sql::allowlist::ValidatedAlterTable;
        match (self, parsed) {
            (Self::CreateSchema, ParsedSql::CreateSchema(s)) => {
                s.elements.is_empty() && !s.if_not_exists && s.authorization.is_none()
            }
            (Self::AddForeignKey, ParsedSql::AlterTable(ValidatedAlterTable::AddForeignKey(_))) => {
                true
            }
            (
                Self::EnableRowSecurity,
                ParsedSql::AlterTable(ValidatedAlterTable::RowSecurity(r)),
            ) => matches!(
                r.action,
                RowSecurityAction::Enable | RowSecurityAction::Force
            ),
            _ => false,
        }
    }
}

/// [`EngineCore::restore_definition`]・[`EngineCore::restore_statement`] の失敗。
#[derive(Debug)]
pub enum RestoreDefinitionError {
    /// 指示・印と文が一致しない、または枠が受理する形の 1 文でない。何も書いていない。
    Rejected,
    /// 文の解析か実行に失敗した。
    Sql(SqlSurfaceError),
}

impl fmt::Display for RestoreDefinitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected => f.write_str("restored definition does not match its directives"),
            Self::Sql(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for RestoreDefinitionError {}

impl From<SqlSurfaceError> for RestoreDefinitionError {
    fn from(e: SqlSurfaceError) -> Self {
        Self::Sql(e)
    }
}

impl EngineCore {
    /// 論理ダンプの `CREATE TABLE`・`CREATE INDEX`・`CREATE POLICY` 1 文を、元の計算の版で作り直す。
    ///
    /// 呼び出し元は wire-server の `dump-restore`（空の一時 DB への復元）と結合試験だけで、SQL・NoSQL の表層・認証済み
    /// セッションからは呼べない。版の付け方のほかは [`Self::execute_sql_in_session`] と同じ解析・権限ゲート・実行を通る。
    pub fn restore_definition(
        &self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        sql: &str,
        arithmetic: RestoredArithmetic<'_>,
    ) -> Result<(), RestoreDefinitionError> {
        Self::check_resolution_tenant(session, ctx)?;
        self.restore_scrubbed(ctx, session, sql, |core, parsed| {
            core.assign_restored_arithmetic(ctx, parsed, arithmetic)
        })
    }

    /// 論理ダンプの、式を持つ定義を作らないはずの枠の 1 文を実行する。呼び出し元は [`Self::restore_definition`] と同じ。
    ///
    /// 受理は、実行するのと同じ解析済みの文の形で決める。文の綴りだけを見ると、コメントを挟んだ `ADD CONSTRAINT ... CHECK` や
    /// 要素つきの `CREATE SCHEMA` が、計算の版の照合を通らずに式つきの定義を作れてしまう。
    pub fn restore_statement(
        &self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        sql: &str,
        expected: RestoredStatement,
    ) -> Result<(), RestoreDefinitionError> {
        Self::check_resolution_tenant(session, ctx)?;
        self.restore_scrubbed(ctx, session, sql, |_, parsed| {
            if expected.matches(parsed) {
                Ok(())
            } else {
                Err(RestoreDefinitionError::Rejected)
            }
        })
    }

    /// [`Self::restore_definition_unscrubbed`] の失敗から、他テナントの情報を含みうる部分を落とす。
    fn restore_scrubbed(
        &self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        sql: &str,
        prepare: impl FnOnce(&Self, &mut ParsedSql) -> Result<(), RestoreDefinitionError>,
    ) -> Result<(), RestoreDefinitionError> {
        self.restore_definition_unscrubbed(ctx, session, sql, prepare)
            .map_err(|e| match e {
                RestoreDefinitionError::Sql(e) => {
                    RestoreDefinitionError::Sql(self.scrub_error(ctx, e))
                }
                e => e,
            })
    }

    /// 解析 → `prepare`（文の形の照合と版の付与）→ 実行。`prepare` が失敗したら実行しない。
    fn restore_definition_unscrubbed(
        &self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        sql: &str,
        prepare: impl FnOnce(&Self, &mut ParsedSql) -> Result<(), RestoreDefinitionError>,
    ) -> Result<(), RestoreDefinitionError> {
        let tokens = crate::sql::cursor::tokenize_marked_motion(sql, &self.result_limits)
            .map_err(SqlSurfaceError::from)?;
        let role = self.statement_role(Some(ctx.tenant_id()), session)?;
        let recheck = WriterRecheckScope::enter(role);
        let mut parsed = {
            let _session_tz_scope = session_time_zone_scope(session);
            let resolver = self.schema_resolver_for(ctx, session);
            self.parse_tokens_gated(
                tokens,
                session,
                ctx.tenant_id(),
                Some(&resolver),
                None,
                None,
                None,
                &recheck,
            )?
        };
        prepare(self, &mut parsed)?;
        let access_mode = crate::sql::transaction::session_access_mode(session);
        recheck.finish(self.execute_parsed_in_session_inner(ctx, session, &parsed, access_mode))?;
        Ok(())
    }

    /// 解析済みの文を版の出所と照合し、作る定義のすべてに版を付ける。
    fn assign_restored_arithmetic(
        &self,
        ctx: &PolicyContext,
        parsed: &mut ParsedSql,
        arithmetic: RestoredArithmetic<'_>,
    ) -> Result<(), RestoreDefinitionError> {
        let ariths = match arithmetic {
            // 版の記録が無い形式の頃の定義は、すべて倍精度で計算していた。
            RestoredArithmetic::Unrecorded => {
                vec![ExprArith::Float; created_definitions(parsed, false)?.len()]
            }
            RestoredArithmetic::Declared(directives) => {
                self.declared_ariths(ctx, parsed, directives)?
            }
        };
        stamp(parsed, &ariths)
    }

    /// 文が作る式つきの定義と、指示・印の対象が 1 対 1 で一致することを確かめ、文に現れる順の版を返す。`directives` に
    /// 重複は無い（[`ArithmeticDirectives::push`] が拒否する）。
    fn declared_ariths(
        &self,
        ctx: &PolicyContext,
        parsed: &ParsedSql,
        directives: &ArithmeticDirectives,
    ) -> Result<Vec<ExprArith>, RestoreDefinitionError> {
        let mut declared = Vec::with_capacity(directives.targets().len());
        for (target, arith) in directives.targets() {
            let definition = match target {
                ArithTarget::Check { name, table } => {
                    Definition::Check(Some(name), self.restored_relation_key(ctx, table)?)
                }
                ArithTarget::Index { name } => Definition::Index(name),
                ArithTarget::Policy { name, table } => {
                    Definition::Policy(name, self.restored_relation_key(ctx, table)?)
                }
            };
            declared.push((definition, *arith));
        }
        let created = created_definitions(parsed, true)?;
        // 同じ名前を 2 回書いた文で件数だけがそろう場合も、余った指示を見逃さないよう両方向で確かめる。
        if created.len() != declared.len() || !declared.iter().all(|(d, _)| created.contains(d)) {
            return Err(RestoreDefinitionError::Rejected);
        }
        created
            .iter()
            .map(|c| {
                declared
                    .iter()
                    .find(|(d, _)| d == c)
                    .map(|(_, arith)| *arith)
                    .ok_or(RestoreDefinitionError::Rejected)
            })
            .collect()
    }

    /// 指示の relation 名を、解析済みの文と同じ内部キーへ直す。SCHEMA は復元先のテナントの中だけで引く。
    fn restored_relation_key(
        &self,
        ctx: &PolicyContext,
        rel: &Rel,
    ) -> Result<String, RestoreDefinitionError> {
        // 内部キーの形（`#<id>.<名前>`）を名前として書いた指示を、SCHEMA 配下の表へ一致させない。
        validate_identifier(&rel.name).map_err(|_| RestoreDefinitionError::Rejected)?;
        let Some(schema) = &rel.schema else {
            return Ok(rel.name.clone());
        };
        let id = self
            .storage
            .schema_id(ctx.tenant_id(), schema)
            .map_err(table_lookup_error)?
            .ok_or(RestoreDefinitionError::Rejected)?;
        Ok(RelationKey::schema_prefix(id) + &rel.name)
    }
}

/// 文が作る式つきの定義 1 件（表は内部キー）。`CHECK` の名前は、書かれていなければ `None`。
#[derive(PartialEq, Eq)]
enum Definition<'a> {
    Check(Option<&'a str>, String),
    Index(&'a str),
    Policy(&'a str, String),
}

/// 文が作る式つきの定義の一覧（文に現れる順）。`named` なら名前の無い `CHECK` を拒否する（書き出し
/// `catalog::ddl_export` は必ず名前を付けるので、指示・印と照合できない）。
fn created_definitions(
    parsed: &ParsedSql,
    named: bool,
) -> Result<Vec<Definition<'_>>, RestoreDefinitionError> {
    match parsed {
        ParsedSql::CreateTable(t) => t
            .checks
            .iter()
            .map(|c| match c.name.as_deref() {
                None if named => Err(RestoreDefinitionError::Rejected),
                name => Ok(Definition::Check(name, t.table_name.clone())),
            })
            .collect(),
        ParsedSql::CreateIndex(i) => Ok(
            if i.predicate.is_some() || i.expressions.iter().any(Option::is_some) {
                vec![Definition::Index(relation_name_part(&i.name))]
            } else {
                Vec::new()
            },
        ),
        ParsedSql::CreatePolicy(p) => Ok(if p.using.is_some() || p.check.is_some() {
            vec![Definition::Policy(&p.name, p.table.clone())]
        } else {
            Vec::new()
        }),
        _ => Err(RestoreDefinitionError::Rejected),
    }
}

/// 解析済みの文が作る定義に、[`created_definitions`] の順の版 `ariths` を付ける。3 種の `CREATE` 文以外と、件数の合わない
/// 並びは拒否する。式を持たない索引・ポリシーは空の並びで、版を付けない（計算が無い）。
fn stamp(parsed: &mut ParsedSql, ariths: &[ExprArith]) -> Result<(), RestoreDefinitionError> {
    let single = ariths.first().copied();
    match parsed {
        ParsedSql::CreateTable(t) if t.checks.len() == ariths.len() => {
            for (check, arith) in t.checks.iter_mut().zip(ariths) {
                check.restored_arith = Some(*arith);
            }
        }
        ParsedSql::CreateIndex(i) if ariths.len() <= 1 => i.restored_arith = single,
        ParsedSql::CreatePolicy(p) if ariths.len() <= 1 => p.restored_arith = single,
        _ => return Err(RestoreDefinitionError::Rejected),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

    const TENANT: &str = "alice";

    fn open(label: &str) -> (EngineCore, CleanupGuard) {
        let path = unique_db_path(label);
        let guard = CleanupGuard(path.clone());
        (EngineCore::open(&path).expect("open"), guard)
    }

    fn ddl_session() -> SessionState {
        let mut s = SessionState::default();
        s.allow_ddl();
        s
    }

    fn ctx(tenant: &str) -> PolicyContext {
        PolicyContext::new(tenant).expect("ctx")
    }

    fn ok(core: &EngineCore, tenant: &str, sql: &str) {
        core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    /// `typed ` で始まる要素は型付きの計算の印、それ以外は倍精度の指示にする。
    fn directives(texts: &[&str]) -> ArithmeticDirectives {
        let mut d = ArithmeticDirectives::default();
        for t in texts {
            let pushed = match t.strip_prefix("typed ") {
                Some(target) => d.push_typed(&format!("-- @typed {target}")),
                None => d.push(&format!("RESTORE ARITHMETIC FLOAT FOR {t}")),
            };
            pushed.unwrap_or_else(|_| panic!("{t}"));
        }
        d
    }

    fn restore(core: &EngineCore, sql: &str, targets: &[&str]) -> Result<(), String> {
        let d = directives(targets);
        core.restore_definition(
            &ctx(TENANT),
            &mut ddl_session(),
            sql,
            RestoredArithmetic::Declared(&d),
        )
        .map_err(|e| match e {
            RestoreDefinitionError::Rejected => "rejected".to_string(),
            RestoreDefinitionError::Sql(e) => e.wire_code().to_string(),
        })
    }

    /// カタログに保存された定義の版を、書き出しの指示と印で返す。
    fn stored_ariths(core: &EngineCore) -> Vec<String> {
        let mut seen = Vec::new();
        let scope = crate::catalog::ddl_export::SchemaDdlScope::shared_and_tenant(TENANT);
        core.storage
            .export_schema_ddl(&scope, |st| {
                if st.sql.starts_with("RESTORE ARITHMETIC ") || st.sql.starts_with("-- @typed ") {
                    seen.push(st.sql.to_string());
                }
                Ok::<(), std::convert::Infallible>(())
            })
            .expect("export");
        seen.sort();
        seen
    }

    /// 指示と印の版が、定義の種類ごと・`CHECK` 1 件ごとに、カタログへそのまま保存される（新しい定義の既定に任せない）。
    #[test]
    fn the_declared_version_is_stored_for_every_definition() {
        let (core, _g) = open("restore-def-stamp");
        ok(
            &core,
            TENANT,
            "CREATE TABLE t (id BIGINT PRIMARY KEY, a INTEGER)",
        );
        let mut want = Vec::new();
        for (float, mark) in [("f", ""), ("y", "typed ")] {
            for (sql, target) in [
                (
                    format!("CREATE INDEX {float}e ON t ((a / 2))"),
                    format!("INDEX \"{float}e\""),
                ),
                (
                    format!("CREATE UNIQUE INDEX {float}p ON t (a) WHERE a / 2 = 1"),
                    format!("INDEX \"{float}p\""),
                ),
                (
                    format!("CREATE POLICY {float}u ON t FOR SELECT USING (a / 2 = 1)"),
                    format!("POLICY \"{float}u\" ON TABLE \"t\""),
                ),
                (
                    format!("CREATE POLICY {float}c ON t FOR INSERT WITH CHECK (a / 2 = 1)"),
                    format!("POLICY \"{float}c\" ON TABLE \"t\""),
                ),
            ] {
                assert_eq!(
                    restore(&core, &sql, &[&format!("{mark}{target}")]),
                    Ok(()),
                    "{sql}"
                );
                want.push(match mark {
                    "" => format!("RESTORE ARITHMETIC FLOAT FOR {target}"),
                    _ => format!("-- @typed {target}"),
                });
            }
        }
        // 1 つの表の中で版が違う `CHECK` も、名前で対応づける（指示・印の並びは文の並びと違ってよい）。
        let sql = "CREATE TABLE u (a INTEGER, CONSTRAINT c1 CHECK (a / 2 = 1), \
                   CONSTRAINT c2 CHECK (a / 2 = 1), CONSTRAINT c3 CHECK (a > 0))";
        let c = |n: &str| format!("CHECK \"{n}\" ON TABLE \"u\"");
        let targets = [
            c("c2"),
            format!("typed {}", c("c3")),
            format!("typed {}", c("c1")),
        ];
        let targets: Vec<&str> = targets.iter().map(String::as_str).collect();
        assert_eq!(restore(&core, sql, &targets), Ok(()));
        want.push(format!("RESTORE ARITHMETIC FLOAT FOR {}", c("c2")));
        want.push(format!("-- @typed {}", c("c1")));
        want.push(format!("-- @typed {}", c("c3")));
        want.sort();
        assert_eq!(stored_ariths(&core), want);
    }

    /// 版を運ばない形式からの復元は、定義のすべてを倍精度で保存する（新しい定義の既定に任せない）。
    #[test]
    fn unrecorded_definitions_are_stored_as_float() {
        let (core, _g) = open("restore-def-source");
        ok(&core, TENANT, "CREATE TABLE t (a INTEGER)");
        for sql in [
            "CREATE TABLE u (a INTEGER, CONSTRAINT c1 CHECK (a > 0), CHECK (a < 9))",
            "CREATE INDEX i ON t ((a / 2))",
            "CREATE POLICY p ON t USING (a > 0) WITH CHECK (a > 1)",
        ] {
            core.restore_definition(
                &ctx(TENANT),
                &mut ddl_session(),
                sql,
                RestoredArithmetic::Unrecorded,
            )
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        let stored = stored_ariths(&core);
        assert_eq!(stored.len(), 4);
        assert!(
            stored.iter().all(|s| s.starts_with("RESTORE ARITHMETIC ")),
            "{stored:?}"
        );
    }

    /// 指示が過不足なく一致したときだけ作り、違えば何も作らない（`public` と SCHEMA 配下）。
    #[test]
    fn directives_must_cover_the_definitions_exactly() {
        let (core, _g) = open("restore-def-cover");
        ok(&core, TENANT, "CREATE SCHEMA s");
        ok(&core, "bob", "CREATE SCHEMA other");
        for (table, rel) in [("\"t\"", "\"t\""), ("s.t", "\"s\".\"t\"")] {
            let create = format!(
                "CREATE TABLE {table} (id BIGINT PRIMARY KEY, a INTEGER, \
                 CONSTRAINT \"c1\" CHECK (a > 0), CONSTRAINT \"c2\" CHECK (a / 2 < 9))"
            );
            let c1 = format!("CHECK \"c1\" ON TABLE {rel}");
            let c2 = format!("CHECK \"c2\" ON TABLE {rel}");
            let c3 = format!("CHECK \"c3\" ON TABLE {rel}");
            let policy = format!("POLICY \"c2\" ON TABLE {rel}");
            for bad in [
                vec![],
                vec![c1.as_str()],
                vec![&c1, &c3],
                vec![&c1, &c2, &c3],
                vec![&c1, &policy],
                vec![&c1, "INDEX \"c2\""],
                vec![&c1, "CHECK \"c2\" ON TABLE \"x\""],
                vec![&c1, "CHECK \"c2\" ON TABLE \"other\".\"t\""],
                vec![&c1, "CHECK \"c2\" ON TABLE \"absent\".\"t\""],
                vec![&c1, "CHECK \"c2\" ON TABLE \"#1.t\""],
            ] {
                assert_eq!(
                    restore(&core, &create, &bad),
                    Err("rejected".into()),
                    "{create} {bad:?}"
                );
            }
            assert_eq!(restore(&core, &create, &[&c2, &c1]), Ok(()));

            let index =
                |name: &str, body: &str| format!("CREATE INDEX \"{name}\" ON {table} {body}");
            for (name, body) in [("e", "((a / 2))"), ("p", "(a) WHERE a > 1")] {
                let sql = index(name, body);
                for bad in [vec![], vec!["INDEX \"zz\""], vec![c1.as_str()]] {
                    assert_eq!(restore(&core, &sql, &bad), Err("rejected".into()), "{sql}");
                }
                let target = format!("INDEX \"{name}\"");
                assert_eq!(restore(&core, &sql, &[&target]), Ok(()), "{sql}");
            }
            // 列だけの索引は式を持たないので、指示があれば余りとして拒否する。
            let plain = index("n", "(a)");
            assert_eq!(
                restore(&core, &plain, &["INDEX \"n\""]),
                Err("rejected".into())
            );
            assert_eq!(restore(&core, &plain, &[]), Ok(()));

            let sql = format!("CREATE POLICY \"p\" ON {table} USING (a > 0) WITH CHECK (a > 1)");
            let target = format!("POLICY \"p\" ON TABLE {rel}");
            for bad in [
                vec![],
                vec!["POLICY \"p\" ON TABLE \"x\""],
                vec!["INDEX \"p\""],
            ] {
                assert_eq!(restore(&core, &sql, &bad), Err("rejected".into()), "{sql}");
            }
            assert_eq!(restore(&core, &sql, &[&target]), Ok(()));
            let bare = format!("CREATE POLICY \"q\" ON {table}");
            assert_eq!(restore(&core, &bare, &[]), Ok(()));
        }
        // 同じ名前の `CHECK` が 2 つある文は、件数がそろっていても余った指示を拒否する。
        assert_eq!(
            restore(
                &core,
                "CREATE TABLE n (a INTEGER, CONSTRAINT c CHECK (a > 0), CONSTRAINT c CHECK (a > 1))",
                &["CHECK \"c\" ON TABLE \"n\"", "CHECK \"x\" ON TABLE \"n\""],
            ),
            Err("rejected".into())
        );
        assert_eq!(
            restore(&core, "CREATE TABLE n (a INTEGER, CHECK (a > 0))", &[]),
            Err("rejected".into()),
            "an unnamed CHECK cannot be matched"
        );
    }

    /// 3 種の `CREATE` 以外の文は、どちらの出所でも実行しない。
    #[test]
    fn only_the_three_create_statements_are_accepted() {
        let (core, _g) = open("restore-def-kinds");
        ok(
            &core,
            TENANT,
            "CREATE TABLE t (id BIGINT PRIMARY KEY, a INTEGER)",
        );
        let none = ArithmeticDirectives::default();
        for sql in [
            "CREATE TABLE c AS SELECT a FROM t",
            "ALTER TABLE t ADD CONSTRAINT ck CHECK (a > 0)",
            "CREATE VIEW v AS SELECT a FROM t",
            "INSERT INTO t (id, a) VALUES (1, 1)",
            "DROP TABLE t",
        ] {
            for source in [
                RestoredArithmetic::Unrecorded,
                RestoredArithmetic::Declared(&none),
            ] {
                let r = core.restore_definition(&ctx(TENANT), &mut ddl_session(), sql, source);
                assert!(matches!(r, Err(RestoreDefinitionError::Rejected)), "{sql}");
            }
        }
        ok(&core, TENANT, "CREATE TABLE c (a INTEGER)");
        ok(&core, TENANT, "INSERT INTO t (id, a) VALUES (1, -1)");
    }

    /// 式を持つ定義を作らないはずの枠は、綴りが似た別の文（スキーマ要素・コメントで隠した `CHECK` の追加）を実行しない。
    #[test]
    fn plain_frames_accept_only_their_own_statement() {
        use RestoredStatement::{AddForeignKey, CreateSchema, EnableRowSecurity};
        let (core, _g) = open("restore-def-plain");
        ok(&core, TENANT, "CREATE TABLE p (id BIGINT PRIMARY KEY)");
        ok(
            &core,
            TENANT,
            "CREATE TABLE t (id BIGINT PRIMARY KEY, a INTEGER, r BIGINT)",
        );
        let run = |sql: &str, expected| {
            core.restore_statement(&ctx(TENANT), &mut ddl_session(), sql, expected)
        };
        for (expected, sql) in [
            (
                CreateSchema,
                "CREATE SCHEMA s CREATE TABLE x (a INTEGER, CHECK (a / 2 = 1))",
            ),
            (CreateSchema, "CREATE SCHEMA s CREATE SEQUENCE q"),
            (CreateSchema, "CREATE SCHEMA IF NOT EXISTS s"),
            (CreateSchema, "CREATE TABLE x (a INTEGER)"),
            (
                AddForeignKey,
                "ALTER TABLE t ADD CONSTRAINT --c FOREIGN KEY\n c CHECK (a / 2 = 1)",
            ),
            (
                AddForeignKey,
                "ALTER TABLE t ADD CONSTRAINT /*c FOREIGN KEY */ c CHECK (a / 2 = 1)",
            ),
            (
                AddForeignKey,
                "ALTER TABLE t ADD CONSTRAINT f FOREIGN KEY (r) REFERENCES p (id), \
                 ADD CONSTRAINT c CHECK (a / 2 = 1)",
            ),
            (
                AddForeignKey,
                "ALTER TABLE t ADD CONSTRAINT f FOREIGN KEY (r) REFERENCES p (id), \
                 ADD CONSTRAINT g FOREIGN KEY (r) REFERENCES p (id)",
            ),
            (
                EnableRowSecurity,
                "ALTER TABLE t/**/ADD/**/CHECK(a/2=1)-- ENABLE ROW LEVEL SECURITY",
            ),
            (
                EnableRowSecurity,
                "ALTER TABLE t DISABLE ROW LEVEL SECURITY",
            ),
            (
                EnableRowSecurity,
                "ALTER TABLE t NO FORCE ROW LEVEL SECURITY",
            ),
        ] {
            // 複数の操作を並べた `ALTER TABLE` は構文段が先に拒否する（`42601`）。それ以外は文の形で拒否する。
            let r = run(sql, expected);
            let multiple = sql.contains("), ADD");
            assert!(
                matches!(r, Err(RestoreDefinitionError::Rejected)) || (multiple && r.is_err()),
                "{sql}"
            );
        }
        // 上のどれも実行していない（`CHECK` に反する行が入り、SCHEMA も無い）。
        ok(&core, TENANT, "INSERT INTO t (id, a) VALUES (1, 9)");
        for (expected, sql) in [
            (CreateSchema, "CREATE SCHEMA s"),
            (
                AddForeignKey,
                "ALTER TABLE t ADD CONSTRAINT f FOREIGN KEY (r) REFERENCES p (id) ON DELETE CASCADE",
            ),
            (EnableRowSecurity, "ALTER TABLE t ENABLE ROW LEVEL SECURITY"),
            (EnableRowSecurity, "ALTER TABLE t FORCE ROW LEVEL SECURITY"),
        ] {
            run(sql, expected).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }
}
