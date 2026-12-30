//! 論理ダンプの復元で、式を持つ定義（`CHECK`・式索引・部分索引・行ポリシー）を元の計算の版のまま作る入口
//! （RECOVER-16 のポインタ。Issue #4647。設計記録: `docs/design/stored-definition-arithmetic.md` §7）。
//!
//! 役割: wire-server の `dump-restore` は、表・索引・ポリシーを作る枠をすべて [`EngineCore::restore_definition`] へ渡す。
//! 版の出所は [`RestoredArithmetic`] で、ダンプの形式の版ごとに決まる。版は解析済みの文に付け、セッションや DB には
//! 残さない。通常の SQL（簡易・拡張クエリ、`COPY`、関数の本体、`DO`）は `CREATE` 文を解析するだけなので、
//! 版を付ける手段を持たない。
//!
//! 不変条件（fail-closed）:
//! - 文が作る式つきの定義の集合と、指示の対象の集合が過不足なく一致したときだけ実行する。違えば実行より前に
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
use crate::sql::udf_call::ExprArith;

/// 復元する定義の計算の版の出所。
#[derive(Debug, Clone, Copy)]
pub enum RestoredArithmetic<'a> {
    /// 版を運ばない形式のダンプ（ヘッダ `v2`）。その頃の定義はすべて倍精度で計算していた。
    Unrecorded,
    /// 版を運ぶ形式のダンプ（ヘッダ `v3`）。式を持つ定義 1 件につき 1 つの指示が要る。
    Declared(&'a ArithmeticDirectives),
}

