//! トリガ本体が行を書くための狭い窓口（TABLE-45。実行モデルの D5・D9・D10）。
//!
//! 発火側（`tenant/trigger_insert.rs`）が、外側の文と同じ write txn・同じ呼び出しテナントの
//! `PolicyContext` を借用して作り、[`TriggerCall`](super::call::TriggerCall) に載せてトリガ関数の実体へ
//! 渡す。実体は raw な `redb::WriteTransaction` を持たず、この窓口の [`TriggerWriteHandle::insert_row`]・
//! `run_insert`・`run_delete` だけで書き、`with_read_source` の読み取り専用の源だけで読む。
//!
//! 契約（fail-closed）:
//! - 書き込みは SQL `INSERT` と同じ `tenant::insert_typed_row_unchecked` を通る（第 2 の書き込み経路を
//!   作らない）。呼び出し元の `PolicyContext` を差し替える手段は無く、行キーは常に呼び出しテナントの
//!   `(tenant_id, rowid)` になる（他テナントの行は構造上書けない）
//! - 台帳は `Disabled`（外側の文の 1 エントリだけが台帳に載る。D10）
//! - 書き込み先の表に INSERT トリガがあれば入れ子で発火する。深さは `trigger::depth` が数え、上限超過は
//!   `54001`。通過証の無い（未結線の）経路では `0A000`
//! - 表名は裸の識別子だけ受理し、SCHEMA 配下の内部キー（`#<id>.<name>`）は不在と同じ応答で拒否する
//!   （内部 ID から他テナントの SCHEMA の表を指せない）
//! - 書いた表名を記録し、発火側が遅延 FK の検査対象にする
//!
//! 本番の結線は `core::plpgsql_trigger_host`（`run_insert`・`run_write` の `UPDATE`・`run_delete`・`with_read_source`・
//! `function_def`／`table_schema`）。外側の行ループが進行中の表への `DELETE` は `trigger::row_loop` の暫定ガードで拒否する。

use std::cell::{Cell, RefCell};

use crate::catalog::TableSchema;
use crate::policy::PolicyContext;
use crate::row_codec::Value;
use crate::sql::allowlist::SqlSurfaceError;
use crate::storage::read_source::ReadSource;
use crate::tenant::{TenantWriteError, WriteTarget};

/// トリガ本体の読み取り専用の読み取り源（外側の write txn の薄い包み。Issue #3187）。
/// [`ReadSource`] だけを公開し、書き込みハンドルへ到達できない（変更ログの捕捉を経ない裏口にならない）。
/// 確定済みスナップショットではないため `snapshot()` は `None` で、キャッシュ経路へは落ちない。
pub(crate) struct TriggerReadSource<'a>(&'a redb::WriteTransaction);

impl ReadSource for TriggerReadSource<'_> {
    type Table<'s, K: redb::Key + 'static, V: redb::Value + 'static>
        = <redb::WriteTransaction as ReadSource>::Table<'s, K, V>
    where
        Self: 's;

    fn open_table<'s, K: redb::Key + 'static, V: redb::Value + 'static>(
        &'s self,
        def: redb::TableDefinition<'_, K, V>,
    ) -> Result<Self::Table<'s, K, V>, redb::TableError> {
        ReadSource::open_table(self.0, def)
    }

    fn snapshot(&self) -> Option<&redb::ReadTransaction> {
        None
    }
}

/// トリガ内書き込みの窓口。フィールドはすべて非公開で、構築は発火側（`tenant`）だけが行う。
pub(crate) struct TriggerWriteHandle<'a> {
    write_txn: &'a redb::WriteTransaction,
    ctx: &'a PolicyContext,
    /// 入れ子の発火に使う通過証。`None`（未結線の経路）なら入れ子は従来どおり `0A000`。
    runtime: Option<&'a super::TriggerRuntime<'a>>,
    written_tables: RefCell<Vec<String>>,
    /// 本体が採番状態（`nextval`・`setval`）を書いたか。表を書かなくても外側の write txn を確定させる根拠。
    sequence_written: Cell<bool>,
}