/// [`EngineCore::restore_definition`] の失敗。
#[derive(Debug)]
pub enum RestoreDefinitionError {
    /// 指示と文が一致しない、または `CREATE TABLE`・`CREATE INDEX`・`CREATE POLICY` の 1 文でない。何も書いていない。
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
        self.restore_definition_unscrubbed(ctx, session, sql, |core, parsed| {
            core.assign_restored_arithmetic(ctx, parsed, arithmetic)
        })
        .map_err(|e| match e {
            RestoreDefinitionError::Sql(e) => RestoreDefinitionError::Sql(self.scrub_error(ctx, e)),
            e => e,
        })
    }

    /// 解析 → `prepare`（照合と版の付与）→ 実行。`prepare` が失敗したら実行しない。
    fn restore_definition_unscrubbed(
        &self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        sql: &str,
        prepare: impl FnOnce(&Self, &mut ParsedSql) -> Result<(), RestoreDefinitionError>,
    ) -> Result<(), RestoreDefinitionError> {
        let tokens = crate::sql::cursor::tokenize_marked_motion(sql, &self.result_limits)
            .map_err(SqlSurfaceError::from)?;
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
            )?
        };
        prepare(self, &mut parsed)?;
        let access_mode = crate::sql::transaction::session_access_mode(session);
        self.execute_parsed_in_session_inner(ctx, session, &parsed, access_mode)?;
        Ok(())
    }

    /// 解析済みの文を版の出所と照合し、作る定義のすべてに版を付ける。
    fn assign_restored_arithmetic(
        &self,
        ctx: &PolicyContext,
        parsed: &mut ParsedSql,
        arithmetic: RestoredArithmetic<'_>,
    ) -> Result<(), RestoreDefinitionError> {
        match arithmetic {
            RestoredArithmetic::Unrecorded => {}
            RestoredArithmetic::Declared(directives) => {
                self.require_exact_directives(ctx, parsed, directives)?;
            }
        }
        // 記録の無い形式でも、受理する指示が `FLOAT` だけの形式でも、作る定義は倍精度で計算する。
        stamp(parsed, ExprArith::Float)
    }

    /// 文が作る式つきの定義と指示の対象が 1 対 1 で一致することを確かめる。`directives` に重複は無い
    /// （[`ArithmeticDirectives::push`] が拒否する）。
    fn require_exact_directives(
        &self,
        ctx: &PolicyContext,
        parsed: &ParsedSql,
        directives: &ArithmeticDirectives,
    ) -> Result<(), RestoreDefinitionError> {
        let mut declared = Vec::with_capacity(directives.targets().len());
        for target in directives.targets() {
            declared.push(match target {
                ArithTarget::Check { name, table } => {
                    Definition::Check(name, self.restored_relation_key(ctx, table)?)
                }
                ArithTarget::Index { name } => Definition::Index(name),
                ArithTarget::Policy { name, table } => {
                    Definition::Policy(name, self.restored_relation_key(ctx, table)?)
                }
            });
        }
        let created = created_definitions(parsed)?;
        // 同じ名前を 2 回書いた文で件数だけがそろう場合も、余った指示を見逃さないよう両方向で確かめる。
        if created.len() == declared.len()
            && created.iter().all(|d| declared.contains(d))
            && declared.iter().all(|d| created.contains(d))
        {
            Ok(())
        } else {
            Err(RestoreDefinitionError::Rejected)
        }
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

/// 文が作る式つきの定義 1 件（表は内部キー）。
#[derive(PartialEq, Eq)]
enum Definition<'a> {
    Check(&'a str, String),
    Index(&'a str),
    Policy(&'a str, String),
}

/// 文が作る式つきの定義の一覧。書き出し（`catalog::ddl_export`）は `CHECK` に必ず名前を付けるので、名前の無い `CHECK` は
/// 指示と照合できず拒否する。
fn created_definitions(parsed: &ParsedSql) -> Result<Vec<Definition<'_>>, RestoreDefinitionError> {
    match parsed {
        ParsedSql::CreateTable(t) => t
            .checks
            .iter()
            .map(|c| match &c.name {
                Some(name) => Ok(Definition::Check(name, t.table_name.clone())),
                None => Err(RestoreDefinitionError::Rejected),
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

/// 解析済みの文が作る定義のすべてに計算の版を付ける。3 種の `CREATE` 文以外は拒否する。
fn stamp(parsed: &mut ParsedSql, arith: ExprArith) -> Result<(), RestoreDefinitionError> {
    match parsed {
        ParsedSql::CreateTable(t) => {
            for check in &mut t.checks {
                check.restored_arith = Some(arith);
            }
        }
        ParsedSql::CreateIndex(i) => i.restored_arith = Some(arith),
        ParsedSql::CreatePolicy(p) => p.restored_arith = Some(arith),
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

    fn directives(texts: &[&str]) -> ArithmeticDirectives {
        let mut d = ArithmeticDirectives::default();
        for t in texts {
            d.push(&format!("RESTORE ARITHMETIC FLOAT FOR {t}"))
                .unwrap_or_else(|_| panic!("{t}"));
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

    /// 復元が付けた版が、定義の種類ごとに保存の入口まで届く。今は新しい定義の既定も同じ `Float` なので、往復の試験では
    /// 付け忘れに気付けない。保存できない `Typed` を付けて、保存の入口（`catalog::require_float_arith`）が拒否することで
    /// 確かめる。
    #[test]
    fn the_stamped_version_reaches_the_catalog_for_every_kind() {
        let (core, _g) = open("restore-def-stamp");
        ok(
            &core,
            TENANT,
            "CREATE TABLE t (id BIGINT PRIMARY KEY, a INTEGER)",
        );
        for sql in [
            "CREATE TABLE u (a INTEGER, CONSTRAINT ck CHECK (a / 2 = 1))",
            "CREATE INDEX ie ON t ((a / 2))",
            "CREATE INDEX ip ON t (a) WHERE a / 2 = 1",
            "CREATE POLICY pu ON t FOR SELECT USING (a / 2 = 1)",
            "CREATE POLICY pc ON t FOR INSERT WITH CHECK (a / 2 = 1)",
        ] {
            let run = |arith| {
                core.restore_definition_unscrubbed(
                    &ctx(TENANT),
                    &mut ddl_session(),
                    sql,
                    |_, parsed| stamp(parsed, arith),
                )
            };
            assert!(
                matches!(run(ExprArith::Typed), Err(RestoreDefinitionError::Sql(_))),
                "{sql}"
            );
            run(ExprArith::Float).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }

    /// どちらの版の出所でも、作る定義のすべてに倍精度の版が付く（新しい定義の既定に任せない）。
    #[test]
    fn both_sources_stamp_every_definition_as_float() {
        let (core, _g) = open("restore-def-source");
        ok(&core, TENANT, "CREATE TABLE t (a INTEGER)");
        for (sql, targets, count) in [
            (
                "CREATE TABLE u (a INTEGER, CONSTRAINT c1 CHECK (a > 0), CONSTRAINT c2 CHECK (a < 9))",
                vec!["CHECK \"c1\" ON TABLE \"u\"", "CHECK \"c2\" ON TABLE \"u\""],
                2,
            ),
            ("CREATE INDEX i ON t ((a / 2))", vec!["INDEX \"i\""], 1),
            (
                "CREATE POLICY p ON t USING (a > 0) WITH CHECK (a > 1)",
                vec!["POLICY \"p\" ON TABLE \"t\""],
                1,
            ),
        ] {
            let declared = directives(&targets);
            for source in [
                RestoredArithmetic::Unrecorded,
                RestoredArithmetic::Declared(&declared),
            ] {
                let mut stamps = Vec::new();
                // 付いた版だけを見て、実行の前に止める（次の出所でも同じ文を使う）。
                let r = core.restore_definition_unscrubbed(
                    &ctx(TENANT),
                    &mut ddl_session(),
                    sql,
                    |core, parsed| {
                        core.assign_restored_arithmetic(&ctx(TENANT), parsed, source)?;
                        stamps = match parsed {
                            ParsedSql::CreateTable(t) => {
                                t.checks.iter().map(|c| c.restored_arith).collect()
                            }
                            ParsedSql::CreateIndex(i) => vec![i.restored_arith],
                            ParsedSql::CreatePolicy(p) => vec![p.restored_arith],
                            _ => Vec::new(),
                        };
                        Err(RestoreDefinitionError::Rejected)
                    },
                );
                assert!(r.is_err());
                assert_eq!(stamps, vec![Some(ExprArith::Float); count], "{sql}");
            }
        }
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
}