impl<'a> TriggerWriteHandle<'a> {
    /// 外側の文の write txn と呼び出しテナントの文脈を借用して作る。`runtime` は外側の文が
    /// 使った通過証で、トリガ本体の書き込みが別のトリガを発火させるときに引き継ぐ（Issue #1727）。
    pub(crate) fn new(
        write_txn: &'a redb::WriteTransaction,
        ctx: &'a PolicyContext,
        runtime: Option<&'a super::TriggerRuntime<'a>>,
    ) -> Self {
        Self {
            write_txn,
            ctx,
            runtime,
            written_tables: RefCell::new(Vec::new()),
            sequence_written: Cell::new(false),
        }
    }

    /// 外側の文の write txn（権限ゲートの ACL の読み取り元にだけ使う。書き込みには使わない）。
    pub(crate) fn write_txn(&self) -> &'a redb::WriteTransaction {
        self.write_txn
    }

    /// 表 `table`（裸の識別子）へ 1 行（`values` は `schema.columns` と同じ幅・順）を、呼び出し
    /// テナントの行として書く。`id` は従来方式の表の利用者指定 id（採番方式・移行済みの表では
    /// `None` で払い出す）。制約検査・索引同期・世代の更新は SQL `INSERT` と同じ経路で行う。
    // 本番のホスト（Issue #3184・#3185）は本文の INSERT を SQL 経路で実行するため、この窓口の呼び出し元は
    // 他表への書き込みを注入するテストだけ。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn insert_row(
        &self,
        table: &str,
        id: Option<u64>,
        values: &[Value],
    ) -> Result<(), SqlSurfaceError> {
        // 全幅の値を受ける生の窓口（テスト専用）は値の列を持たない経路と同じく結線しない（Issue #3328・#3329。
        // 生成列を持つ表へは `0A000`）。入れ子の書き込みは結線済みを継承しない。
        let _generated_suspend = crate::sql::generated_column::GeneratedComputeScope::suspend();
        if table.starts_with('#') {
            // 内部キーは窓口から受けない（不在と同じ応答）。
            return Err(SqlSurfaceError::UndefinedTable {
                name: table.to_string(),
            });
        }
        let schema: TableSchema =
            crate::catalog::require_table_schema_write_any_identity(self.write_txn, table)
                .map_err(|e| crate::sql::exec::map_insert_write_error(TenantWriteError::from(e)))?;
        let (row_id, id_omitted) = match (id, schema.is_migrated_id(), schema.is_allocated()) {
            // 採番方式は利用者指定の id を持たない（呼び出し元の id は仮値）。
            (_, _, true) => (0, false),
            (Some(id), _, false) => (id, false),
            (None, true, false) => (0, true),
            (None, false, false) => {
                return Err(SqlSurfaceError::InvalidInput {
                    detail: "row id is required for this table".to_string(),
                })
            }
        };
        crate::tenant::insert_typed_row_unchecked(
            WriteTarget::InTxn(self.write_txn),
            table,
            self.ctx,
            row_id,
            crate::storage::Visibility::Private,
            values,
            crate::recovery::ledger::LedgerWrite::Disabled,
            None,
            &[],
            id_omitted,
            // 入れ子で発火する。深さは `trigger::depth` が数え、超過は `54001`。通過証が無い
            // （未結線の）経路では書き込み先に INSERT トリガがあれば `0A000`（fail-closed）。
            self.runtime,
            None,
        )
        .map_err(crate::sql::exec::map_insert_write_error)?;
        let mut written = self.written_tables.borrow_mut();
        if !written.iter().any(|t| t == table) {
            written.push(table.to_string());
        }
        Ok(())
    }

    /// 呼び出しテナントの文脈（読み取り専用の借用。差し替える手段は無い）。トリガ用ホストが、主体の写しの
    /// 解決テナントと照合するのと、`CorePlHost` の `ctx` に使う（Issue #3184）。
    pub(crate) fn policy_context(&self) -> &'a PolicyContext {
        self.ctx
    }

    /// 呼び出しテナントの scope から、同じ write txn 内で関数定義を 1 件引く（引数なしの関数。トリガ関数は
    /// 引数を持たない）。不在・他テナントの関数は区別のない `None`（scope が構造上テナントに固定される）。
    /// カタログの I/O 失敗は固定文言の `Internal` に丸める（Issue #3184）。
    pub(crate) fn function_def(
        &self,
        function_key: &str,
    ) -> Result<Option<crate::catalog::function::FunctionDef>, SqlSurfaceError> {
        crate::catalog::function::get_function_in_txn(
            self.write_txn,
            self.ctx.tenant_id(),
            function_key,
            "",
        )
        .map_err(|_| SqlSurfaceError::Internal {
            detail: "failed to load trigger function".to_string(),
        })
    }

    /// 表 `table` のスキーマを、外側と同じ write txn から読む（同じ Tx 内の DDL を取り込む。`insert_row` と同じ
    /// 読み方）。トリガ本体の `INSERT ... VALUES` の束縛に使う（Issue #3184）。
    pub(crate) fn table_schema(&self, table: &str) -> Result<TableSchema, SqlSurfaceError> {
        crate::catalog::require_table_schema_write_any_identity(self.write_txn, table)
            .map_err(|e| crate::sql::exec::map_insert_write_error(TenantWriteError::from(e)))
    }

    /// 解決済みの関係キー `key` のスキーマを、外側の write txn から読み取り専用で引く（Issue #3719）。
    /// `core::plpgsql_host` の `42702` 検査・`%TYPE`・`%ROWTYPE` の解決が、同じ Tx で DDL 済みの表の形を
    /// 取り込むための口。確定済みカタログへは落とさない（fail-closed）。不在・形式不正は区別のない `Ok(None)`、
    /// 中断・破損・I/O は固定文言へ写して伝播する。raw な write txn は出さない。
    pub(crate) fn relation_schema(
        &self,
        key: &str,
    ) -> Result<Option<TableSchema>, SqlSurfaceError> {
        self.with_read_source(
            |src| match crate::catalog::get_table_schema_in_txn(src, key) {
                Ok(s) => Ok(Some(s)),
                Err(
                    crate::catalog::CatalogError::TableNotFound(_)
                    | crate::catalog::CatalogError::Invalid(_),
                ) => Ok(None),
                Err(e) => Err(crate::catalog::table_lookup_error(e)),
            },
        )
    }

    /// 外側の write txn を書き込み先にして `f` を実行し、成功したら `table`（書き込みの対象表）を書いた表として
    /// 記録する（Issue #3184・#3186）。トリガ本体の `INSERT ... VALUES`・`UPDATE` が SQL の同じ文と同じ実行本体
    /// （`sql::exec` の `execute_*_in`）を通すための口で、raw な write txn は `f` の中の `WriteTarget` としてだけ
    /// 見える。記録は遅延 FK の確定対象・世代の更新・明示 Tx の書き込み印に使われる（漏れると fail-open）。
    /// 台帳は呼び出し側が `CompareOnlyWithoutLedger` を明示して記録させない（D10）。
    pub(crate) fn run_write<T>(
        &self,
        table: &str,
        f: impl FnOnce(WriteTarget<'_>) -> Result<T, SqlSurfaceError>,
    ) -> Result<T, SqlSurfaceError> {
        // 入れ子の書き込みは外側の文の「生成列の計算点が結線済み」を継承せず、本体の書き込み先の表で張り直す
        // （TABLE-50・Issue #3329）。束縛は通常の `bind_insert_form`／`bind_update_form` を通るため、本体からの
        // 生成列への明示値は `428C9`。drop で外側の文のスコープへ戻る。
        let _generated_scope =
            crate::sql::generated_column::GeneratedComputeScope::enter_trigger_body(table);
        let out = f(WriteTarget::InTxn(self.write_txn))?;
        self.note_written(table);
        Ok(out)
    }

    /// [`Self::run_insert`] の `DELETE` 版（Issue #3187）。契約は同じで、成功時に `table`（`DELETE` の対象表）を
    /// 書いた表として記録する。親行の削除で子が宙に浮く遅延 FK を COMMIT 時（Autocommit は文の終わり）に
    /// 検査させるための記録で、漏れると fail-open になる。
    pub(crate) fn run_delete<T>(
        &self,
        table: &str,
        f: impl FnOnce(WriteTarget<'_>) -> Result<T, SqlSurfaceError>,
    ) -> Result<T, SqlSurfaceError> {
        let out = f(WriteTarget::InTxn(self.write_txn))?;
        self.note_written(table);
        // 参照アクションで書き換わった連鎖先の表（孫以降を含む）も書いた表へ記録する。記録しないと、
        // 連鎖先を親とする遅延 FK が autocommit・COMMIT のどちらでも検査されず fail-open になる。
        for cascaded in self.cascaded_delete_tables(table)? {
            self.note_written(&cascaded);
        }
        Ok(out)
    }

    /// `table` の行の `DELETE` が参照アクションで波及しうる表の名前を集める（`table` 自身は含まない）。
    /// 連鎖は「削除された表」と「キー列が更新された表」の 2 状態で追う（`constraint` の
    /// `propagate_referential_actions` と同じ規則）。削除された親は `ON DELETE` で、`CASCADE` なら子も削除、
    /// `SET NULL`／`SET DEFAULT` なら子の FK 列が更新される。キー列が更新された親は、更新列を参照する FK の
    /// `ON UPDATE`（`NoAction` 以外）で子の FK 列が更新され、その先へ続く。訪問済みは (表, 状態) 単位で持つので、
    /// 同じ子へ SET NULL と CASCADE の別 FK で到達しても、CASCADE 側の孫以降を必ず再探索する。循環も止まる。
    /// カタログを読めない場合は `Err`（fail-closed）。
    fn cascaded_delete_tables(&self, table: &str) -> Result<Vec<String>, SqlSurfaceError> {
        use crate::catalog::ReferentialAction as Ra;
        // 状態の訪問済み: (表名の小文字, None=削除 / Some(列名)=その列が更新)。
        let mut seen: Vec<(String, Option<String>)> = vec![(table.to_ascii_lowercase(), None)];
        // 探索待ち: (表名, None=削除 / Some(更新された列名の一覧))。
        let mut stack: Vec<(String, Option<Vec<String>>)> = vec![(table.to_string(), None)];
        let mut out: Vec<String> = Vec::new();
        let start = table.to_ascii_lowercase();
        while let Some((parent, change)) = stack.pop() {
            let referencing =
                crate::catalog::referencing_foreign_keys_in_txn(self.write_txn, &parent).map_err(
                    |e| crate::sql::exec::map_insert_write_error(TenantWriteError::from(e)),
                )?;
            for (child, fk) in referencing {
                // この FK が発火するアクションと、子で変わるもの（None=子行の削除 / Some=FK 列の更新）。
                let (action, child_change) = match &change {
                    None => (fk.on_delete(), None),
                    Some(cols) => {
                        // 疑似列 `id` 参照は ON UPDATE で発火しない。採番方式の親の `id` は普通の列で
                        // 更新されうるため列参照と同じ扱いにする（Issue #3180）。親スキーマを読めない場合は
                        // `Err`（fail-closed）。更新列を参照しない FK も発火しない。
                        let parent_schema =
                            crate::catalog::require_table_schema_write_any_identity(
                                self.write_txn,
                                &parent,
                            )
                            .map_err(|e| {
                                crate::sql::exec::map_insert_write_error(TenantWriteError::from(e))
                            })?;
                        if fk.references_parent_pseudo_id(&parent_schema)
                            || !fk.parent_columns().iter().any(|c| cols.contains(c))
                        {
                            continue;
                        }
                        (fk.on_update(), Some(fk.columns().to_vec()))
                    }
                };
                let child_change = match action {
                    Ra::NoAction | Ra::Restrict => continue,
                    Ra::Cascade => child_change,
                    // SET NULL・SET DEFAULT は、どちらの経路でも子の FK 列の更新になる。
                    _ => Some(fk.columns().to_vec()),
                };
                let key = child.name.to_ascii_lowercase();
                if key != start && !out.iter().any(|t| t.eq_ignore_ascii_case(&child.name)) {
                    out.push(child.name.clone());
                }
                match child_change {
                    None => {
                        if !seen.contains(&(key.clone(), None)) {
                            seen.push((key, None));
                            stack.push((child.name.clone(), None));
                        }
                    }
                    Some(cols) => {
                        let mut fresh: Vec<String> = Vec::new();
                        for c in cols {
                            if !seen.contains(&(key.clone(), Some(c.clone()))) {
                                seen.push((key.clone(), Some(c.clone())));
                                fresh.push(c);
                            }
                        }
                        if !fresh.is_empty() {
                            stack.push((child.name.clone(), Some(fresh)));
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// 外側と同じ write txn を読み取り源として `f` を実行する（トリガ本体の表を読む `SELECT`。Issue #3187）。
    /// 自 txn の未 commit の変更（外側の文が先に書いた行を含む）が見える。`f` へ渡すのは読み取り専用の
    /// [`TriggerReadSource`] だけで、raw な `WriteTransaction` は出さない。
    pub(crate) fn with_read_source<T>(
        &self,
        f: impl FnOnce(&TriggerReadSource<'_>) -> Result<T, SqlSurfaceError>,
    ) -> Result<T, SqlSurfaceError> {
        f(&TriggerReadSource(self.write_txn))
    }

    /// `table` の行の `DELETE` が参照アクションで波及しうる表（[`Self::cascaded_delete_tables`] と同じ追跡。
    /// ON UPDATE の連鎖を含む）のうち、`is_blocked` が真になるものがあるか（行ループ進行中の表の検出に使う。
    /// Issue #3187 の D6 ガードの拡張）。カタログを読めない場合は検出できないので `Err`（呼び出し側は
    /// fail-closed で拒否する）。
    pub(crate) fn delete_reaches_table(
        &self,
        table: &str,
        is_blocked: impl Fn(&str) -> bool,
    ) -> Result<bool, SqlSurfaceError> {
        Ok(self
            .cascaded_delete_tables(table)?
            .iter()
            .any(|t| is_blocked(t)))
    }

    /// 書いた表として記録する（重複なし。書いた順）。
    fn note_written(&self, table: &str) {
        let mut written = self.written_tables.borrow_mut();
        if !written.iter().any(|t| t == table) {
            written.push(table.to_string());
        }
    }

    /// [`Self::run_write`] の `INSERT` 向けの別名（Issue #3184 からの呼び出し元を保つ）。
    pub(crate) fn run_insert<T>(
        &self,
        table: &str,
        f: impl FnOnce(WriteTarget<'_>) -> Result<T, SqlSurfaceError>,
    ) -> Result<T, SqlSurfaceError> {
        self.run_write(table, f)
    }

    /// 採番関数（`nextval`・`setval`・`lastval`）を外側の write txn で実行する。永続状態を書いた場合は
    /// 書いた印を立てる（表を書かない本体でも外側の文が write txn を確定し、払い出し済みの値を失わない）。
    pub(crate) fn run_sequence_write<T>(
        &self,
        f: impl FnOnce(&redb::WriteTransaction) -> Result<(T, bool), SqlSurfaceError>,
    ) -> Result<T, SqlSurfaceError> {
        // 失敗しても状態行が書かれた可能性（setval の後段の失敗等）に備え、実行前に印を立てない契約にする:
        // 失敗は外側の文ごと巻き戻る。
        let (out, wrote) = f(self.write_txn)?;
        if wrote {
            self.sequence_written.set(true);
        }
        Ok(out)
    }

    /// トリガが採番状態を書いたか。
    pub(crate) fn wrote_sequence(&self) -> bool {
        self.sequence_written.get()
    }

    /// トリガが表または採番状態を書いたか（外側の文が write txn を確定する判定。遅延 FK の対象は
    /// [`Self::written_tables`] のまま）。
    pub(crate) fn wrote_any(&self) -> bool {
        self.sequence_written.get() || !self.written_tables.borrow().is_empty()
    }

    /// これまでにトリガが書いた表名（重複なし。書いた順）。
    pub(crate) fn written_tables(&self) -> Vec<String> {
        self.written_tables.borrow().clone()
    }
}

/// トリガ本体の埋め込み SQL の未修飾名解決が、外側の文の共有 write txn へ非表の関係（ビュー・matview・SEQUENCE）の
/// 有無を点照会するための窓口（Issue #3633）。DDL 済みの Tx の重ね見（`sql::txn_overlay`）が張られた区間で、
/// 発火元の `search_path` を引き継ぐ本体の名前解決が使う。write txn 自体は公開せず、`key` 1 件の有無だけを返す。
impl crate::sql::txn_overlay::NonTableProbe for TriggerWriteHandle<'_> {
    fn internal_tables(&self) -> crate::catalog::Result<crate::catalog::InternalTables> {
        crate::catalog::internal_tables_in(self.write_txn)
    }

    fn non_table_presence_with(
        &self,
        tables: crate::catalog::InternalTables,
        key: &str,
    ) -> crate::catalog::Result<crate::catalog::NonTablePresence> {
        crate::catalog::non_table_relation_presence_with(self.write_txn, tables, key)
    }

    fn index_presence(&self, key: &str) -> crate::catalog::Result<bool> {
        crate::catalog::index_exists_in_source(self.write_txn, key)
    }
}
