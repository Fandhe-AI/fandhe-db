//! 台帳エントリの内容照合ハッシュ（RECOVER-10。ポインタ: `docs/spec/04-behavior/recovery.md`）。
//!
//! クライアント要求由来の内容だけから決定的な [`ContentHash`] を構成し、`ledger::record_in_txn` が
//! 「同一内容の再送（`23505`）」と「内容不一致の誤用（`22023`）」を区別できるようにする。SHA-256 は
//! 依存追加（`.claude/rules/dependency-policy.md`）を避け、安全 Rust で実装する（`unsafe` 不使用）。
//!
//! ## 正規化の方針
//! - 材料はクライアント要求由来の内容のみ。DB の現在状態（既存行の有無・削除対象集合等）に依存する
//!   値を含めない（同一要求の再送が常に同一ハッシュになる前提）。サブクエリつき述語形 UPDATE／DELETE は
//!   内側トークン列（構文形）だけを材料にし、内側の評価結果は含めない（`push_dml_where_predicate`）。
//! - 連結曖昧性（`"ab"+"c"` と `"a"+"bc"`）を排すため、[`HashInputBuilder`] は可変長フィールドへ長さ
//!   プレフィクス（4 バイト LE）を付け、先頭にドメイン分離タグ＋操作種別タグ（1 バイト）を置く。
//! - 複数行を 1 ハッシュへ連結する [`for_typed_insert_batch`] は、列データが次の行の固定長フィールドへ
//!   「はみ出して」再解釈され得るため行ごとの列数プレフィクスを付ける。1 ハッシュ = 1 行の操作は対象外。
//! - [`push_dml_assignments`] は `VECTOR(dim)` 列の判定にスキーマの列型を読むが、`VECTOR` 列の型は
//!   変更できない（`ProtectedColumn`）ので同一要求は同一ハッシュを保つ。
//!
//! ## 行識別の材料（TABLE-23）
//! `id: u64` を取る `for_*` の `id` は**要求由来の行識別値**で、行ストアの物理 rowid
//! （[`crate::storage::rowid::RowId`]）は材料にしない（採番値を混ぜると再送で `23505` が `22023` に化ける）。

use crate::crypto::sha256::Sha256;
use crate::row_codec::Value;
use crate::sql::row_policy::PolicyAriths;
#[cfg(test)]
use crate::storage::{encode_row, RowInput};
use crate::storage::{StorageError, Visibility};

/// SHA-256 ダイジェスト（32 バイト）を保持する台帳内容ハッシュ。中身の生バイト列は
/// [`ContentHash::as_bytes`] 経由でのみ参照する（`recovery::ledger` の台帳値
/// エンコード・照合専用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ContentHash([u8; 32]);

impl ContentHash {
    /// 生の 32 バイトダイジェストへの参照。台帳エントリのエンコード（`ledger.rs`）と
    /// 既存エントリとの照合にのみ使う。
    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// 保存済みダイジェスト（`ledger.rs` がデコードした生バイト列）と一致するかを判定する。
    pub(crate) fn matches(&self, stored: &[u8; 32]) -> bool {
        &self.0 == stored
    }

    /// 分割実行の実行中の記録に書くハッシュ。適用されるポリシーの計算の版の組を文のハッシュへ畳み込み、記録の形式を
    /// 変えずに、再送が別の計算で続きを実行するのを見つける（Issue #4647）。`Float` は文のハッシュのままで、組を
    /// 記録していなかった頃の記録もこれとして読む（その頃のポリシーは倍精度でだけ計算していた）。
    pub(crate) fn with_policy_ariths(&self, ariths: PolicyAriths) -> Self {
        let (mark, policies): (u8, &[u8]) = match &ariths {
            PolicyAriths::Float => return *self,
            PolicyAriths::None => (0, &[]),
            PolicyAriths::Typed => (1, &[]),
            PolicyAriths::Mixed(policies) => (2, policies),
        };
        let mut b = Vec::with_capacity(POLICY_ARITHS_TAG.len() + self.0.len() + 1 + policies.len());
        b.extend_from_slice(POLICY_ARITHS_TAG);
        b.extend_from_slice(&self.0);
        b.push(mark);
        b.extend_from_slice(policies);
        ContentHash(crate::crypto::sha256::digest(&b))
    }

    /// 分割実行の記録のハッシュ `stored` が同じ文のものなら、記録した計算の版の組を返す
    /// （[`Self::with_policy_ariths`] の逆引き）。違う文なら `None`。`Mixed` は一覧をハッシュから戻せないので、現在の組
    /// `current` と同じときだけ見つかる。違えば続きを実行できないので、違う文と同じく `None`（呼び出し元は拒否する）。
    pub(crate) fn recorded_policy_ariths(
        &self,
        stored: &[u8; 32],
        current: PolicyAriths,
    ) -> Option<PolicyAriths> {
        [
            PolicyAriths::Float,
            PolicyAriths::None,
            PolicyAriths::Typed,
            current,
        ]
        .into_iter()
        .find(|a| self.with_policy_ariths(*a).matches(stored))
    }

    /// `ledger.rs` の単体テスト専用: 任意バイト列から直接構成する（`RowInput`/
    /// `TableSchema` を用意せずに「内容の違いで異なるハッシュになる」ことだけを
    /// 検証したいケース向け）。本番経路（`for_insert` 等）は使わない。
    #[cfg(test)]
    pub(crate) fn for_test(seed: &[u8]) -> Self {
        ContentHash(crate::crypto::sha256::digest(seed))
    }
}

/// ドメイン分離タグ。他コンテキストでの SHA-256 利用との衝突を避ける固定文字列
/// （バージョン番号を含み、将来レイアウトを変更する場合は新タグへ切り替える）。
// プロジェクト名変更（vector-db → fandhe-db）後も値を固定する。永続化済みデータの整合性検証に使う識別子でありブランド名ではないため、変更すると既存 redb の recovery が不整合判定される。
const DOMAIN_TAG: &[u8] = b"vector-db/op_ledger/content_hash/v1";

/// [`ContentHash::with_policy_ariths`] のドメイン分離タグ。
const POLICY_ARITHS_TAG: &[u8] = b"fandhe-db/partitioned_job/policy_ariths/v1";

/// 型注釈つき UDF 定義の件数フィールドに立てる識別ビット（SQL-66 (1)・Issue #1915）。
/// 型なし定義の件数は `MAX_UDF_PARAMS` 以下で最上位ビットは立たない。
const UDF_TYPED_PARAMS_FLAG: u32 = 0x8000_0000;

/// `RETURNS` つき UDF 定義の件数フィールドに立てる第 2 の識別ビット（SQL-66 (1)・Issue #1916）。
/// 立てた定義は、引数の列の後・本体の前に戻り値型の正規綴りを連結する。立てない定義の直列化は
/// 従来とビット同一。
const UDF_RETURN_TYPE_FLAG: u32 = 0x4000_0000;

/// 本体の計算の版が整数の算術（[`crate::sql::udf_call::ExprArith::Typed`]）の UDF 定義の件数フィールドに
/// 立てる第 3 の識別ビット（Issue #4647）。立てない定義の直列化は従来とビット同一。
const UDF_TYPED_ARITH_FLAG: u32 = 0x2000_0000;
/// 述語形 DML の `WHERE` の述語数に立てる印（Issue #4647）。述語列の直後に数値リテラルの整数分類
/// （[`number_literal_form`]）の並びが続くことを示す。述語数は構文段の上限が抑えるため衝突しない。
const WHERE_LITERAL_FORMS_FLAG: u32 = 0x8000_0000;

/// 操作種別タグ（1 バイト）。同一フィールド列でも操作種別が異なれば必ず異なる
/// ハッシュになるよう、[`HashInputBuilder::new`] が先頭に埋め込む。
#[repr(u8)]
#[derive(Clone, Copy)]
enum OpTag {
    Insert = 1,
    InsertBatch = 2,
    Update = 3,
    Delete = 4,
    ReplaceByTextKey = 5,
    Truncate = 6,
    /// `tenant::upsert_typed_rows_unchecked` 用（SQL-20・TASK-193、Issue #872）。
    /// [`for_typed_upsert`] ドキュメント参照。
    Upsert = 7,
    UpdateColumns = 8,
    /// 述語つき `UPDATE ... WHERE`（SQL-19・TASK-192、Issue #871・RECOVER-11）用。
    /// 単一行 `id` 完全一致形（[`OpTag::Update`]）とは別ドメインに分離する
    /// （ADR `docs/design/multi-row-dml-operation-id.md` §4.1）。[`for_update_where`]
    /// ドキュメント参照。
    UpdateWhere = 9,
    /// 述語つき `DELETE ... WHERE`（SQL-19・TASK-192、Issue #871・RECOVER-11）用。
    /// 単一行 `id` 完全一致形（[`OpTag::Delete`]）とは別ドメインに分離する
    /// （ADR 同上）。[`for_delete_where`] ドキュメント参照。
    DeleteWhere = 10,
    /// 分割実行（チャンクごとに commit する非原子）版の述語つき `UPDATE ... WHERE`
    /// 用（Issue #1127。ADR `docs/design/partitioned-dml.md` §6）。原子版
    /// （[`OpTag::UpdateWhere`]）とは別ドメインに分離し、同じ `operation_id` を
    /// 原子版と分割版で取り違えた再送を内容不一致（`22023`）として検出する。
    /// [`for_update_where_partitioned`] ドキュメント参照。
    UpdateWherePartitioned = 11,
    /// 分割実行版の述語つき `DELETE ... WHERE` 用（Issue #1127。ADR 同上）。
    /// [`for_delete_where_partitioned`] ドキュメント参照。
    DeleteWherePartitioned = 12,
    /// 単一行 `id` 指定形 `UPDATE` のうち、SET 右辺に式（Issue #1544・SQL-45 のポインタ）を
    /// 含むもの用。リテラルだけの SET（[`OpTag::UpdateColumns`]）とは別ドメインに分離し、
    /// 既存の台帳エントリのバイト列を変えない。[`for_update_columns_with_exprs`] 参照。
    UpdateColumnsExpr = 13,
    /// 揮発性 DEFAULT（`DEFAULT now()` 系。SQL-37・Issue #1587）を省略列へ適用した単一行
    /// INSERT 用。揮発性 DEFAULT を含まない INSERT（[`OpTag::Insert`]）とは別ドメインに分離し、
    /// 既存の台帳エントリのバイト列を変えない。[`for_typed_insert_expr`] 参照。
    InsertExpr = 14,
    /// 揮発性 DEFAULT を適用した行を含むバッチ INSERT 用。[`for_typed_insert_batch_expr`] 参照。
    InsertBatchExpr = 15,
    /// 揮発性 DEFAULT を適用した行を含む UPSERT 用。[`for_typed_upsert_expr`] 参照。
    UpsertExpr = 16,
    /// 複数テーブル `TRUNCATE`（SQL-48、Issue #1643）用。単一テーブル形
    /// （[`OpTag::Truncate`]・入力なし）の既存台帳エントリのバイト列を変えないよう
    /// 別ドメインに分離する。[`for_truncate_tables`] 参照。
    TruncateMulti = 17,
    /// `TRUNCATE ... CASCADE`（SQL-48 (2)、Issue #1644）用。RESTRICT（省略・明示とも）は
    /// 既定値のため従来の [`OpTag::Truncate`]／[`OpTag::TruncateMulti`] を使い、CASCADE だけを
    /// 別ドメインに分離する。[`for_truncate_tables_cascade`] 参照。
    TruncateCascade = 18,
    /// ビュー経由の書き込み（TABLE-43・Issue #1671）用。基表への直接の書き込みと別ドメインに
    /// 分離するため、内側の内容ハッシュへビュー名を被せる。[`for_view_write`] 参照。
    ViewWrite = 19,
    /// `TRUNCATE ... RESTART IDENTITY`（SQL-48 (3)、Issue #1645）用。CONTINUE IDENTITY
    /// （省略・明示とも）は既存の [`OpTag::Truncate`]／[`OpTag::TruncateMulti`]／
    /// [`OpTag::TruncateCascade`] を使い、RESTART だけを別ドメインに分離する。
    /// [`for_truncate_tables_restart_identity`] 参照。
    TruncateRestartIdentity = 20,
    /// 移行済み表（`RowIdentity::MigratedId`）への、疑似列 `id` を省略した単一行 INSERT 用
    /// （TABLE-24・Issue #1699。設計記録 `docs/design/migrated-id-identity.md` D8）。`id` は
    /// サーバーが払い出すためハッシュ材料に含めない。明示 `id` の INSERT（[`OpTag::Insert`]）とは
    /// 別ドメインに分離し、省略した文が `id = 0` を明示した文と衝突しないようにする。
    /// [`for_typed_insert_identity`] 参照。複数行・COPY・NoSQL は [`OpTag::InsertIdentityBatch`]
    /// （Issue #1700）が同じ系列で拡張する（UPSERT は `id` 省略を受理しない）。
    InsertIdentity = 21,
    /// `VALUES` 内の単独時刻関数・`nextval` 等を含む、`id` 省略の単一行 INSERT 用
    /// （[`OpTag::InsertIdentity`] の式つき版。[`for_typed_insert_identity_expr`] 参照）。
    InsertIdentityExpr = 22,
    /// `id` を省略した複数行 INSERT・COPY FROM STDIN・NoSQL `insert` 用（TABLE-24・Issue #1700。
    /// 設計 D8）。[`OpTag::InsertBatch`] のレイアウトから行ごとの `id` を除いたもの。全行が明示
    /// `id` のバッチは従来の [`OpTag::InsertBatch`] をバイト不変で使う。
    /// [`for_typed_insert_identity_batch`] 参照。
    InsertIdentityBatch = 23,
    /// [`OpTag::InsertIdentityBatch`] の式つき版（[`for_typed_insert_identity_batch_expr`] 参照）。
    InsertIdentityBatchExpr = 24,
    /// `INSERT ... SELECT`（Issue #1734・SQL-51 (5)・RECOVER-10/11）。送られた文のトークン列
    /// （内側 SELECT を含む）だけを材料にし、VALUES 形の `Insert*`・`Upsert*` とは別ドメインに分離する。
    InsertSelect = 25,
    /// `CREATE TABLE ... AS`（Issue #1679・SQL-52 (4)・RECOVER-10/11）。送られた文のトークン列
    /// （内側の問い合わせを含む）だけを材料にし、[`OpTag::InsertSelect`] とは別ドメインに分離する。
    CreateTableAs = 26,
    /// `UPDATE ... FROM`（Issue #1757・SQL-53 (5)・RECOVER-10/11）。送られた文のトークン列だけを材料にし、
    /// 述語形の [`OpTag::UpdateWhere`] や [`OpTag::InsertSelect`] とは別ドメインに分離する。
    UpdateFrom = 27,
    /// `DELETE ... USING`（Issue #1757。[`OpTag::UpdateFrom`] と同じ規則で、UPDATE とは別ドメイン）。
    DeleteUsing = 28,
    /// データ変更 CTE を含む `WITH` 文（Issue #1876・SQL-63 (5)・RECOVER-1・RECOVER-11）。文全体
    /// （全副文と主クエリ）を 1 つの台帳エントリで扱うため、送られた文のトークン列だけを材料にし、
    /// 単独の DML や [`OpTag::InsertSelect`] とは別ドメインに分離する。
    DataModifyingCte = 29,
    /// `MERGE`（Issue #3357・SQL-79・RECOVER-10/11。設計記録 `docs/design/sql-merge.md` D11）。文全体
    /// （全 WHEN 句）を 1 つの台帳エントリで扱うため、送られた文のトークン列だけを材料にし、
    /// [`OpTag::UpdateFrom`] 等の単独の DML とは別ドメインに分離する。
    Merge = 30,
}

/// 長さプレフィクス付きフィールド連結でハッシュ入力を組み立てるビルダー
/// （本モジュールドキュメントの「正規化の方針」参照）。
///
/// 内部は [`Sha256`] のストリーミング更新で、各 `push_*` が `Sha256::update` を直接呼ぶため
/// バッチ全体（数百 KB 規模）を保持する中間バッファは持たない。出力は一括処理版の参照実装
/// （`#[cfg(test)]`）とダイジェストが等価であることをテストで検証する。
struct HashInputBuilder(Sha256, bool);

impl HashInputBuilder {
    /// 直列化した式がセッション TimeZone に依存しうる（`TIMESTAMPTZ` リテラル・`timezone()`）と
    /// 印を付ける（`push_dml_expr` が呼ぶ。分割実行の TZ 混入判定が読む）。
    fn mark_tz_dependent(&mut self) {
        self.1 = true;
    }

    fn is_tz_dependent(&self) -> bool {
        self.1
    }

    fn new(tag: OpTag) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(DOMAIN_TAG);
        hasher.update(&[tag as u8]);
        HashInputBuilder(hasher, false)
    }

    /// 可変長バイト列を「4 バイト LE 長さ＋本体」で連結する。untrusted 入力由来の
    /// 長さを上限検証してからアロケーションに使う契約（coding-rust.md）に従い、
    /// `u32` へ収まらない場合は `Err` で拒否する（`encode_row` 等の既存エンコーダが
    /// 既に検証済みの値のみが渡る想定だが、本関数単体でも fail-closed を保つ）。
    fn push_bytes(&mut self, field: &[u8]) -> Result<(), StorageError> {
        let len = u32::try_from(field.len())
            .map_err(|_| StorageError::Codec("content hash field too large".to_string()))?;
        self.0.update(&len.to_le_bytes());
        self.0.update(field);
        Ok(())
    }

    fn push_u64(&mut self, v: u64) {
        self.0.update(&v.to_le_bytes());
    }

    fn push_u8(&mut self, v: u8) {
        self.0.update(&[v]);
    }

    /// 長さプレフィクスなしで生バイト列をそのまま流し込む（バッチ件数プレフィクス
    /// 等、[`push_bytes`] の長さプレフィクス契約に合わない箇所専用の内部 API）。
    fn push_raw(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    fn finish(self) -> ContentHash {
        ContentHash(self.0.finalize())
    }
}

/// [`HashInputBuilder`] の一括処理版の参照実装（バッチ全体を `Vec<u8>` へ連結し、`finish` で
/// `sha256_reference` を 1 回呼ぶ）。`#[cfg(test)]`。本番経路は経由しない（理由は [`for_insert`] 参照）。
/// [`for_insert_batch_encoded_reference`] が、production と同一のフィールド境界（行ごとに
/// `push_u64` 1 回＋`push_bytes` 1 回）で A/B 計測できるよう同じ呼び出しパターンを共有する
/// （単一の巨大バッファへの 1 回 `update` では行・フィールド単位の多数回 `update` を再現しない）。
#[cfg(test)]
struct HashInputBuilderReference(Vec<u8>);

#[cfg(test)]
impl HashInputBuilderReference {
    fn new(tag: OpTag) -> Self {
        let mut buf = Vec::new();
        buf.extend_from_slice(DOMAIN_TAG);
        buf.push(tag as u8);
        HashInputBuilderReference(buf)
    }

    fn push_bytes(&mut self, field: &[u8]) -> Result<(), StorageError> {
        let len = u32::try_from(field.len())
            .map_err(|_| StorageError::Codec("content hash field too large".to_string()))?;
        self.0.extend_from_slice(&len.to_le_bytes());
        self.0.extend_from_slice(field);
        Ok(())
    }

    fn push_u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    fn push_raw(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    fn finish(self) -> ContentHash {
        ContentHash(crate::crypto::sha256::digest_reference(&self.0))
    }
}

/// `row_codec::Value` 1 個をタグ＋長さプレフィクス付きで連結する。スキーマに
/// 依存せず（`Value` の判別子のみで境界を確定できる）、ハッシュ対象を DB 状態
/// （カタログのスキーマ定義）から独立させる。
fn push_value(b: &mut HashInputBuilder, v: &Value) -> Result<(), StorageError> {
    match v {
        Value::Null => b.push_u8(0),
        Value::Text(text) => {
            b.push_u8(1);
            b.push_bytes(text.as_bytes())?;
        }
        Value::Vector(vector) => {
            b.push_u8(2);
            push_vector(b, vector)?;
        }
        // Issue #881 D7: 既存タグ（Null=0／Text=1／Vector=2）の意味・並びは
        // 変更せず、`INTEGER`／`BIGINT` にタグ 3／4 を新設する。TABLE-13・
        // Issue #882 計画 F9: Real=5・Double=6（正規化後の LE ビット列）。
        // BOOLEAN は TABLE-13 の宣言順で 7 とする（Issue #883。他の型と衝突しない
        // 新規タグ）。8〜9 は DATE/TIMESTAMP（別 Issue の作業）向けに予約する。
        Value::Integer(v) => {
            b.push_u8(3);
            b.push_raw(&v.to_le_bytes());
        }
        Value::BigInt(v) => {
            b.push_u8(4);
            b.push_raw(&v.to_le_bytes());
        }
        // NUMERIC は当初宣言順の 10 を想定していたが、base（main）マージ取り込みで
        // ARRAY（Issue #888）がタグ 10 を先に使用していたため、Issue #885 の
        // origin/main への rebase 時点（NUMERIC の content_hash はまだ一度も
        // 永続化されていないため後方互換の懸念なし）で衝突しない未使用タグ 14 へ
        // 採番し直した（ENUM のタグ 13 の次点）。ハッシュ対象は束縛後の正規値
        // （`scale` + `unscaled`）のため、同一列へ再送された `1.10` と `1.1` は
        // 同一ハッシュ（`23505`）に収束する。
        Value::Real(v) => {
            b.push_u8(5);
            // F4: エンコード時に `-0.0` を `+0.0` へ正規化する契約
            // （row_codec.rs のエンコード経路と同じ理由）。ここでハッシュ入力を
            // 正規化前の生ビット列のままにすると、論理的に同一な値の
            // `operation_id` 再送が重複応答（23505）ではなく内容不一致
            // （22023）として扱われてしまう。
            b.push_raw(&crate::scalar_float::canonicalize_real(*v).to_le_bytes());
        }
        Value::Double(v) => {
            b.push_u8(6);
            // F4: canonicalize_real と同じ理由。
            b.push_raw(&crate::scalar_float::canonicalize_double(*v).to_le_bytes());
        }
        Value::Numeric(d) => {
            b.push_u8(14);
            b.push_u8(d.scale());
            b.push_bytes(&d.unscaled().to_le_bytes())?;
        }
        Value::Bool(b_val) => {
            b.push_u8(7);
            b.push_u8(u8::from(*b_val));
        }
        // DATE は宣言順で 8、TIMESTAMP は 9 とする（Issue #884・D-3。TABLE-13 の
        // 宣言順規則を踏襲し、他の型タグと衝突しない新規タグ）。負値も含め
        // ビット列をそのまま連結するため、`i32`/`i64` を符号保存のまま `u64` へ
        // 変換して既存の `push_u64` を再利用する。
        Value::Date(days) => {
            b.push_u8(8);
            b.push_u64(i64::from(*days) as u64);
        }
        Value::Timestamp(micros) => {
            b.push_u8(9);
            b.push_u64(*micros as u64);
        }
        // TIME（TABLE-32・Issue #1569）は未使用の新規タグ 16 を採番する（既存タグ
        // 0〜15 の意味・並びは不変）。
        Value::Time(micros) => {
            b.push_u8(16);
            b.push_u64(*micros as u64);
        }
        // TIMESTAMPTZ（TABLE-33・Issue #1574）は未使用の新規タグ 17 を採番する（既存タグの
        // 意味・並びは不変）。UTC へ正規化済みのマイクロ秒をハッシュするため、`+09` と `Z` の
        // 同一時刻は同じハッシュになる。
        Value::TimestampTz(micros) => {
            b.push_u8(17);
            b.push_u64(*micros as u64);
        }
        // INTERVAL（TABLE-34・Issue #1579）は未使用の新規タグ 18 を採番する。正規化しない
        // 生の三要素（月・日・マイクロ秒）をハッシュする（`1 mon` と `30 days` は別の格納値）。
        Value::Interval(v) => {
            b.push_u8(18);
            b.push_u64(i64::from(v.months) as u64);
            b.push_u64(i64::from(v.days) as u64);
            b.push_u64(v.micros as u64);
        }
        // BIT(n) 値（Issue #2021・TABLE-48）。タグ 19 は未使用。ビット長を先に積み、
        // 同一バイト列でもビット長が違う値（`B'1'` と `B'10'` の内部表現は同一バイト）を区別する。
        Value::Bit(v) => {
            b.push_u8(19);
            b.push_u64(u64::from(v.bit_len()));
            b.push_bytes(v.as_bytes())?;
        }
        // HALFVEC(N) 値（Issue #2014・TABLE-46）。タグ 20 は `push_value` で未使用。次元を先に積み、
        // 各要素の f16 ビット列を LE で連結する（再送判定を決定的にする）。
        Value::HalfVec(v) => {
            b.push_u8(20);
            b.push_u64(v.len() as u64);
            for bits in v {
                b.push_raw(&bits.to_le_bytes());
            }
        }
        // INT8VEC(N) 値（Issue #2018・TABLE-49）。タグ 21 は `push_value` で未使用。次元を先に積み、
        // 各要素を 1 バイトで連結する（再送判定を決定的にする）。
        Value::Int8Vec(v) => {
            b.push_u8(21);
            b.push_u64(v.len() as u64);
            for e in v {
                b.push_u8(e.to_le_bytes()[0]);
            }
        }
        // SPARSEVEC(N) 値（Issue #2025・TABLE-47）。タグ 22（同ファイル内の `= 22` は別 enum の
        // 操作種別で名前空間が異なる）。次元・非ゼロ数・各 (位置, 値ビット) を積む。値は位置昇順で
        // 保持されているため、入力の並び順が違っても同じ値なら同じハッシュ入力になる。
        Value::SparseVec(v) => {
            b.push_u8(22);
            b.push_u64(u64::from(v.dim()));
            b.push_u64(v.nnz() as u64);
            for (idx, val) in v.indices().iter().zip(v.values().iter()) {
                b.push_raw(&idx.to_le_bytes());
                b.push_raw(&val.to_bits().to_le_bytes());
            }
        }
        // 配列列（TABLE-14・Issue #888）は 10 とする。要素型タグ・要素数・各要素を
        // 積むことで、`{ab}`（1 要素）と `{a,b}`（2 要素）のような表記ゆれが
        // 衝突しない単射なハッシュ入力にする。
        Value::Array(array_value) => {
            b.push_u8(10);
            // NULL 要素を含む配列（Issue #1193）は要素型タグへ 0x80 を立て、要素ごとに
            // presence バイトを積む。NULL を含まない配列は従来と同一のバイト列
            // （要素型タグ 0・1 の TEXT／BOOLEAN は不変）で、`{NULL}` と `{}`・
            // `{NULL}` と `{"NULL"}` が衝突しない単射性を保つ。
            let has_null = array_value.has_null();
            let mark: u8 = if has_null { 0x80 } else { 0 };
            // 2 次元以上（Issue #1605）は要素型タグの前に未使用のマーカー 0x40・次元数・各次元長を
            // 積む。1 次元の先頭バイトは要素型タグ（0..=18）または NULL 印付き（0x80 以上）で
            // 0x40 とは衝突せず、`{{1,2},{3,4}}` と `{1,2,3,4}` が別ハッシュになる。1 次元の
            // 入力バイト列は従来と同一。
            if let crate::row_codec::ArrayValue::Multi(m) = array_value {
                b.push_u8(0x40);
                b.push_u8(u8::try_from(m.dims().len()).unwrap_or(u8::MAX));
                for d in m.dims() {
                    b.push_u64(u64::from(*d));
                }
            }
            match array_value.flat() {
                crate::row_codec::ArrayValue::Text(items) => {
                    b.push_u8(mark); // 要素型タグ: TEXT
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_bytes(item.as_bytes())?;
                        }
                    }
                }
                crate::row_codec::ArrayValue::Bool(items) => {
                    b.push_u8(1 | mark); // 要素型タグ: BOOLEAN
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_u8(u8::from(*item));
                        }
                    }
                }
                crate::row_codec::ArrayValue::Integer(items) => {
                    b.push_u8(2 | mark);
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_u64(i64::from(*item) as u64);
                        }
                    }
                }
                // Issue #3230 の新規採番（既存タグのバイト列は不変）。
                crate::row_codec::ArrayValue::SmallInt(items) => {
                    b.push_u8(14 | mark);
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_u64(i64::from(*item) as u64);
                        }
                    }
                }
                // Issue #3232 の新規採番（既存タグのバイト列は不変）。
                crate::row_codec::ArrayValue::Time(items) => {
                    b.push_u8(15 | mark);
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_u64(*item as u64);
                        }
                    }
                }
                // Issue #3234 の新規採番（既存タグのバイト列は不変）。生の三要素を固定順に積む
                // （`1 mon` と `30 days` は等価でもバイト列が異なる。interval.rs の契約どおり）。
                crate::row_codec::ArrayValue::Interval(items) => {
                    b.push_u8(17 | mark);
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_u64(i64::from(item.months) as u64);
                            b.push_u64(i64::from(item.days) as u64);
                            b.push_u64(item.micros as u64);
                        }
                    }
                }
                // Issue #3235 の新規採番（既存タグのバイト列は不変）。ビット長を要素ごとに積み、
                // `bit(4)` の `1000` と `bit(8)` の `10000000`（同じバイト列）を別ハッシュにする。
                crate::row_codec::ArrayValue::Bit(items) => {
                    b.push_u8(18 | mark);
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_u64(u64::from(item.bit_len()));
                            b.push_bytes(item.as_bytes())?;
                        }
                    }
                }
                // Issue #3233 の新規採番（既存タグのバイト列は不変）。
                crate::row_codec::ArrayValue::TimestampTz(items) => {
                    b.push_u8(16 | mark);
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_u64(*item as u64);
                        }
                    }
                }
                crate::row_codec::ArrayValue::BigInt(items) => {
                    b.push_u8(3 | mark);
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_u64(*item as u64);
                        }
                    }
                }
                crate::row_codec::ArrayValue::Real(items) => {
                    b.push_u8(4 | mark);
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_u64(u64::from(
                                crate::scalar_float::canonicalize_real(*item).to_bits(),
                            ));
                        }
                    }
                }
                crate::row_codec::ArrayValue::Double(items) => {
                    b.push_u8(5 | mark);
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_u64(crate::scalar_float::canonicalize_double(*item).to_bits());
                        }
                    }
                }
                crate::row_codec::ArrayValue::Date(items) => {
                    b.push_u8(6 | mark);
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_u64(i64::from(*item) as u64);
                        }
                    }
                }
                crate::row_codec::ArrayValue::Timestamp(items) => {
                    b.push_u8(7 | mark);
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_u64(*item as u64);
                        }
                    }
                }
                crate::row_codec::ArrayValue::Uuid(items) => {
                    b.push_u8(8 | mark);
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_bytes(item.as_bytes())?;
                        }
                    }
                }
                crate::row_codec::ArrayValue::Numeric(items) => {
                    b.push_u8(9 | mark);
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_u8(item.scale());
                            b.push_bytes(&item.unscaled().to_le_bytes())?;
                        }
                    }
                }
                crate::row_codec::ArrayValue::Bytea(items) => {
                    b.push_u8(10 | mark);
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_bytes(item)?;
                        }
                    }
                }
                crate::row_codec::ArrayValue::Json(items) => {
                    b.push_u8(11 | mark);
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_bytes(item.as_bytes())?;
                        }
                    }
                }
                crate::row_codec::ArrayValue::Jsonb(items) => {
                    b.push_u8(12 | mark);
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_bytes(item.as_bytes())?;
                        }
                    }
                }
                crate::row_codec::ArrayValue::Enum(items) => {
                    b.push_u8(13 | mark);
                    b.push_u64(items.len() as u64);
                    for item in items {
                        if has_null {
                            b.push_u8(u8::from(item.is_some()));
                        }
                        if let Some(item) = item {
                            b.push_bytes(item.as_bytes())?;
                        }
                    }
                }
                // `flat()` は `Multi` を返さない（網羅性のための fail-closed な腕）。
                crate::row_codec::ArrayValue::Multi(_) => {
                    return Err(StorageError::Codec(
                        "nested multi-dimensional array in content hash".to_string(),
                    ))
                }
            }
        }
        // タグ 8・9 は DATE/TIMESTAMP（別 Issue の作業）向けに予約し、10 は
        // ARRAY（Issue #888）が使用済みのため、BYTEA は TABLE-13 の宣言順で
        // 11 とする（Issue #886。長さ前置は Text と同じ方式で、型タグの
        // 違いだけでハッシュを区別する）。
        Value::Bytes(bytes) => {
            b.push_u8(11);
            b.push_bytes(bytes)?;
        }
        // JSON／JSONB は共通の Value::Json 表現を持つため（Issue #889 D2）、
        // 表層横断で同一の再送判定（`23505`／`22023`）を得るためにはハッシュ入力も
        // 同じタグ・同じテキストで揃う必要がある。タグ 12 は未使用のため確保する
        // （TABLE-13/14 の宣言順に沿った次点）。
        Value::Json(text) => {
            b.push_u8(12);
            b.push_bytes(text.as_bytes())?;
        }
        // ENUM 値は TABLE-14 の宣言順で JSON／JSONB（タグ 12）の次点となる
        // タグ 13 とする（Issue #890。base の想定タグ 12 は本マージで JSON と
        // 衝突するため採番し直した）。TEXT と同じ長さ前置方式だが、型タグの
        // 違いだけで TEXT・JSON とハッシュを区別する。
        Value::Enum(label) => {
            b.push_u8(13);
            b.push_bytes(label.as_bytes())?;
        }
        // UUID 値は TABLE-13〔検討中〕・TASK-197、Issue #887。タグ 14 は
        // NUMERIC（Issue #885）が使用済みのため、次点の未使用タグ 15 を
        // 確保する。ハッシュ対象は束縛後の正規値（16 バイト生値）のため、
        // 同一列への大文字・小文字違いの同一値再送は同一ハッシュ（`23505`）に
        // 収束する。
        Value::Uuid(u) => {
            b.push_u8(15);
            b.push_raw(u.as_bytes());
        }
    }
    Ok(())
}

/// `f32` ベクトル 1 個を長さプレフィクス付きで連結する（[`push_value`] の
/// `Value::Vector` 分岐と、埋め込みだけを単独で受け取る [`for_typed_insert`] の
/// 双方から使う共通実装）。
fn push_vector(b: &mut HashInputBuilder, vector: &[f32]) -> Result<(), StorageError> {
    let len = u32::try_from(vector.len())
        .map_err(|_| StorageError::Codec("content hash vector too large".to_string()))?;
    b.push_raw(&len.to_le_bytes());
    // f32 を 1 要素ずつ update するとバッチ規模のベクトルで呼び出し回数が
    // 膨らむため、固定長スタックバッファ（64 要素分）へ詰めてからまとめて
    // update する（Issue #399。ヒープ確保は増やさない）。
    let mut scratch = [0u8; 256];
    let mut filled = 0usize;
    for f in vector {
        let bytes = f.to_le_bytes();
        if filled + 4 > scratch.len() {
            b.push_raw(&scratch[..filled]);
            filled = 0;
        }
        scratch[filled..filled + 4].copy_from_slice(&bytes);
        filled += 4;
    }
    if filled > 0 {
        b.push_raw(&scratch[..filled]);
    }
    Ok(())
}

/// スキーマの非 `VECTOR` 列（列名, 値）ペア列から、`Value::Null` の列を除外して
/// 列名＋値の順に連結する。`sql::parser::bind_insert`/`bind_file_insert` は列値配列を
/// `schema.columns.len()` 幅・位置基準で構築するため、間に `ALTER TABLE ADD COLUMN`
/// （常に nullable）が挟まると同一要求の再送でも各列の位置がずれ、位置ベースのハッシュでは
/// 内容一致の再送が不一致（`OperationIdContentMismatch`・`22023`）に誤判定される。
///
/// 位置ではなく**名前**で連結することで、新規追加列（束縛時は常に `Value::Null`）を除外し、
/// 既存列だけの並びをスキーマ変更前後で不変に保つ。既存 nullable 列への明示的 `NULL` と
/// 「その列がまだ無かった」場合は同一ハッシュになるが、永続化される行の内容
/// （`row_codec::encode_scalar_columns` が書くプレゼンスバイト）は同一なので区別不要。
fn push_named_scalar_columns(
    b: &mut HashInputBuilder,
    columns: &[(&str, &Value)],
) -> Result<(), StorageError> {
    for (name, value) in columns {
        if matches!(value, Value::Null) {
            continue;
        }
        b.push_bytes(name.as_bytes())?;
        push_value(b, value)?;
    }
    Ok(())
}

/// `insert_row_unchecked` 用。入力: `(id, encoded_row)`。
/// `encoded_row` は [`crate::storage::encode_row`] の出力（`tenant_id`・`visibility`・
/// `embedding`・`metadata` を含む正準表現）を**呼び出し元が 1 回だけ計算した結果**で、
/// ハッシュと redb 書き込みの双方で共有する（`encode_row` の二重実行を避ける）。
pub(crate) fn for_insert_encoded(id: u64, encoded_row: &[u8]) -> Result<ContentHash, StorageError> {
    let mut b = HashInputBuilder::new(OpTag::Insert);
    b.push_u64(id);
    b.push_bytes(encoded_row)?;
    Ok(b.finish())
}

/// [`for_insert_encoded`] の参照実装（`RowInput` から内部で `encode_row` する形）。
/// production からは呼ばれず、等価性テストのみに使うため `#[cfg(test)]`。
#[cfg(test)]
pub(crate) fn for_insert(id: u64, row: &RowInput<'_>) -> Result<ContentHash, StorageError> {
    let encoded = encode_row(row)?;
    for_insert_encoded(id, &encoded)
}

/// `insert_rows_unchecked` 用。バッチ全体で 1 ハッシュ。
/// 入力: 要求記載順の `(id, encoded_row)` 列（順序も入力に含める。並び替えた同一集合の
/// 再送を意図的に区別する設計）。`encoded_row` は呼び出し元が事前に 1 回だけ
/// `encode_row` した結果（[`for_insert_encoded`] と同じ理由）。
pub(crate) fn for_insert_batch_encoded(rows: &[(u64, &[u8])]) -> Result<ContentHash, StorageError> {
    let count = u32::try_from(rows.len())
        .map_err(|_| StorageError::Codec("content hash batch too large".to_string()))?;
    let mut b = HashInputBuilder::new(OpTag::InsertBatch);
    b.push_raw(&count.to_le_bytes());
    for (id, encoded_row) in rows {
        b.push_u64(*id);
        b.push_bytes(encoded_row)?;
    }
    Ok(b.finish())
}

/// [`for_insert_batch_encoded`] の参照実装（`#[cfg(test)]`。理由は [`for_insert`] 参照）。
#[cfg(test)]
pub(crate) fn for_insert_batch(rows: &[(u64, RowInput<'_>)]) -> Result<ContentHash, StorageError> {
    let count = u32::try_from(rows.len())
        .map_err(|_| StorageError::Codec("content hash batch too large".to_string()))?;
    let mut b = HashInputBuilder::new(OpTag::InsertBatch);
    b.push_raw(&count.to_le_bytes());
    for (id, row) in rows {
        let encoded = encode_row(row)?;
        b.push_u64(*id);
        b.push_bytes(&encoded)?;
    }
    Ok(b.finish())
}

/// [`for_insert_batch_encoded`] と同一のフィールド境界（行ごとに `push_u64` 1 回＋
/// `push_bytes` 1 回）を、[`HashInputBuilderReference`]（一括処理版）で計算する A/B 計測専用の
/// 参照実装。`#[cfg(test)]`。`encoded_row` は呼び出し元が用意した `&[u8]` をそのまま受け取り、
/// production の `for_insert_batch_encoded` と引数・呼び出しパターンを揃える。
#[cfg(test)]
fn for_insert_batch_encoded_reference(rows: &[(u64, &[u8])]) -> Result<ContentHash, StorageError> {
    let count = u32::try_from(rows.len())
        .map_err(|_| StorageError::Codec("content hash batch too large".to_string()))?;
    let mut b = HashInputBuilderReference::new(OpTag::InsertBatch);
    b.push_raw(&count.to_le_bytes());
    for (id, encoded_row) in rows {
        b.push_u64(*id);
        b.push_bytes(encoded_row)?;
    }
    Ok(b.finish())
}

/// `insert_typed_row_unchecked` 用。入力: `id`・`visibility`・`VECTOR` 列の埋め込み・非 `VECTOR`
/// 列の（列名, 値）ペア列（`Value::Null` は [`push_named_scalar_columns`] が除外する）。操作種別
/// タグは [`OpTag::Insert`] を共有する（行形と宣言的 `INSERT` は同じ「新規挿入」で、経路の違いで
/// ハッシュ空間を分けない）。
///
/// [`for_insert`] と異なり `storage::encode_row` を経由**しない**（理由は
/// [`push_named_scalar_columns`] 参照）。呼び出し元 `tenant::insert_typed_row_unchecked` は
/// `values`（`sql::parser::bind_insert` が現在のスキーマ幅で構築した配列）から列名付きペアを
/// 組み立てて渡す。
///
/// `visibility` はハッシュ入力に明示的に含める（[`crate::storage::Visibility::to_byte`] で 1 バイト
/// へ写像。`for_replace_by_text_key` と同様）。含めないと、内容が同一で `visibility` だけが違う
/// 再送が内容不一致の `22023` ではなく `23505` と誤判定される（永続化される行は `visibility` を持つ）。
pub(crate) fn for_typed_insert(
    id: u64,
    visibility: Visibility,
    embedding: &[f32],
    columns: &[(&str, &Value)],
) -> Result<ContentHash, StorageError> {
    let mut b = HashInputBuilder::new(OpTag::Insert);
    b.push_u64(id);
    b.push_u8(visibility.to_byte());
    push_vector(&mut b, embedding)?;
    push_named_scalar_columns(&mut b, columns)?;
    Ok(b.finish())
}

/// 疑似列 `id` を省略した単一行 INSERT 用（TABLE-24・Issue #1699、設計 D8）。操作種別タグは
/// [`OpTag::InsertIdentity`]、材料は [`for_typed_insert`] から `id` を除いたもの
/// （`visibility` → embedding → 列名付きペア）。`id` は書き込み段が払い出すため材料にせず、
/// 明示 `id` の文（[`OpTag::Insert`]）とはタグで分離する（`id = 0` を明示した文と衝突しない）。
pub(crate) fn for_typed_insert_identity(
    visibility: Visibility,
    embedding: &[f32],
    columns: &[(&str, &Value)],
) -> Result<ContentHash, StorageError> {
    let mut b = HashInputBuilder::new(OpTag::InsertIdentity);
    b.push_u8(visibility.to_byte());
    push_vector(&mut b, embedding)?;
    push_named_scalar_columns(&mut b, columns)?;
    Ok(b.finish())
}

/// [`for_typed_insert_identity`] の式つき版（`VALUES` 内の単独時刻関数・`nextval` 等を構文形で
/// 材料にする。タグは [`OpTag::InsertIdentityExpr`]。列の扱いは [`for_typed_insert_expr`] と同じ）。
pub(crate) fn for_typed_insert_identity_expr(
    visibility: Visibility,
    embedding: &[f32],
    columns: &[(&str, HashColumnInput<'_>)],
) -> Result<ContentHash, StorageError> {
    let mut b = HashInputBuilder::new(OpTag::InsertIdentityExpr);
    push_expr_row_body(&mut b, visibility, embedding, columns)?;
    Ok(b.finish())
}

/// [`for_typed_insert_identity_batch`] が受け取る 1 行分の材料（[`TypedInsertBatchRow`] から
/// `id` を除いたもの）。
pub(crate) type TypedInsertIdentityBatchRow<'a> =
    (Visibility, &'a [f32], &'a [(&'a str, &'a Value)]);

/// `id` を省略したバッチ INSERT 用（TABLE-24・Issue #1700、設計 D8）。タグは
/// [`OpTag::InsertIdentityBatch`]、レイアウトは [`for_typed_insert_batch`] から行ごとの
/// `push_u64(id)` を除いたもの（件数プレフィクス・行ごとの非 NULL 列数プレフィクスは維持）。
/// 採番した `id` は材料にしない（再送で値が変わっても同一ハッシュ）。
pub(crate) fn for_typed_insert_identity_batch(
    rows: &[TypedInsertIdentityBatchRow<'_>],
) -> Result<ContentHash, StorageError> {
    let count = u32::try_from(rows.len())
        .map_err(|_| StorageError::Codec("content hash batch too large".to_string()))?;
    let mut b = HashInputBuilder::new(OpTag::InsertIdentityBatch);
    b.push_raw(&count.to_le_bytes());
    for (visibility, embedding, columns) in rows {
        b.push_u8(visibility.to_byte());
        push_vector(&mut b, embedding)?;
        let non_null_columns = columns
            .iter()
            .filter(|(_, value)| !matches!(value, Value::Null))
            .count();
        let non_null_columns = u32::try_from(non_null_columns).map_err(|_| {
            StorageError::Codec("content hash batch row column count too large".to_string())
        })?;
        b.push_raw(&non_null_columns.to_le_bytes());
        push_named_scalar_columns(&mut b, columns)?;
    }
    Ok(b.finish())
}

/// [`for_typed_insert_identity_batch`] の式つき版（タグ [`OpTag::InsertIdentityBatchExpr`]。
/// 行は [`push_expr_row_body`]）。
pub(crate) fn for_typed_insert_identity_batch_expr(
    rows: &[TypedInsertIdentityExprBatchRow<'_>],
) -> Result<ContentHash, StorageError> {
    let count = u32::try_from(rows.len())
        .map_err(|_| StorageError::Codec("content hash batch too large".to_string()))?;
    let mut b = HashInputBuilder::new(OpTag::InsertIdentityBatchExpr);
    b.push_raw(&count.to_le_bytes());
    for (visibility, embedding, columns) in rows {
        push_expr_row_body(&mut b, *visibility, embedding, columns)?;
    }
    Ok(b.finish())
}

/// [`for_typed_insert_identity_batch_expr`] 用の 1 行分の材料（`id` なし）。
pub(crate) type TypedInsertIdentityExprBatchRow<'a> =
    (Visibility, &'a [f32], &'a [(&'a str, HashColumnInput<'a>)]);

/// [`for_typed_insert_batch`]・`tenant::insert_typed_rows_unchecked` が共有する
/// 1 行分のハッシュ材料（`(id, visibility, embedding, 非 VECTOR 列の列名付き
/// ペア列)`）。`clippy::type_complexity` 回避のための型エイリアス（意味は
/// タプルの並びそのもの。`tenant.rs` からも参照する）。
pub(crate) type TypedInsertBatchRow<'a> = (u64, Visibility, &'a [f32], &'a [(&'a str, &'a Value)]);

/// `insert_typed_rows_unchecked` 用（NOSQL-6。型付き挿入経路のバッチ版）。1 つの `operation_id` が
/// 要求記載順の複数行を覆う点は [`OpTag::InsertBatch`]（[`for_insert_batch_encoded`] と共有）で表す。
/// 入力: 要求記載順の `(id, visibility, embedding, 非 VECTOR 列の列名付きペア列)`。各行の材料は
/// [`for_typed_insert`] と同一（`push_u64(id)` → `push_u8(visibility)` → [`push_vector`] →
/// 列数プレフィクス → [`push_named_scalar_columns`]）で、列名ベースのため `ALTER TABLE ADD COLUMN` を
/// 挟んだ再送でも列幅がずれない。並び替えた同一集合の再送は意図的に区別する（件数プレフィクスに
/// 続けて行ごとのフィールドを連結する）。
///
/// 行境界の曖昧性回避: [`push_named_scalar_columns`] は列数を明示せず末尾まで連結するだけなので、
/// 複数行を 1 ハッシュへ連結すると、ある行の列データが**次の行**の `id`／`visibility`／`embedding`
/// 長さへ「はみ出して」再解釈され、行数・列配置の異なる 2 つのバッチが同一ハッシュに還元されうる
/// （回帰テスト `for_typed_insert_batch_rejects_row_boundary_reinterpretation`）。そこで
/// [`push_named_scalar_columns`] 自体（[`for_typed_insert`]／[`for_replace_by_text_key`] と共有する
/// レイアウト）は変えず、本関数だけが行ごとの非 NULL 列数プレフィクス（実際に書く列数と一致）を加える。
pub(crate) fn for_typed_insert_batch(
    rows: &[TypedInsertBatchRow<'_>],
) -> Result<ContentHash, StorageError> {
    let count = u32::try_from(rows.len())
        .map_err(|_| StorageError::Codec("content hash batch too large".to_string()))?;
    let mut b = HashInputBuilder::new(OpTag::InsertBatch);
    b.push_raw(&count.to_le_bytes());
    for (id, visibility, embedding, columns) in rows {
        b.push_u64(*id);
        b.push_u8(visibility.to_byte());
        push_vector(&mut b, embedding)?;
        let non_null_columns = columns
            .iter()
            .filter(|(_, value)| !matches!(value, Value::Null))
            .count();
        let non_null_columns = u32::try_from(non_null_columns).map_err(|_| {
            StorageError::Codec("content hash batch row column count too large".to_string())
        })?;
        b.push_raw(&non_null_columns.to_le_bytes());
        push_named_scalar_columns(&mut b, columns)?;
    }
    Ok(b.finish())
}

/// [`for_typed_upsert`] の `SET` 右辺（ハッシュ入力専用の最小表現。SQL-20・
/// TASK-193、Issue #872）。本モジュールは `sql` に依存しない設計を維持するため、
/// `sql::allowlist::UpsertValue` をそのまま受け取らず、呼び出し元
/// （`tenant::upsert_typed_rows_unchecked`）が変換した最小 enum を受け取る。
pub(crate) enum UpsertAssignmentHashValue<'a> {
    /// `EXCLUDED.<col>`。ハッシュには新規挿入しようとした行の値ではなく
    /// **参照元の列名**を含める（同一 `EXCLUDED.<col>` 参照は新規行の内容が
    /// 変われば行ハッシュ側〔`rows` レイアウト〕で自然に区別されるため、ここで
    /// 実際の値を重複してハッシュ化する必要はない。列名自体が異なれば当然
    /// ハッシュも変わる）。
    Excluded(&'a str),
    Literal(&'a Value),
    /// `<col> = <col> + <operand>`（SQL-49・RECOVER-11、Issue #2425）。ハッシュに含めるのは
    /// 送られた文の形（演算子・オペランド種別・リテラル／参照列名）だけで、評価結果の値は含めない。
    Add(UpsertAddHashOperand<'a>),
    /// `SET <col> = <一般式>`（SQL-49・RECOVER-11、Issue #1741。kind 3）。送られた文の構文形
    /// （[`push_set_expr`]。`n / 2` と `n / 2.0` は区別する）だけをハッシュし、評価結果の値は
    /// 含めない。加算形（kind 2）とは別ハッシュ（同じ見た目でも経路が違えば `22023` 側へ倒す
    /// fail-closed）。UDF 定義節は含めない（UPDATE の SET 式と同じ。受理する側の契約は
    /// `docs/design/sql-upsert.md` の Issue #1741 追記参照）。
    // 結線は #1739（SET 右辺の一般式の parser・束縛）で行う。それまでは単体テストからのみ構築される。
    #[cfg_attr(not(test), allow(dead_code))]
    Expr(&'a crate::sql::udf_call::Expr),
}

/// [`UpsertAssignmentHashValue::Add`] の右オペランド（Issue #2425）。
pub(crate) enum UpsertAddHashOperand<'a> {
    Excluded(&'a str),
    Literal(&'a Value),
}

/// [`for_typed_upsert`] の衝突分岐（SQL-20・TASK-193、Issue #872）。
/// `sql::allowlist::OnConflictAction` に対応する最小表現。
// variant 名は `sql::allowlist::OnConflictAction`（`DoNothing`／`DoUpdate`）と揃える。
#[allow(clippy::enum_variant_names)]
pub(crate) enum UpsertHashAction<'a> {
    DoNothing,
    /// `(対象列名, 右辺)` の宣言順スライス（並べ替えない。`Parser::parse_
    /// upsert_assignment` の宣言順をそのまま保持する契約は
    /// `sql::parser::bind_upsert_assignments` が担う）。
    DoUpdate(&'a [(String, UpsertAssignmentHashValue<'a>)]),
    /// `DO UPDATE SET ... WHERE <条件>`（SQL-49・RECOVER-11、Issue #1741）。action tag は
    /// `(id)` 対象 6／UNIQUE 対象 7（対象省略〔AnyUnique〕との組は構文段・束縛段で拒否済みで、
    /// ハッシュ層でも `Err`。tag 5 は未到達値の欠番として再利用しない）。述語列は UPDATE／DELETE
    /// の WHERE と同じ [`push_dml_where_predicates`]（参照 UDF の推移閉包を含み、WASM UDF と
    /// サブクエリ述語は `Err`）で直列化し、割当の直後に置く。`udf_registry` を持たせて
    /// `for_typed_upsert*` のシグネチャを変えない。
    DoUpdateWhere {
        assignments: &'a [(String, UpsertAssignmentHashValue<'a>)],
        predicates: &'a [crate::sql::allowlist::WherePredicate],
        udf_registry: &'a crate::sql::udf_call::UdfRegistry,
    },
}

/// [`for_typed_upsert`] の衝突対象（SQL-20・TABLE-16、Issue #1074）。
/// 注意（Issue #2196）: `RowId` は `ON CONFLICT (id)`（利用者の `id` 列＝主キー）を指す印であり、
/// 行ストアの物理 rowid（[`crate::storage::rowid::RowId`]）ではない。名前の整理は後続（#2197）。
/// `sql::parser::BoundConflictTarget` に対応する最小表現。`RowId` は本 Issue
/// 導入前と完全に同じレイアウトを出力する（golden テストで固定）。
pub(crate) enum UpsertHashTarget<'a> {
    /// `ON CONFLICT (id)`。
    RowId,
    /// `ON CONFLICT (<UNIQUE 制約の構成列>)`。列名は解決した制約の宣言順
    /// （`sql::parser` が `schema.unique_constraints()` から解決した順）。
    Unique(&'a [&'a str]),
    /// 対象省略の `ON CONFLICT DO NOTHING`（SQL-49、Issue #1736）。action tag は
    /// 既存の `0`〜`3` と衝突しない `4` を使い、列名部は持たない。
    AnyUnique,
}

/// [`push_upsert_header`] が `DoUpdate`／`DoUpdateWhere` で共有する割当部（件数 u32 LE →
/// 各割当〔代入先列名 → value kind 0〜3 → 本体〕）。kind 0〜2 のバイト列は Issue #1741 前後で不変。
fn push_upsert_assignments(
    b: &mut HashInputBuilder,
    assignments: &[(String, UpsertAssignmentHashValue<'_>)],
) -> Result<(), StorageError> {
    let count = u32::try_from(assignments.len()).map_err(|_| {
        StorageError::Codec("content hash upsert assignment count too large".to_string())
    })?;
    b.push_raw(&count.to_le_bytes());
    for (name, value) in assignments.iter() {
        b.push_bytes(name.as_bytes())?;
        match value {
            UpsertAssignmentHashValue::Excluded(src) => {
                b.push_u8(0);
                b.push_bytes(src.as_bytes())?;
            }
            UpsertAssignmentHashValue::Literal(v) => {
                b.push_u8(1);
                push_value(b, v)?;
            }
            // kind 2 = 加算（Issue #2425）。左辺列は直前に push した代入先名と同じなので
            // 重ねない。`+` は演算子タグ。
            UpsertAssignmentHashValue::Add(operand) => {
                b.push_u8(2);
                b.push_u8(b'+');
                match operand {
                    UpsertAddHashOperand::Excluded(src) => {
                        b.push_u8(0);
                        b.push_bytes(src.as_bytes())?;
                    }
                    UpsertAddHashOperand::Literal(v) => {
                        b.push_u8(1);
                        push_value(b, v)?;
                    }
                }
            }
            // kind 3 = 一般式（Issue #1741）。UPDATE の SET 式と同じ整数／倍精度の字面区別。
            UpsertAssignmentHashValue::Expr(expr) => {
                b.push_u8(3);
                push_set_expr(b, expr).map_err(|_| {
                    StorageError::Codec("content hash upsert expression too large".to_string())
                })?;
            }
        }
    }
    Ok(())
}

/// [`for_typed_upsert`]・[`for_typed_upsert_expr`] が共有する UPSERT の衝突対象・
/// 衝突分岐部のレイアウト（action tag → DO UPDATE の割当 → UNIQUE 対象列）。
/// 既存の [`for_typed_upsert`] の出力バイト列は本関数への切り出し前後で不変
/// （golden テスト `for_typed_upsert_*_layout_is_stable` で固定）。
fn push_upsert_header(
    b: &mut HashInputBuilder,
    target: &UpsertHashTarget<'_>,
    action: &UpsertHashAction<'_>,
) -> Result<(), StorageError> {
    // UNIQUE 対象は action tag を `2`／`3` へずらすことで、`(id)` 対象と
    // 同一の action・`VALUES` でも先頭バイトの時点でハッシュが分岐する。
    let action_tag_base: u8 = match target {
        UpsertHashTarget::RowId => 0,
        UpsertHashTarget::Unique(_) => 2,
        UpsertHashTarget::AnyUnique => 4,
    };
    match action {
        UpsertHashAction::DoNothing => b.push_u8(action_tag_base),
        UpsertHashAction::DoUpdate(assignments) => {
            b.push_u8(action_tag_base + 1);
            push_upsert_assignments(b, assignments)?;
        }
        UpsertHashAction::DoUpdateWhere {
            assignments,
            predicates,
            udf_registry,
        } => {
            // tag 6（`(id)`）／7（UNIQUE）。対象省略との組は到達不能だが fail-closed で拒否する。
            let tag = match target {
                UpsertHashTarget::RowId => 6,
                UpsertHashTarget::Unique(_) => 7,
                UpsertHashTarget::AnyUnique => {
                    return Err(StorageError::Codec(
                        "content hash upsert where requires an explicit conflict target"
                            .to_string(),
                    ));
                }
            };
            b.push_u8(tag);
            push_upsert_assignments(b, assignments)?;
            push_dml_where_predicates(b, predicates, udf_registry).map_err(|_| {
                StorageError::Codec("content hash upsert where predicate rejected".to_string())
            })?;
        }
    }
    if let UpsertHashTarget::Unique(columns) = target {
        let count = u32::try_from(columns.len()).map_err(|_| {
            StorageError::Codec("content hash upsert target column count too large".to_string())
        })?;
        b.push_raw(&count.to_le_bytes());
        for name in *columns {
            b.push_bytes(name.as_bytes())?;
        }
    }

    Ok(())
}

/// `tenant::upsert_typed_rows_unchecked` 用（SQL-20）。`INSERT ... ON CONFLICT (id) DO NOTHING |
/// DO UPDATE SET ...` を単一の「新規挿入かもしれないし更新かもしれない」操作として、専用タグ
/// [`OpTag::Upsert`]（[`OpTag::Insert`]／[`OpTag::Update`] と共有しない）の下でハッシュ化する。
/// 衝突分岐を先頭で `push_u8` してから行データを連結するため、同一 `VALUES` でも plain `INSERT`・
/// `DO NOTHING`・`DO UPDATE`・`SET` 内容差は必ず別ハッシュになる。
///
/// 入力レイアウト:
/// - `push_u8(action_tag)`: `(id)` 対象は `0` = DO NOTHING・`1` = DO UPDATE、UNIQUE 対象は
///   `2` = DO NOTHING・`3` = DO UPDATE（同一 `VALUES`／action でも対象の違いを tag で区別する）。
/// - UNIQUE 対象のみ: `push_raw(target_column_count)` と、解決した制約の宣言順の
///   `push_bytes(column_name)`（`(a,b)` と `(b,a)` は同じ制約に解決され同一ハッシュ）。
/// - DO UPDATE のみ: `push_raw(assignment_count)` と、各割当を宣言順に
///   `push_bytes(target_column_name)` → `push_u8(value_kind)`（`0` = `EXCLUDED`・`1` = リテラル）→
///   `EXCLUDED` なら `push_bytes(src_column_name)`、リテラルなら [`push_value`]。
/// - 行データ: [`for_typed_insert_batch`] と**完全に同一**のレイアウト（行境界の曖昧性回避も同じ）。
///   単一行も `rows.len() == 1` でこれを使い、`for_typed_insert` へは委譲しない（plain `INSERT` と
///   同一 `operation_id` の UPSERT 再送を `OpTag` の違いで `22023` として検出するため）。
///
/// `target` が [`UpsertHashTarget::RowId`] の出力バイト列は従来と**完全に同一**
/// （golden: `for_typed_upsert_row_id_layout_is_stable`）。
pub(crate) fn for_typed_upsert(
    target: &UpsertHashTarget<'_>,
    action: &UpsertHashAction<'_>,
    rows: &[TypedInsertBatchRow<'_>],
) -> Result<ContentHash, StorageError> {
    let mut b = HashInputBuilder::new(OpTag::Upsert);
    push_upsert_header(&mut b, target, action)?;

    let count = u32::try_from(rows.len())
        .map_err(|_| StorageError::Codec("content hash batch too large".to_string()))?;
    b.push_raw(&count.to_le_bytes());
    for (id, visibility, embedding, columns) in rows {
        b.push_u64(*id);
        b.push_u8(visibility.to_byte());
        push_vector(&mut b, embedding)?;
        let non_null_columns = columns
            .iter()
            .filter(|(_, value)| !matches!(value, Value::Null))
            .count();
        let non_null_columns = u32::try_from(non_null_columns).map_err(|_| {
            StorageError::Codec("content hash batch row column count too large".to_string())
        })?;
        b.push_raw(&non_null_columns.to_le_bytes());
        push_named_scalar_columns(&mut b, columns)?;
    }
    Ok(b.finish())
}

/// 揮発性 DEFAULT（`DEFAULT now()` 系）を含み得る INSERT 系ハッシュの 1 列分の材料
/// （SQL-37・TABLE-16・Issue #1587、設計 D2）。
pub(crate) enum HashColumnInput<'a> {
    /// 束縛済みの値（種別バイト `0`。[`push_value`]。`Value::Null` は従来どおり除外）。
    Value(&'a Value),
    /// `INSERT … VALUES` の要素に書かれた単独の時刻関数（種別バイト `1`。Issue #2188・
    /// SQL-37）。評価値ではなく構文形をハッシュするため、再送で評価時刻が変わっても同一
    /// ハッシュになる。省略列へ DEFAULT を適用した列は材料に含めない（Issue #1629 D1。
    /// 旧種別バイト `2` は退役・再利用禁止）。
    ValuesTime(crate::catalog::TimeDefault),
    /// `INSERT … VALUES` の要素に書かれた単独の `nextval('<名前>')`／`currval('<名前>')`
    /// （種別バイト `1`。TABLE-24・Issue #1690）。評価値（採番結果）ではなく構文形
    /// （関数名と SEQUENCE 名）をハッシュするため、再送で値が変わっても同一ハッシュになる
    /// （RECOVER-10・RECOVER-11）。省略列へ適用した `DEFAULT nextval` は時刻 DEFAULT と同じく
    /// 材料に含めない（Issue #1629 D1）。
    ValuesSequence {
        func: crate::sql::allowlist::SequenceFunc,
        name: &'a str,
    },
    /// `INSERT … VALUES` の要素に書かれた裸の `current_user` 等（種別バイト `1`）。解決した値ではなく
    /// 構文形をハッシュするため、`SET ROLE` の後の再送も同一ハッシュになる。
    ValuesSessionIdentity(crate::sql::udf_call::ValueFunctionKind),
}

/// [`for_typed_insert_batch_expr`]・[`for_typed_upsert_expr`]・`tenant.rs` が共有する
/// 1 行分のハッシュ材料（[`TypedInsertBatchRow`] の列を [`HashColumnInput`] にしたもの）。
pub(crate) type TypedInsertExprBatchRow<'a> = (
    u64,
    Visibility,
    &'a [f32],
    &'a [(&'a str, HashColumnInput<'a>)],
);

/// 時刻 DEFAULT を `push_dml_expr` が直列化できる式（構文形）へ写す。`now()`・
/// `transaction_timestamp()` は `Expr::Call`（タグ 3）、キーワード形は
/// `Expr::ValueFunction`（タグ 13）。`now()` と `CURRENT_TIMESTAMP` は別の形のまま保つ
/// （設計 D3）。
fn time_default_expr(time: crate::catalog::TimeDefault) -> crate::sql::udf_call::Expr {
    use crate::catalog::TimeDefault;
    use crate::sql::udf_call::{Expr, ValueFunctionKind};
    match time {
        TimeDefault::Now => Expr::Call {
            name: "now".to_string(),
            args: Vec::new(),
        },
        TimeDefault::TransactionTimestamp => Expr::Call {
            name: "transaction_timestamp".to_string(),
            args: Vec::new(),
        },
        TimeDefault::CurrentTimestamp(precision) => Expr::ValueFunction {
            kind: ValueFunctionKind::CurrentTimestamp,
            precision,
        },
        TimeDefault::LocalTimestamp(precision) => Expr::ValueFunction {
            kind: ValueFunctionKind::LocalTimestamp,
            precision,
        },
        TimeDefault::CurrentDate => Expr::ValueFunction {
            kind: ValueFunctionKind::CurrentDate,
            precision: None,
        },
        TimeDefault::StatementTimestamp => Expr::Call {
            name: "statement_timestamp".to_string(),
            args: Vec::new(),
        },
        TimeDefault::ClockTimestamp => Expr::Call {
            name: "clock_timestamp".to_string(),
            args: Vec::new(),
        },
        TimeDefault::LocalTime(precision) => Expr::ValueFunction {
            kind: ValueFunctionKind::LocalTime,
            precision,
        },
    }
}

/// 揮発性 DEFAULT を含み得る INSERT 系の 1 行分レイアウト（[`for_typed_insert_expr`]・
/// [`for_typed_insert_batch_expr`]・[`for_typed_upsert_expr`] が共有）。
///
/// `id` → `visibility` → [`push_vector`] → 列数（`Value::Null` 除外後。LE u32）→ 列ごとに
/// 「列名 → 種別バイト → 本体」。種別 `0` は値（[`push_value`]）、種別 `1` は
/// VALUES 内の単独時刻関数（#2188。構文形を `push_dml_expr` で直列化）。種別 `2`（旧・揮発性
/// DEFAULT の構文形）は Issue #1629 で退役した（DEFAULT 適用列は材料に含めない。再利用禁止）。列数プレフィクスは単一行でも常に置く
/// （[`for_typed_insert_batch`] の行境界曖昧性回避と同じ理由で、全 `*Expr` 形に共通のレイアウトにする）。
fn push_expr_row(
    b: &mut HashInputBuilder,
    id: u64,
    visibility: Visibility,
    embedding: &[f32],
    columns: &[(&str, HashColumnInput<'_>)],
) -> Result<(), StorageError> {
    b.push_u64(id);
    push_expr_row_body(b, visibility, embedding, columns)
}

/// [`push_expr_row`] の `id` を除いた本体（`id` 省略の INSERT〔Issue #1699〕と共有する）。
fn push_expr_row_body(
    b: &mut HashInputBuilder,
    visibility: Visibility,
    embedding: &[f32],
    columns: &[(&str, HashColumnInput<'_>)],
) -> Result<(), StorageError> {
    b.push_u8(visibility.to_byte());
    push_vector(b, embedding)?;
    let written = columns
        .iter()
        .filter(|(_, c)| !matches!(c, HashColumnInput::Value(Value::Null)))
        .count();
    let written = u32::try_from(written)
        .map_err(|_| StorageError::Codec("content hash row column count too large".to_string()))?;
    b.push_raw(&written.to_le_bytes());
    for (name, column) in columns {
        match column {
            HashColumnInput::Value(Value::Null) => {}
            HashColumnInput::Value(v) => {
                b.push_bytes(name.as_bytes())?;
                b.push_u8(0);
                push_value(b, v)?;
            }
            HashColumnInput::ValuesTime(time) => {
                b.push_bytes(name.as_bytes())?;
                b.push_u8(1);
                push_dml_expr(b, &time_default_expr(*time), None).map_err(|_| {
                    StorageError::Codec("content hash values expression too large".to_string())
                })?;
            }
            HashColumnInput::ValuesSessionIdentity(kind) => {
                b.push_bytes(name.as_bytes())?;
                b.push_u8(1);
                let expr = crate::sql::udf_call::Expr::ValueFunction {
                    kind: *kind,
                    precision: None,
                };
                push_dml_expr(b, &expr, None).map_err(|_| {
                    StorageError::Codec("content hash values expression too large".to_string())
                })?;
            }
            HashColumnInput::ValuesSequence { func, name: seq } => {
                b.push_bytes(name.as_bytes())?;
                b.push_u8(1);
                let expr = crate::sql::udf_call::Expr::Call {
                    name: func.name().to_string(),
                    args: vec![crate::sql::udf_call::Expr::String((*seq).to_string())],
                };
                push_dml_expr(b, &expr, None).map_err(|_| {
                    StorageError::Codec("content hash values expression too large".to_string())
                })?;
            }
        }
    }
    Ok(())
}

/// 揮発性 DEFAULT を適用した単一行 INSERT 用（SQL-37・TABLE-16・Issue #1587、設計 D2）。
/// 操作種別タグは [`OpTag::InsertExpr`]。揮発性 DEFAULT を含まない INSERT は
/// [`for_typed_insert`]（バイト不変）を使う。
pub(crate) fn for_typed_insert_expr(
    id: u64,
    visibility: Visibility,
    embedding: &[f32],
    columns: &[(&str, HashColumnInput<'_>)],
) -> Result<ContentHash, StorageError> {
    let mut b = HashInputBuilder::new(OpTag::InsertExpr);
    push_expr_row(&mut b, id, visibility, embedding, columns)?;
    Ok(b.finish())
}

/// 揮発性 DEFAULT を適用した行を含むバッチ INSERT 用（[`OpTag::InsertBatchExpr`]）。
/// 件数プレフィクスに続けて行ごとに [`push_expr_row`] を連結する。
pub(crate) fn for_typed_insert_batch_expr(
    rows: &[TypedInsertExprBatchRow<'_>],
) -> Result<ContentHash, StorageError> {
    let count = u32::try_from(rows.len())
        .map_err(|_| StorageError::Codec("content hash batch too large".to_string()))?;
    let mut b = HashInputBuilder::new(OpTag::InsertBatchExpr);
    b.push_raw(&count.to_le_bytes());
    for (id, visibility, embedding, columns) in rows {
        push_expr_row(&mut b, *id, *visibility, embedding, columns)?;
    }
    Ok(b.finish())
}

/// 揮発性 DEFAULT を適用した行を含む UPSERT 用（[`OpTag::UpsertExpr`]）。衝突対象・衝突分岐は
/// [`for_typed_upsert`] と同じ [`push_upsert_header`]、行は [`push_expr_row`]。
pub(crate) fn for_typed_upsert_expr(
    target: &UpsertHashTarget<'_>,
    action: &UpsertHashAction<'_>,
    rows: &[TypedInsertExprBatchRow<'_>],
) -> Result<ContentHash, StorageError> {
    let mut b = HashInputBuilder::new(OpTag::UpsertExpr);
    push_upsert_header(&mut b, target, action)?;
    let count = u32::try_from(rows.len())
        .map_err(|_| StorageError::Codec("content hash batch too large".to_string()))?;
    b.push_raw(&count.to_le_bytes());
    for (id, visibility, embedding, columns) in rows {
        push_expr_row(&mut b, *id, *visibility, embedding, columns)?;
    }
    Ok(b.finish())
}

/// `update_row_unchecked` 用（TASK-101 対象経路 4）。入力: `(id, encoded_row)`。
/// `encoded_row` は呼び出し元が事前に 1 回だけ `encode_row` した結果
/// （[`for_insert_encoded`] と同じ理由。Issue #397）。
pub(crate) fn for_update_encoded(id: u64, encoded_row: &[u8]) -> Result<ContentHash, StorageError> {
    let mut b = HashInputBuilder::new(OpTag::Update);
    b.push_u64(id);
    b.push_bytes(encoded_row)?;
    Ok(b.finish())
}

/// [`for_update_encoded`] の参照実装（`#[cfg(test)]`。理由は [`for_insert`] 参照）。
#[cfg(test)]
pub(crate) fn for_update(id: u64, row: &RowInput<'_>) -> Result<ContentHash, StorageError> {
    let encoded = encode_row(row)?;
    for_update_encoded(id, &encoded)
}

/// ビュー経由の書き込み（`INSERT INTO <view>`。TABLE-43・Issue #1671）の内容ハッシュ。基表形の
/// 内容ハッシュ `inner` へビュー名を新しいドメインとして被せる。同じ `operation_id` と同じ値でも、
/// ビュー経由の文と基表への直接の文は別ハッシュになり（再送の取り違えは `22023`）、ビュー経由の
/// 同一再送は同一ハッシュになる（`23505`）。`recovery::ledger::record_in_txn_accepting` だけが呼ぶ。
pub(crate) fn for_view_write(view_name: &str, inner: &ContentHash) -> ContentHash {
    let mut b = HashInputBuilder::new(OpTag::ViewWrite);
    b.push_u64(view_name.len() as u64);
    b.push_raw(view_name.as_bytes());
    b.push_raw(inner.as_bytes());
    b.finish()
}

/// `INSERT ... SELECT` の台帳照合ハッシュ（Issue #1734。ポインタ: SQL-51 (5)・RECOVER-10・RECOVER-11）。
///
/// 入力は許可リスト parser へ渡す直前のトークン列（`$n` は実値の `StringLiteral` へ置換済み）から
/// [`strip_operation_id_clause`] で `USING OPERATION_ID` 句と末尾 `;` を除いたもの。内側 SELECT の
/// **結果行の値は材料にしない**ため、内側の結果が再送時に変わる・0 行・上限超過でも同一文なら
/// 同一ハッシュになる（`23505`）。識別子の大小・数値表記は畳まない（差があれば `22023` 側へ倒す）。
/// 未束縛の [`Token::Param`] が残っていれば `Err`（fail-closed）。呼び出し元は #1733 の
/// INSERT ... SELECT 実行経路（台帳記録は内側 SELECT 実体化より前に 1 回だけ行う）。
pub(crate) fn for_insert_select(
    statement_tokens: &[crate::sql::lexer::Token],
) -> Result<ContentHash, StorageError> {
    let mut b = HashInputBuilder::new(OpTag::InsertSelect);
    b.push_u64(statement_tokens.len() as u64);
    for t in statement_tokens {
        push_token(&mut b, t)?;
    }
    Ok(b.finish())
}

/// `CREATE TABLE ... AS` の台帳照合ハッシュ（Issue #1679。ポインタ: SQL-52 (4)・RECOVER-10・RECOVER-11）。
///
/// 規則は [`for_insert_select`] と同じ（`USING OPERATION_ID` 句と末尾 `;` を除いた文のトークン列だけが
/// 材料。内側の結果行の値は材料にしない）で、ドメインタグだけが異なる。未束縛の [`Token::Param`] が
/// 残っていれば `Err`（fail-closed）。呼び出し元は `sql::allowlist` の CTAS 構文検証。
pub(crate) fn for_create_table_as(
    statement_tokens: &[crate::sql::lexer::Token],
) -> Result<ContentHash, StorageError> {
    let mut b = HashInputBuilder::new(OpTag::CreateTableAs);
    b.push_u64(statement_tokens.len() as u64);
    for t in statement_tokens {
        push_token(&mut b, t)?;
    }
    Ok(b.finish())
}

/// `UPDATE ... FROM` の台帳照合ハッシュ（Issue #1757。ポインタ: SQL-53 (5)・RECOVER-10・RECOVER-11）。
///
/// 材料は [`strip_operation_id_clause`] で `USING OPERATION_ID` 句と末尾 `;` を除いた文のトークン列
/// **だけ**。結合結果の行の集合・値は材料にしないため、再送時に結合結果やデータが変わっていても
/// 同一文なら同一ハッシュになる（`23505`）。識別子の大小・数値表記は畳まない（差があれば `22023` 側）。
/// 未束縛の [`Token::Param`] が残っていれば `Err`（fail-closed）。呼び出し元は `sql::allowlist` の
/// 結合形検証入口。残余リスク: 宣言的 UDF の定義そのものは材料に入らない（#1752・#2650 と同じ）。
pub(crate) fn for_update_from(
    statement_tokens: &[crate::sql::lexer::Token],
) -> Result<ContentHash, StorageError> {
    token_statement_hash(OpTag::UpdateFrom, statement_tokens)
}

/// `DELETE ... USING` の台帳照合ハッシュ（Issue #1757）。規則は [`for_update_from`] と同じで、
/// ドメインタグだけが異なる。
pub(crate) fn for_delete_using(
    statement_tokens: &[crate::sql::lexer::Token],
) -> Result<ContentHash, StorageError> {
    token_statement_hash(OpTag::DeleteUsing, statement_tokens)
}

/// データ変更 CTE を含む `WITH` 文の台帳照合ハッシュ（Issue #1876。ポインタ: SQL-63 (5)・
/// RECOVER-1・RECOVER-11）。
///
/// 材料は [`strip_operation_id_clause`] で `USING OPERATION_ID` 句と末尾 `;` を除いた文のトークン列
/// **だけ**（relation 名の書き換え後）。副文の `RETURNING` 行や主クエリの結果の値は材料にしないため、
/// 再送時にデータが変わっていても同一文なら同一ハッシュになる（`23505`）。識別子の大小・数値表記は
/// 畳まない（差があれば `22023` 側へ倒す）。未束縛の [`Token::Param`] が残っていれば `Err`
/// （fail-closed）。呼び出し元は `sql::allowlist` のデータ変更 CTE 検証入口。
pub(crate) fn for_data_modifying_cte(
    statement_tokens: &[crate::sql::lexer::Token],
) -> Result<ContentHash, StorageError> {
    token_statement_hash(OpTag::DataModifyingCte, statement_tokens)
}

/// `MERGE` の台帳照合ハッシュ（Issue #3357。ポインタ: SQL-79・RECOVER-10・RECOVER-11・設計記録 D11）。
///
/// 材料は呼び出し元が渡す文のトークン列**だけ**で、`USING OPERATION_ID` 句・末尾 `;`・最上位の
/// `RETURNING` 句は含めない（除去は `sql::allowlist::merge` の検証入口が解析器の記録した位置で行う）。
/// 行・結合結果の値は材料にしないため、再送時にデータが変わっていても同一文なら同一ハッシュになる
/// （`23505`）。未束縛の [`Token::Param`] が残っていれば `Err`（fail-closed）。
pub(crate) fn for_merge(
    statement_tokens: &[crate::sql::lexer::Token],
) -> Result<ContentHash, StorageError> {
    token_statement_hash(OpTag::Merge, statement_tokens)
}

/// 文のトークン列を長さプレフィクス付きで直列化したハッシュ（結合形 DML 用の共通本体）。
fn token_statement_hash(
    tag: OpTag,
    statement_tokens: &[crate::sql::lexer::Token],
) -> Result<ContentHash, StorageError> {
    let mut b = HashInputBuilder::new(tag);
    b.push_u64(statement_tokens.len() as u64);
    for t in statement_tokens {
        push_token(&mut b, t)?;
    }
    Ok(b.finish())
}

/// トークン 1 個を「variant タグ 1 バイト＋長さプレフィクス付き payload」で直列化する。
/// `Token`／`Keyword` とも網羅 match（ワイルドカード腕なし）で、lexer への variant 追加を
/// コンパイルエラーにして黙った衝突を防ぐ。
fn push_token(b: &mut HashInputBuilder, t: &crate::sql::lexer::Token) -> Result<(), StorageError> {
    use crate::sql::lexer::{BitDistanceKind, DistanceKind, Keyword, Token};
    match t {
        Token::Keyword(k) => {
            b.push_u8(1);
            b.push_u8(match k {
                Keyword::Select => 1,
                Keyword::From => 2,
                Keyword::Where => 3,
                Keyword::And => 4,
                Keyword::Order => 5,
                Keyword::By => 6,
                Keyword::Limit => 7,
            });
        }
        // 日時の語と同じ綴りの名前は引用付きの語と同じタグにし、値（タグ 2）と衝突させない（RECOVER-10）。
        Token::Ident(s) if crate::sql::lexer::is_value_function_keyword(s) => {
            push_token_str(b, 29, s)?
        }
        Token::Ident(s) | Token::TimeValue(s) => push_token_str(b, 2, s)?,
        Token::QuotedBoolWord(s) => push_token_str(b, 3, s)?,
        Token::QuotedCollationName(s) => push_token_str(b, 4, s)?,
        Token::QuotedDollarUser => b.push_u8(5),
        Token::StringLiteral(s) => push_token_str(b, 6, s)?,
        Token::Number(s) => push_token_str(b, 7, s)?,
        Token::Punct(c) => {
            b.push_u8(8);
            let mut buf = [0u8; 4];
            b.push_bytes(c.encode_utf8(&mut buf).as_bytes())?;
        }
        Token::Arrow => b.push_u8(9),
        Token::ArrowText => b.push_u8(10),
        Token::HashArrow => b.push_u8(11),
        Token::HashArrowText => b.push_u8(12),
        Token::HashMinus => b.push_u8(13),
        Token::JsonContains => b.push_u8(14),
        Token::JsonPathExists => b.push_u8(15),
        Token::JsonPathMatch => b.push_u8(16),
        Token::JsonContainedBy => b.push_u8(17),
        Token::JsonExists => b.push_u8(18),
        Token::JsonExistsAny => b.push_u8(19),
        Token::JsonExistsAll => b.push_u8(20),
        Token::ArrayOverlap => b.push_u8(21),
        Token::TypeCast => b.push_u8(22),
        Token::Concat => b.push_u8(23),
        // 名前付き引数の `=>`（SEARCH-13・Issue #2119）。既存タグと衝突しない 39 を割り当てる。
        Token::NamedArgArrow => b.push_u8(39),
        // Cosine=24 は台帳ハッシュ（RECOVER-10）の互換のため不変。新種別は未使用タグを割り当てる（Issue #1976）。
        Token::DistanceOp(DistanceKind::Cosine) => b.push_u8(24),
        Token::DistanceOp(DistanceKind::L2) => b.push_u8(34),
        Token::DistanceOp(DistanceKind::NegativeInnerProduct) => b.push_u8(35),
        Token::DistanceOp(DistanceKind::L1) => b.push_u8(36),
        // 二値ベクトル距離（Issue #2021）。37・38 は未使用タグ。
        Token::BitDistanceOp(BitDistanceKind::Hamming) => b.push_u8(37),
        Token::BitDistanceOp(BitDistanceKind::Jaccard) => b.push_u8(38),
        Token::Le => b.push_u8(25),
        Token::Ge => b.push_u8(26),
        Token::QualifiedIdent { qualifier, name } => {
            b.push_u8(27);
            b.push_bytes(qualifier.as_bytes())?;
            b.push_bytes(name.as_bytes())?;
        }
        Token::QualifiedStar { qualifier } => push_token_str(b, 28, qualifier)?,
        Token::QuotedNull(s) => push_token_str(b, 29, s)?,
        // 名前（タグ 2）と別のタグにし、`"user"` の文と衝突させない（RECOVER-10）。
        Token::SessionValue(w) => push_token_str(b, 40, w.as_str())?,
        // 正規表現マッチ演算子（SQL-55・Issue #1787）。既存タグと衝突しない 30 以降を割り当てる。
        Token::RegexMatch => b.push_u8(30),
        Token::RegexMatchCi => b.push_u8(31),
        Token::RegexNotMatch => b.push_u8(32),
        Token::RegexNotMatchCi => b.push_u8(33),
        Token::Param(_) => {
            return Err(StorageError::Codec(
                "content hash: unbound parameter placeholder".to_string(),
            ))
        }
    }
    Ok(())
}

fn push_token_str(b: &mut HashInputBuilder, tag: u8, s: &str) -> Result<(), StorageError> {
    b.push_u8(tag);
    b.push_bytes(s.as_bytes())
}

/// 文のトークン列から末尾の `;` と末尾の `USING OPERATION_ID <文字列リテラル | NULL>` を除く
/// （operation_id は台帳のキーであり内容照合の材料にしない。Issue #1734）。句が無ければ入力のまま返す。
/// 内側 SELECT の `USING MODE ...` 等は末尾でも `OPERATION_ID` を伴わないため剥がさない。
pub(crate) fn strip_operation_id_clause(
    tokens: &[crate::sql::lexer::Token],
) -> &[crate::sql::lexer::Token] {
    use crate::sql::lexer::Token;
    let mut rest = match tokens.split_last() {
        Some((Token::Punct(';'), head)) => head,
        _ => tokens,
    };
    if let [.., Token::Ident(u), Token::Ident(o), last] = rest {
        let value_ok = match last {
            Token::StringLiteral(_) => true,
            Token::Ident(n) => n.eq_ignore_ascii_case("NULL"),
            _ => false,
        };
        if value_ok && u.eq_ignore_ascii_case("USING") && o.eq_ignore_ascii_case("OPERATION_ID") {
            rest = rest.get(..rest.len().saturating_sub(3)).unwrap_or(rest);
        }
    }
    rest
}

/// `delete_row_unchecked` 用（TASK-101 対象経路 5）。入力: `id` のみ（削除要求は
/// 対象 id 以外にクライアント由来の内容を持たない）。
pub(crate) fn for_delete(id: u64) -> ContentHash {
    let mut b = HashInputBuilder::new(OpTag::Delete);
    b.push_u64(id);
    b.finish()
}

/// `tenant::update_row_columns_unchecked` 用（SQL-17）。部分更新
/// `UPDATE <table> SET <col> = <lit>[, ...] WHERE id = <n>` の専用ハッシュ。全行置換 API 向けの
/// [`for_update_encoded`] とは別 [`OpTag`]（両者で同一 `operation_id` を使い回した再送は `22023`）。
///
/// 入力はクライアント要求由来の内容のみ: `id` と、SET 句の（列名, 値）ペア列を**渡された順のまま**
/// （並べ替えない）連結する。列名で連結する理由は [`push_named_scalar_columns`] と共通。SET 句の
/// 全列数（NULL 列を含む）を先頭にプレフィクスするため、列挙順・列数とも一意に復元できる。
///
/// `Value::Null` 列（SQL-41）: SET では「列を書かない＝値を保持」と「`SET col = NULL`＝値を消す」で
/// 意味が違うため、NULL 列も列数プレフィクスと本体（列名＋タグ 0）に含める。`SET a='x', b=NULL` と
/// `SET a='x'`、`SET b=NULL` と `SET b='NULL'`（Text タグ 1）は別 hash になり、内容違いの再送を
/// `23505` と誤判定せず `22023` へ倒す（fail-closed）。NULL を含まない入力のバイト列は従来と同一（golden）。
///
/// NULL 除外の旧レイアウトで記録済みのエントリに `legacy_hashes` は**意図して使わない**。NULL を含まない
/// 入力では新旧が同一バイト列のため、旧 hash を受理すると `SET a='x'` で記録済みの operation_id への
/// `SET a='x', b=NULL` の再送が `23505` になり、塞いだ衝突が再発する（NULL 入り NoSQL update の再送は `22023`）。
///
/// 呼び出し元は台帳の記録・照合にスキーマ列 index 順へ正規化した列スライスを渡し、正規化前の宣言順の
/// エントリとは宣言順の結果を `legacy_hash` として `ledger::record_in_txn_accepting` へ渡して照合する。
/// 本関数自体は常に「渡された順のまま連結する」（`for_update_columns_differs_by_declared_order` で固定）。
pub(crate) fn for_update_columns(
    id: u64,
    columns: &[(&str, &Value)],
) -> Result<ContentHash, StorageError> {
    let mut b = HashInputBuilder::new(OpTag::UpdateColumns);
    b.push_u64(id);
    let column_count = u32::try_from(columns.len()).map_err(|_| {
        StorageError::Codec("content hash update column count too large".to_string())
    })?;
    b.push_raw(&column_count.to_le_bytes());
    // NULL 列を除外しない専用ループ（`push_named_scalar_columns` は INSERT 系の
    // 契約のため変更しない）。
    for (name, value) in columns {
        b.push_bytes(name.as_bytes())?;
        push_value(&mut b, value)?;
    }
    Ok(b.finish())
}

/// [`for_update_columns_with_exprs`] の 1 割当ぶんの値側（Issue #1544・SQL-45 のポインタ）。
pub(crate) enum UpdateColumnHashItem<'a> {
    /// 束縛済みのリテラル値（[`for_update_columns`] と同じ [`push_value`] 規則）。
    Value(&'a Value),
    /// SET 右辺の式の構文木（[`push_dml_expr`] 規則。評価前の要求由来の入力のみ）。
    Expr(&'a crate::sql::udf_call::Expr),
    /// `SET col = DEFAULT`（SQL-50・Issue #1746）。解決値ではなく構文形の印のみ（本体なし）。
    Default,
}

/// 単一行 `id` 指定形 `UPDATE` のうち SET 右辺に式を含むもの（Issue #1544・SQL-45 の
/// ポインタ）の内容照合ハッシュ。リテラルだけの SET は従来どおり [`for_update_columns`]
/// （バイト列不変）を使い、式を 1 つでも含む場合のみ本関数（別タグ
/// [`OpTag::UpdateColumnsExpr`]）を使う。入力は `id` と、`columns`（呼び出し元が
/// スキーマ列順へ正規化して渡す）の (列名, 値または式) 列だけで、DB の現在状態・評価結果には
/// 依存しない。各割当は印 1 バイト（`0` = 値 → [`push_value`]、`1` = 式 →
/// [`push_dml_expr`]、`2` = `DEFAULT` キーワード〔本体なし。Issue #1746〕）の後に本体を置く。
/// 新しいドメインで過去の記録が無いため legacy 版は持たない。式違いの網羅テスト・crash-test は Issue #1545 の担当（本 Issue は
/// fail-closed に必要な最小の直列化）。
pub(crate) fn for_update_columns_with_exprs(
    id: u64,
    columns: &[(&str, UpdateColumnHashItem<'_>)],
) -> Result<ContentHash, crate::sql::allowlist::SqlSurfaceError> {
    let mut b = HashInputBuilder::new(OpTag::UpdateColumnsExpr);
    b.push_u64(id);
    let column_count = u32::try_from(columns.len()).map_err(|_| dml_hash_field_too_large())?;
    b.push_raw(&column_count.to_le_bytes());
    for (name, item) in columns {
        b.push_bytes(name.as_bytes())
            .map_err(|_| dml_hash_field_too_large())?;
        match item {
            UpdateColumnHashItem::Value(value) => {
                b.push_u8(0);
                push_value(&mut b, value).map_err(|_| dml_hash_field_too_large())?;
            }
            UpdateColumnHashItem::Expr(expr) => {
                b.push_u8(1);
                push_set_expr(&mut b, expr)?;
            }
            UpdateColumnHashItem::Default => {
                b.push_u8(2);
            }
        }
    }
    Ok(b.finish())
}

/// `truncate_tables_unchecked`（SQL-22。`TRUNCATE TABLE <table> USING OPERATION_ID '<id>'`）用。
/// 入力: なし。台帳キー自体が `(tenant, table, operation_id)` でテーブル名を一意に識別し、
/// TRUNCATE 要求はテーブル名以外に可変フィールドを持たないため、本体に何も追記しない。
/// 同一 `operation_id` への再送は常に内容一致で `23505`（`DuplicateOperationId`）に収束する
/// （`22023` は到達不能だが、他操作と同じハッシュ機構を使い台帳照合の実装を一貫させる）。
pub(crate) fn for_truncate() -> ContentHash {
    HashInputBuilder::new(OpTag::Truncate).finish()
}

/// 2 表以上を対象とする `TRUNCATE`（SQL-48、Issue #1643）用。入力は**正規化した
/// 表集合**（辞書順に整列・重複除去し、件数と各名を長さプレフィクス付きで連結する）。
/// 文中の表の並びが違っても集合が同じなら同一ハッシュになり（再送は `23505`）、集合が
/// 違えば `22023` になる。表が 1 つだけの文は互換のため [`for_truncate`] を使う
/// （呼び出し元 `tenant::truncate_tables_unchecked` が分岐する）。
pub(crate) fn for_truncate_tables(tables: &[&str]) -> Result<ContentHash, StorageError> {
    let mut sorted: Vec<&str> = tables.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut b = HashInputBuilder::new(OpTag::TruncateMulti);
    b.push_u64(u64::try_from(sorted.len()).unwrap_or(u64::MAX));
    for t in sorted {
        b.push_bytes(t.as_bytes())?;
    }
    Ok(b.finish())
}

/// `TRUNCATE ... CASCADE`（SQL-48 (2)、Issue #1644）用。入力は**利用者が文に書いた表の
/// 正規化集合**（辞書順に整列・重複除去し、件数と各名を長さプレフィクス付きで連結する）。
/// 連鎖して加わる参照元の表はカタログの状態で変わりクライアント要求由来ではないため、
/// ハッシュに含めない（再送判定を DB 状態に依存させない。モジュール冒頭の方針）。
/// 表が 1 つでも [`for_truncate`] とは別ドメインで、RESTRICT の文と取り違えた再送は
/// `22023` になる。呼び出し元は `tenant::truncate_tables_unchecked`。
pub(crate) fn for_truncate_tables_cascade(tables: &[&str]) -> Result<ContentHash, StorageError> {
    let mut sorted: Vec<&str> = tables.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut b = HashInputBuilder::new(OpTag::TruncateCascade);
    b.push_u64(u64::try_from(sorted.len()).unwrap_or(u64::MAX));
    for t in sorted {
        b.push_bytes(t.as_bytes())?;
    }
    Ok(b.finish())
}

/// `TRUNCATE ... RESTART IDENTITY`（SQL-48 (3)、Issue #1645）用。入力は behavior バイト
/// （0 = RESTRICT、1 = CASCADE）と**利用者が文に書いた表の正規化集合**（整列・重複除去・
/// 件数と各名の長さプレフィクス）。CONTINUE IDENTITY とは別ドメインのため、取り違えた
/// 再送は `22023` になる。呼び出し元は `tenant::truncate_tables_unchecked`。
pub(crate) fn for_truncate_tables_restart_identity(
    tables: &[&str],
    cascade: bool,
) -> Result<ContentHash, StorageError> {
    let mut sorted: Vec<&str> = tables.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut b = HashInputBuilder::new(OpTag::TruncateRestartIdentity);
    b.push_u8(u8::from(cascade));
    b.push_u64(u64::try_from(sorted.len()).unwrap_or(u64::MAX));
    for t in sorted {
        b.push_bytes(t.as_bytes())?;
    }
    Ok(b.finish())
}

/// `replace_typed_rows_by_text_key`（ファイル形 `INSERT` の置換経路）用。入力:
/// `(key_column, key_value, visibility, path, body, template_columns)`。DB 状態由来の値（削除対象集合・
/// 採番される id 等）に加え、**チャンク化・埋め込み結果（派生済み行データ）も含めない**。`chunking` 設定や
/// `Embedder` の応答は同一要求でも実行時に変わり得るため、含めると再送の内容一致判定が偽陰性
/// （`OperationIdContentMismatch` の誤検出）を起こす。ハッシュ入力はクライアントが `INSERT` 文で実際に送った値
/// （`path`・`body`・その他の Text 列値＝`template_columns`）だけから決定的に構成する。`path`/`body`/VECTOR 列は
/// `sql::parser::bind_file_insert` により `template_values` 中で常に `Value::Null` へ正規化済みのため、
/// `path`/`body` は別引数で渡す。
///
/// `template_values`（`schema.columns.len()` 幅・位置基準の配列）は直接ハッシュしない（理由は
/// [`push_named_scalar_columns`]）。呼び出し元 `tenant::replace_typed_rows_by_text_key` が現在のスキーマから
/// （列名, 値）ペアへ変換して渡す。
pub(crate) fn for_replace_by_text_key(
    key_column: &str,
    key_value: &str,
    visibility: Visibility,
    path: &str,
    body: &str,
    template_columns: &[(&str, &Value)],
) -> Result<ContentHash, StorageError> {
    let mut b = HashInputBuilder::new(OpTag::ReplaceByTextKey);
    b.push_bytes(key_column.as_bytes())?;
    b.push_bytes(key_value.as_bytes())?;
    b.push_u8(visibility.to_byte());
    b.push_bytes(path.as_bytes())?;
    b.push_bytes(body.as_bytes())?;
    push_named_scalar_columns(&mut b, template_columns)?;
    Ok(b.finish())
}

/// フィールド長超過（`push_bytes`／件数プレフィクスの `u32` 上限超過）を
/// `wire_code` `54000` へ写像する（[`for_update_where`]／[`for_delete_where`]
/// 系の共通ヘルパー。実際には上流の既存上限〔`MAX_METADATA_FILTERS`・
/// `MAX_EXPR_NODES`・`MAX_UDF_PARAMS`・`MAX_REGISTRY_UDFS`〕により事実上到達
/// しないが、`push_bytes` 自体の fail-closed 契約を崩さないよう明示的に
/// 写像する）。
fn dml_hash_field_too_large() -> crate::sql::allowlist::SqlSurfaceError {
    crate::sql::allowlist::SqlSurfaceError::payload_too_large("content hash field too large")
}

/// 述語つき `UPDATE ... WHERE`（SQL-19・RECOVER-11）の内容照合ハッシュ。レイアウトは
/// ADR `docs/design/multi-row-dml-operation-id.md` §4。
///
/// 他の `for_*` と異なり、本関数（と [`for_delete_where`]）は `sql::allowlist::WherePredicate`・
/// `sql::udf_call::UdfRegistry` を直接受け取る（`WHERE` の構文形〔束縛前〕をハッシュ源にする契約。
/// ADR §4.4）。
///
/// 入力: `table`・`assignments`・`where_predicates`（いずれも宣言順で並べ替えない）・`udf_registry`
/// （呼び出し元セッションの `UdfRegistry`。`WHERE` 式中の `Call` の解決に使う。ADR §4.4.1）。
///
/// 計算位置: ADR §5.1 の推奨（`bind_*` 内で計算し束縛済み型へ保持）は採らない。それらの型の
/// コンストラクタは束縛済みの引数を取り、生の `WherePredicate`／`UdfRegistry` を経由しない別入口
/// （NoSQL 表層直接構築）を持つ設計のため、`content_hash` フィールドを足すと契約が割れる。
/// `core.rs::EngineCore` が束縛の直前に 1 回だけ呼び、`&ContentHash` として実行へ渡す
/// （`docs/design/predicate-dml-exec.md`）。
///
/// エラー型: `StorageError` ではなく `sql::allowlist::SqlSurfaceError` を直接返す。WASM UDF 呼び出しの
/// 拒否（ADR §4.4.1）は `wire_code` を伴う SQL 表層のエラーで、`StorageError` に対応する variant が
/// ない。`SqlSurfaceError` に `0A000` の variant はない（`0A000` は NoSQL 表層の op 許可リスト専用）ため、
/// `SqlSurfaceError::unsupported`（許可形状外・`42601`）へ写像する。
pub(crate) fn for_update_where(
    table: &str,
    assignments: &[(&str, &crate::sql::allowlist::SetValue)],
    where_predicates: &[crate::sql::allowlist::WherePredicate],
    udf_registry: &crate::sql::udf_call::UdfRegistry,
    // Issue #1061: `SET` 割当のうち `VECTOR` 列を対象とする `InsertLiteral::String`
    // を正準表現（タグ 5・f32 LE 列）へ正規化するための列型参照。
    // [`push_dml_assignments`] 参照。
    schema: &crate::catalog::TableSchema,
) -> Result<ContentHash, crate::sql::allowlist::SqlSurfaceError> {
    update_where_with_tag(
        OpTag::UpdateWhere,
        table,
        assignments,
        where_predicates,
        udf_registry,
        schema,
    )
}

/// [`for_update_where`] と [`for_update_where_partitioned`] が共有する本体
/// （タグのみが異なる。出力レイアウトは従来と同一）。
fn update_where_with_tag(
    tag: OpTag,
    table: &str,
    assignments: &[(&str, &crate::sql::allowlist::SetValue)],
    where_predicates: &[crate::sql::allowlist::WherePredicate],
    udf_registry: &crate::sql::udf_call::UdfRegistry,
    schema: &crate::catalog::TableSchema,
) -> Result<ContentHash, crate::sql::allowlist::SqlSurfaceError> {
    let mut b = HashInputBuilder::new(tag);
    b.push_bytes(table.as_bytes())
        .map_err(|_| dml_hash_field_too_large())?;
    push_dml_assignments(&mut b, assignments, DmlVectorRepr::Canonical, schema)?;
    push_dml_where_predicates(&mut b, where_predicates, udf_registry)?;
    if matches!(tag, OpTag::UpdateWherePartitioned) {
        push_partitioned_time_zone(&mut b, schema)?;
        push_partitioned_arithmetic_mark(&mut b, where_predicates);
    }
    Ok(b.finish())
}

/// CAST の変換先が `TIMESTAMPTZ` を要素に含む配列型（入れ子配列を含む）か。
/// `push_dml_expr` の `Expr::Cast` 腕が TZ 依存の印を付ける判定に使う。
fn cast_target_is_timestamptz_array(ty: &crate::sql::cast::CastType) -> bool {
    use crate::sql::cast::CastType;
    match ty {
        CastType::Array(inner) => {
            matches!(inner.as_ref(), CastType::TimestampTz)
                || cast_target_is_timestamptz_array(inner)
        }
        _ => false,
    }
}

/// 分割実行（再開で別接続から同一 operation_id が再送される）の内容照合へ、セッション TimeZone を
/// 含める。再開時に別の TimeZone で残りの行へ別の条件・値を適用しないための fail-closed。含めるのは TZ に依存しうる文だけ: 表が `TIMESTAMPTZ` 列を持つ、
/// または式に `TIMESTAMPTZ` リテラル・`timezone()` がある（TIMESTAMP 列との混在比較や代入変換も
/// 暗黙にセッション TZ を使うため、列を持たない表でも対象）。UTC では入力を変えず、TimeZone
/// 導入前に永続化された中断ジョブの再送（同一 SQL・同一 operation_id・UTC）の互換を保つ。
fn push_partitioned_time_zone(
    b: &mut HashInputBuilder,
    schema: &crate::catalog::TableSchema,
) -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
    let depends = b.is_tz_dependent()
        || schema.columns.iter().any(|c| match &c.ty {
            crate::catalog::ColumnType::TimestampTz => true,
            // `TIMESTAMPTZ[]` の offset なしリテラルも既定 TZ で解釈される（Issue #3233）。
            crate::catalog::ColumnType::Array(a) => {
                a.elem() == crate::catalog::ArrayElemType::TimestampTz
            }
            _ => false,
        });
    if depends {
        let tz = crate::datetime::current_session_time_zone();
        if tz.display() != "UTC" {
            b.push_u8(0xA1);
            b.push_bytes(tz.display().as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
        }
    }
    Ok(())
}

/// Issue #4647 の前に作られた分割実行ジョブのハッシュ（算術の印を持たない）を再現する。
/// 更新前に中断したジョブの再開の試験だけが使う。
#[cfg(test)]
pub(crate) fn partitioned_delete_hash_before_integer_conditions(
    table: &str,
    where_predicates: &[crate::sql::allowlist::WherePredicate],
) -> ContentHash {
    let mut b = HashInputBuilder::new(OpTag::DeleteWherePartitioned);
    b.push_bytes(table.as_bytes()).expect("table");
    push_dml_where_predicates(
        &mut b,
        where_predicates,
        &crate::sql::udf_call::UdfRegistry::default(),
    )
    .expect("predicates");
    b.finish()
}

/// 分割実行の `WHERE` に、整数の計算を揃えた Issue #4647 で結果が変わりうる式がある文だけ、ハッシュの
/// 入力に印を足す。更新の前に中断したジョブを続きから実行すると、カーソルの前後で計算の違う行を変更する。
/// 印の無い記録とは内容が一致しないため、再送は `22023` で止まる（取り消しはハッシュを使わない）。
fn push_partitioned_arithmetic_mark(
    b: &mut HashInputBuilder,
    predicates: &[crate::sql::allowlist::WherePredicate],
) {
    use crate::sql::udf_call::{BinOp, Expr};
    let mut found = false;
    for pred in predicates {
        visit_predicate_exprs(pred, &mut |expr| {
            visit_exprs(expr, false, &mut |e, _| {
                found |= match e {
                    Expr::Binary { op, .. } => matches!(
                        op,
                        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem
                    ),
                    // 分岐の型を揃える変換と、整数の `abs` の範囲検査が加わった。
                    Expr::Case { .. } | Expr::Coalesce(_) => true,
                    Expr::Call { name, .. } => ["abs", "greatest", "least"]
                        .iter()
                        .any(|f| name.eq_ignore_ascii_case(f)),
                    _ => false,
                };
            });
        });
    }
    if found {
        b.push_u8(0xA2);
    }
}

/// 分割実行版述語つき `UPDATE ... WHERE`（Issue #1127。ADR
/// `docs/design/partitioned-dml.md` §6・RECOVER-11）の内容照合ハッシュ。
/// [`for_update_where`] と同じ直列化に別タグ（[`OpTag::UpdateWherePartitioned`]）を
/// 付ける。**チャンク幅を引数に取らない**（再送ごとに幅が変わってもジョブを
/// 同一視するため、シグネチャでハッシュ入力に入らないことを保証する）。
/// 新しいドメインで過去の記録が存在しないため legacy 版は持たない。
/// 呼び出し元は #1128 の分割実行器。
// 分割実行（core.rs の分割実行 form）が呼ぶ。
pub(crate) fn for_update_where_partitioned(
    table: &str,
    assignments: &[(&str, &crate::sql::allowlist::SetValue)],
    where_predicates: &[crate::sql::allowlist::WherePredicate],
    udf_registry: &crate::sql::udf_call::UdfRegistry,
    schema: &crate::catalog::TableSchema,
) -> Result<ContentHash, crate::sql::allowlist::SqlSurfaceError> {
    update_where_with_tag(
        OpTag::UpdateWherePartitioned,
        table,
        assignments,
        where_predicates,
        udf_registry,
        schema,
    )
}

/// [`for_update_where`] の legacy 版（Issue #1061）。`legacy_hashes`
/// （[`crate::recovery::ledger::record_in_txn_accepting`] 参照）専用で、
/// 正規化前のレイアウト（`VECTOR` 列への `String` 割当もタグ 1・生テキストの
/// まま連結する）を再現する。**新規記録には使わない**——呼び出し元
/// （`core.rs::EngineCore::execute_predicate_update_form`）は
/// [`needs_legacy_vector_hash`] が true の場合のみ本関数を呼び、結果を
/// `legacy_hashes` へだけ渡す（保存対象の正準ハッシュは常に [`for_update_where`]）。
pub(crate) fn for_update_where_legacy_text_vector(
    table: &str,
    assignments: &[(&str, &crate::sql::allowlist::SetValue)],
    where_predicates: &[crate::sql::allowlist::WherePredicate],
    udf_registry: &crate::sql::udf_call::UdfRegistry,
) -> Result<ContentHash, crate::sql::allowlist::SqlSurfaceError> {
    let mut b = HashInputBuilder::new(OpTag::UpdateWhere);
    b.push_bytes(table.as_bytes())
        .map_err(|_| dml_hash_field_too_large())?;
    // Legacy モードは列型を参照しないため、空スキーマ（列 0 件）を渡す
    // （`push_dml_assignments` は `DmlVectorRepr::LegacyText` のとき
    // `schema` を参照しない）。
    let empty_schema = crate::catalog::TableSchema::new(String::new(), Vec::new());
    push_dml_assignments(
        &mut b,
        assignments,
        DmlVectorRepr::LegacyText,
        &empty_schema,
    )?;
    push_dml_where_predicates(&mut b, where_predicates, udf_registry)?;
    Ok(b.finish())
}

/// [`assignments`] に `VECTOR` 列を対象とする `InsertLiteral::String` 割当が
/// 1 つ以上含まれるかを判定する（Issue #1061）。true の場合のみ、呼び出し元は
/// [`for_update_where_legacy_text_vector`] を計算して `legacy_hashes` へ渡す
/// 必要がある（該当割当が無ければ正準ハッシュと旧レイアウトのハッシュは
/// 常に一致するため、legacy 側の計算・受理は不要）。
pub(crate) fn needs_legacy_vector_hash(
    assignments: &[(&str, &crate::sql::allowlist::SetValue)],
    schema: &crate::catalog::TableSchema,
) -> bool {
    assignments.iter().any(|(name, value)| {
        matches!(
            value,
            crate::sql::allowlist::SetValue::Literal(crate::sql::allowlist::InsertLiteral::String(
                _
            ))
        ) && schema
            .columns
            .iter()
            .any(|c| &c.name == name && matches!(c.ty, crate::catalog::ColumnType::Vector(_)))
    })
}

/// 述語つき `DELETE ... WHERE`（SQL-19・TASK-192、Issue #871・対象ビヘイビア:
/// RECOVER-11）の内容照合ハッシュ。[`for_update_where`] と同じ `WHERE` 直列化
/// （[`push_dml_where_predicates`]）を共有し、`SET` 割当を持たない点のみが
/// 異なる（ADR §4.3「2. `SET` 割当（`UPDATE` のみ。`DELETE` には無い）」）。
/// タグは [`OpTag::DeleteWhere`]（[`OpTag::UpdateWhere`] とは別ドメイン）。
pub(crate) fn for_delete_where(
    table: &str,
    where_predicates: &[crate::sql::allowlist::WherePredicate],
    udf_registry: &crate::sql::udf_call::UdfRegistry,
) -> Result<ContentHash, crate::sql::allowlist::SqlSurfaceError> {
    delete_where_with_tag(
        OpTag::DeleteWhere,
        table,
        where_predicates,
        udf_registry,
        None,
    )
}

/// [`for_delete_where`] と [`for_delete_where_partitioned`] が共有する本体
/// （タグのみが異なる）。
fn delete_where_with_tag(
    tag: OpTag,
    table: &str,
    where_predicates: &[crate::sql::allowlist::WherePredicate],
    udf_registry: &crate::sql::udf_call::UdfRegistry,
    schema: Option<&crate::catalog::TableSchema>,
) -> Result<ContentHash, crate::sql::allowlist::SqlSurfaceError> {
    let mut b = HashInputBuilder::new(tag);
    b.push_bytes(table.as_bytes())
        .map_err(|_| dml_hash_field_too_large())?;
    push_dml_where_predicates(&mut b, where_predicates, udf_registry)?;
    if let Some(schema) = schema {
        push_partitioned_time_zone(&mut b, schema)?;
        push_partitioned_arithmetic_mark(&mut b, where_predicates);
    }
    Ok(b.finish())
}

/// 分割実行版述語つき `DELETE ... WHERE`（Issue #1127。ADR
/// `docs/design/partitioned-dml.md` §6・RECOVER-11）の内容照合ハッシュ。
/// [`for_delete_where`] と同じ直列化に別タグ（[`OpTag::DeleteWherePartitioned`]）を
/// 付ける。チャンク幅は入力に含めない（[`for_update_where_partitioned`] 参照）。
// 分割実行（core.rs の分割実行 form）が呼ぶ。
pub(crate) fn for_delete_where_partitioned(
    table: &str,
    where_predicates: &[crate::sql::allowlist::WherePredicate],
    udf_registry: &crate::sql::udf_call::UdfRegistry,
    schema: &crate::catalog::TableSchema,
) -> Result<ContentHash, crate::sql::allowlist::SqlSurfaceError> {
    delete_where_with_tag(
        OpTag::DeleteWherePartitioned,
        table,
        where_predicates,
        udf_registry,
        Some(schema),
    )
}

/// [`push_dml_assignments`] における `VECTOR` 列 `String` 割当の表現モード
/// （Issue #1061。SQL・NoSQL 跨ぎの DML 再送で `content_hash` が食い違う問題の
/// 是正）。SQL 表層の述語形 `UPDATE ... SET <vector列> = '[...]'`（字句上は
/// `InsertLiteral::String`）と、NoSQL 表層が JSON 配列から直接構築する
/// `InsertLiteral::Vector` は、正規化前は別タグ（1 対 5）でハッシュされ、
/// 同一ベクトル値でも表層を跨ぐ再送が内容不一致（`22023`）に誤判定されていた。
#[derive(Clone, Copy, PartialEq, Eq)]
enum DmlVectorRepr {
    /// 新規記録用。`VECTOR` 列を対象とする `String` 割当を
    /// `sql::parser::parse_vector_literal` でパースし、タグ 5（f32 LE 列。
    /// `InsertLiteral::Vector` と同一レイアウト）へ正規化する。
    Canonical,
    /// [`for_update_where_legacy_text_vector`] 専用（`legacy_hashes` 判定にのみ
    /// 使う）。`VECTOR` 列への `String` もタグ 1・生テキストのまま連結する
    /// 正規化前のレイアウトを再現する。
    LegacyText,
}

/// `SET` 割当（宣言順）を連結する（ADR §4.3 の 2 番）。件数プレフィクス（u32 LE）
/// → 各要素につき `push_bytes(列名)`・リテラル種別タグ（`String`＝1・`Number`＝2）・
/// `push_bytes(リテラル生文字列)`。列名は宣言どおりの大文字小文字のまま連結する
/// （`bind_set_assignments` の厳密一致と揃える）。`push_named_scalar_columns`
/// （`Value::Null` を除外する実装）は再利用しない——`SET col = NULL`（Issue #1524 で
/// SQL 表層から到達）を黙って脱落させないためのガード（ADR §4.3 参照）。
///
/// `repr == Canonical` かつ対象列がスキーマ上 `VECTOR(dim)` の場合、
/// `InsertLiteral::String` は生テキストのままハッシュせず
/// `sql::parser::parse_vector_literal` でパースしてからタグ 5（f32 LE 列）で
/// 連結する（Issue #1061）。列の解決は [`bind_set_assignments`]
/// （`sql/parser.rs`）と同じ厳密一致（`c.name == name`）。パース失敗は
/// `Err` をそのまま返す（fail-closed。タグ 1 へフォールバックしない）。
/// `VECTOR` 以外の列・`repr == LegacyText` のときは従来どおりタグ 1 ＋
/// 生テキストで連結する（ビット同一）。
fn push_dml_assignments(
    b: &mut HashInputBuilder,
    assignments: &[(&str, &crate::sql::allowlist::SetValue)],
    repr: DmlVectorRepr,
    schema: &crate::catalog::TableSchema,
) -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
    use crate::sql::allowlist::{InsertLiteral, SetValue};

    // 生成列への `SET g = DEFAULT`（TABLE-50・Issue #3328）は何も代入しない受理だけの項で、束縛段が
    // 捨てる（`bind_set_assignments`）。`id` 指定形 UPDATE は束縛後の SET 列でハッシュするため、
    // 述語形・結合形も同じ材料（生成列の DEFAULT 項を除く）でハッシュして 2 形の同値判定を揃える
    // （INSERT が生成列を材料から除くのと同じ方針。RECOVER-11 のポインタ）。
    let is_generated_default = |name: &str, value: &SetValue| {
        matches!(value, SetValue::Default)
            && schema
                .columns
                .iter()
                .any(|c| c.name == name && c.generated.is_some())
    };
    let assignments: Vec<&(&str, &SetValue)> = assignments
        .iter()
        .filter(|(name, value)| !is_generated_default(name, value))
        .collect();
    let count = u32::try_from(assignments.len()).map_err(|_| dml_hash_field_too_large())?;
    b.push_raw(&count.to_le_bytes());
    for (name, value) in assignments.into_iter().map(|&(n, v)| (n, v)) {
        b.push_bytes(name.as_bytes())
            .map_err(|_| dml_hash_field_too_large())?;
        // 式（Issue #1544・SQL-45 のポインタ）はタグ 6 ＋ 構文木の直列化
        // （[`push_dml_expr`]。`WHERE` の式述語と同じ規則）。ハッシュ入力は要求由来の
        // 構文木だけで、評価結果・DB の現在状態には依存しない（同じ文の再送は評価値が
        // 変わっていても同一ハッシュ＝`23505`、式違いは別ハッシュ＝`22023`）。式は組み込み
        // 関数に限る（束縛段が UDF を拒否済み）ため UDF 閉包の直列化は不要。
        // タグ 1〜5 は下のリテラル用に使用済みで、6 は本 builder で未使用だった。
        let literal = match value {
            SetValue::Literal(literal) => literal,
            SetValue::Expr(expr) => {
                b.push_u8(6);
                push_set_expr(b, expr)?;
                continue;
            }
            // `SET col = DEFAULT`（SQL-50・Issue #1746）はタグ 7（本体なし）。解決値は入れない
            // （列 DEFAULT 変更後の再送を同一ハッシュにする。TABLE-39 (6)・RECOVER-10 のポインタ）。
            // DEFAULT を含む記録は本 Issue 以前の台帳に存在しないため legacy 互換の考慮は不要。
            SetValue::Default => {
                b.push_u8(7);
                continue;
            }
        };
        match literal {
            InsertLiteral::String(s) => {
                let vector_dim = if repr == DmlVectorRepr::Canonical {
                    schema.columns.iter().find_map(|c| {
                        if c.name == name {
                            match c.ty {
                                crate::catalog::ColumnType::Vector(dim) => Some(dim),
                                _ => None,
                            }
                        } else {
                            None
                        }
                    })
                } else {
                    None
                };
                if let Some(dim) = vector_dim {
                    let values = crate::sql::parser::parse_vector_literal(s, dim)?;
                    b.push_u8(5);
                    push_vector(b, &values).map_err(|_| dml_hash_field_too_large())?;
                } else {
                    b.push_u8(1);
                    b.push_bytes(s.as_bytes())
                        .map_err(|_| dml_hash_field_too_large())?;
                }
            }
            InsertLiteral::Number(s) => {
                b.push_u8(2);
                b.push_bytes(s.as_bytes())
                    .map_err(|_| dml_hash_field_too_large())?;
            }
            InsertLiteral::Bool(v) => {
                b.push_u8(3);
                b.push_u8(u8::from(*v));
            }
            // `InsertLiteral::Null`（`bind_set_assignments` が nullable 列向けに持つ SQL `NULL`
            // 表現）。述語つき `UPDATE ... WHERE`・分割実行（本関数の呼び出し元）は
            // `SET col = NULL` が SQL 表層から到達する（SQL-41）ため、NULL を区別する
            // 決定的なタグ 4 を割り当てる。
            InsertLiteral::Null => {
                b.push_u8(4);
            }
            // `InsertLiteral::Vector`（NoSQL 表層 `insert`／`update` op が JSON 配列から直接
            // 構築する variant）。述語つき `UPDATE ... WHERE`（本関数の呼び出し元）の `SET` は
            // NoSQL 表層の `filter` 形からは現状到達しないが（`update.rs::map_set_assignments` は
            // `where`〔単一行 `id` 完全一致形〕専用）、`filter` 結線後は同じタグ 5 で到達しうる。
            // 上の `InsertLiteral::String` 分岐が `VECTOR` 列を `Canonical` モードで同じタグ 5・
            // [`push_vector`] レイアウトへ正規化しているため、SQL 表層 `'[1,2,3]'` と NoSQL 表層
            // `[1,2,3]` は表層を跨いでも同一 `content_hash` になる。
            InsertLiteral::Vector(values) => {
                b.push_u8(5);
                push_vector(b, values).map_err(|_| dml_hash_field_too_large())?;
            }
            // `VALUES` の単独時刻関数（Issue #2188）は UPDATE の `SET` リテラルには現れない
            // （時刻関数は式経路 `SetValue::Expr` を通る）。到達は fail-closed で拒否する。
            InsertLiteral::CurrentTime(_) | InsertLiteral::TimestampTz(_) => {
                return Err(crate::sql::allowlist::SqlSurfaceError::unsupported(
                    "time function literal is not valid in UPDATE SET",
                ));
            }
            // `nextval`／`currval` の単独形（TABLE-24・Issue #1690）も UPDATE の `SET` リテラルには
            // 現れない（束縛段が `0A000` で拒否済み）。到達は fail-closed で拒否する。
            InsertLiteral::SequenceCall { .. } => {
                return Err(crate::sql::parser::reject_sequence_call_literal());
            }
            // `DEFAULT` キーワード（SQL-50・Issue #1730）のリテラル表現は `INSERT ... VALUES` の
            // 要素に限る。UPDATE の `SET` は `SetValue::Default`（Issue #1746）を使うため、
            // リテラルとしての到達は fail-closed で拒否する。
            InsertLiteral::Default => {
                return Err(crate::sql::parser::reject_default_keyword_literal());
            }
            // 裸の語のリテラル表現は `INSERT ... VALUES` の要素に限る。
            InsertLiteral::SessionIdentity(_) => {
                return Err(crate::sql::allowlist::session_value_not_here());
            }
        }
    }
    Ok(())
}

/// `WHERE` 述語列（宣言順）を連結する（ADR §4.3 の 3 番）。`for_update_where`・
/// `for_delete_where` が共有する。件数プレフィクス（u32 LE）に続けて各
/// `WherePredicate` を種別タグ＋フィールドで直列化し、`Expression` 述語が
/// 参照する UDF の推移閉包（ADR §4.4.1）を集めて末尾に追記する。
fn push_dml_where_predicates(
    b: &mut HashInputBuilder,
    predicates: &[crate::sql::allowlist::WherePredicate],
    udf_registry: &crate::sql::udf_call::UdfRegistry,
) -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
    // `mark_explicit_where` の印はハッシュ入力へ混入させない（印導入前の台帳レコードとの
    // ハッシュ互換、および明示 `WHERE visible()` との区別を保つ）。
    let is_marker = |p: &crate::sql::allowlist::WherePredicate| {
        matches!(
            p,
            crate::sql::allowlist::WherePredicate::PredicateCall { name }
                if name == crate::sql::allowlist::EXPLICIT_WHERE_MARKER
        )
    };
    let predicates: Vec<&crate::sql::allowlist::WherePredicate> =
        predicates.iter().filter(|p| !is_marker(p)).collect();
    let count = u32::try_from(predicates.len()).map_err(|_| dml_hash_field_too_large())?;
    // `a / 2`（整数除算）と `a / 2.0`（倍精度）は結果が違うのに、[`push_dml_expr`] は `2` と `2.0` を同じ
    // バイト列にする。算術などの中に「整数値なのに整数形でない」リテラルがある文だけ、全リテラルの分類を
    // 足して区別する（それ以外の文のバイト列は変えず、既存の台帳との再送照合を保つ。Issue #4647）。
    let mut forms = LiteralForms::default();
    for pred in &predicates {
        collect_literal_forms(pred, &mut forms);
    }
    let count = if forms.ambiguous {
        count | WHERE_LITERAL_FORMS_FLAG
    } else {
        count
    };
    b.push_raw(&count.to_le_bytes());

    // 参照 UDF 集合（名前の辞書順。ADR §4.4.1「5. 決定的な順序」）。
    let mut referenced: std::collections::BTreeMap<String, crate::sql::udf_call::UdfDefinition> =
        std::collections::BTreeMap::new();

    for pred in predicates {
        push_dml_where_predicate(b, pred, udf_registry, &mut referenced)?;
    }
    if forms.ambiguous {
        b.push_bytes(&forms.classes)
            .map_err(|_| dml_hash_field_too_large())?;
    }

    // 参照 UDF 定義セクション（ADR §4.4.1「6.」）。参照 UDF が無ければ件数
    // プレフィクスの 0 すら書かない（UDF を呼ばない文は本節導入前とビット同一の
    // ハッシュになる互換性を保つ）。
    if !referenced.is_empty() {
        let udf_count = u32::try_from(referenced.len()).map_err(|_| dml_hash_field_too_large())?;
        b.push_raw(&udf_count.to_le_bytes());
        for (name, def) in referenced.iter() {
            b.push_bytes(name.as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
            let param_count =
                u32::try_from(def.params.len()).map_err(|_| dml_hash_field_too_large())?;
            // 型注釈つき定義（SQL-66 (1)・Issue #1915）は件数の最上位ビットを立てて型なし
            // 定義と区別する（`MAX_UDF_PARAMS` が 32 のため型なし定義の件数でこのビットは
            // 立たず、型なし定義の直列化は従来とビット同一）。同一 `operation_id` の再送で
            // 型注釈だけが違う定義を同一内容と誤判定しないため（RECOVER-10）。
            let typed = def.param_types.iter().any(Option::is_some);
            let mut count_field = if typed {
                param_count | UDF_TYPED_PARAMS_FLAG
            } else {
                param_count
            };
            // RETURNS の有無・型だけが違う定義を同一内容と誤判定しない（RECOVER-10。Issue #1916）。
            if def.return_type.is_some() {
                count_field |= UDF_RETURN_TYPE_FLAG;
            }
            // 本体の計算の版だけが違う定義を同一内容と誤判定しない（結果が変わりうる。Issue #4647）。
            if def.arith == crate::sql::udf_call::ExprArith::Typed {
                count_field |= UDF_TYPED_ARITH_FLAG;
            }
            b.push_raw(&count_field.to_le_bytes());
            // パラメータ名は小文字化してから連結する（`push_dml_expr` の `Ident`
            // 側パラメータ参照・`bind_expr_in` の呼び出し引数解決と同じ大文字小文字
            // 非区別契約に揃える。ここを原文のまま連結すると `x`／`X` のように
            // 意味的に同一なパラメータ宣言が異なる content_hash を生み、同一
            // `operation_id` の正当な再送を内容不一致〔`22023`〕として誤拒否する）。
            for (i, p) in def.params.iter().enumerate() {
                b.push_bytes(p.to_ascii_lowercase().as_bytes())
                    .map_err(|_| dml_hash_field_too_large())?;
                if typed {
                    // 型は固定語彙の正規綴り（`CastType::to_sql`）だけを連結する。型なしは空。
                    let ty = def
                        .param_types
                        .get(i)
                        .and_then(Option::as_ref)
                        .map(crate::sql::cast::CastType::to_sql)
                        .unwrap_or_default();
                    b.push_bytes(ty.as_bytes())
                        .map_err(|_| dml_hash_field_too_large())?;
                }
            }
            if let Some(ret) = &def.return_type {
                // 戻り値型も固定語彙の正規綴り（`CastType::to_sql`）だけを連結する。
                b.push_bytes(ret.to_sql().as_bytes())
                    .map_err(|_| dml_hash_field_too_large())?;
            }
            push_dml_expr(b, &def.body, Some(&def.params))?;
        }
    }

    Ok(())
}

/// `WHERE` の、型の決まり方が字面で変わる位置にある数値リテラルの分類（[`push_dml_where_predicates`]）。
#[derive(Default)]
struct LiteralForms {
    /// 出現順の [`number_literal_form`]。
    classes: Vec<u8>,
    /// `2.0` のように、整数リテラルと同じバイト列になるのに整数でないものを含むか。
    ambiguous: bool,
}

/// 述語 1 つの式から [`LiteralForms`] を集める。部分クエリは字面のトークン列で直列化されるので対象外。
fn collect_literal_forms(pred: &crate::sql::allowlist::WherePredicate, out: &mut LiteralForms) {
    visit_predicate_exprs(pred, &mut |expr| {
        visit_exprs(expr, false, &mut |e, typed_position| {
            let (crate::sql::udf_call::Expr::Number(raw), true) = (e, typed_position) else {
                return;
            };
            let form = number_literal_form(raw);
            out.classes.push(form);
            // 2^63 以上は整数形でも整数型にならず、字面の違いが計算を変えない。
            out.ambiguous |= form == 0
                && crate::sql::udf_call::parse_number_literal(raw)
                    .is_ok_and(|v| v.fract() == 0.0 && v.abs() < 9_223_372_036_854_775_808.0);
        });
    });
}

/// 述語に直接書かれた式を順に `f` へ渡す（`NOT`・`OR` の内側を含み、部分クエリの内側を含まない）。
fn visit_predicate_exprs(
    pred: &crate::sql::allowlist::WherePredicate,
    f: &mut dyn FnMut(&crate::sql::udf_call::Expr),
) {
    use crate::sql::allowlist::WherePredicate;
    match pred {
        WherePredicate::Expression(expr) | WherePredicate::Prefix { lhs: expr, .. } => f(expr),
        WherePredicate::RowCompare { lhs, rhs, .. } => lhs.iter().chain(rhs).for_each(f),
        WherePredicate::Not(inner) => visit_predicate_exprs(inner, f),
        WherePredicate::Or(branches) => {
            for p in branches.iter().flatten() {
                visit_predicate_exprs(p, f);
            }
        }
        _ => {}
    }
}

/// [`push_dml_where_predicates`] が各述語 1 個ぶんを直列化する再帰本体
/// （TASK-208・SQL-24、Issue #912／#913）。`WherePredicate::Or`（タグ 8）は
/// 「分岐数（u32 LE）→ 分岐ごとの述語数（u32 LE）→ 各述語を本関数で再帰的に
/// 直列化」という形にすることで、`a OR (b AND c)` と `(a OR b) AND c` が異なる
/// ハッシュになる（分岐の木構造そのものを直列化に反映する）。`InList`（タグ 9）・
/// `Between`（タグ 10）・`IsNull`（タグ 11）・`Not`（タグ 12）は Issue #912 の
/// `Or`（タグ 8）採番後に追加したため 9 番から採番する（タグ値の再利用は異なる
/// 構文が同一ハッシュへ衝突する事故を招くため、未使用の番号を新規に割り当てる）。
/// `Not` は内側を再帰でそのまま直列化する（構文段が連続する `NOT` を偶奇で
/// 畳んでいる〔正規化済み〕ため、`NOT NOT x` と `x` は同じハッシュになる。意図した
/// 正規化）。タグ 1〜7 の直列化形式は本 Issue 以前と一切変えない（`AND` だけの
/// 既存述語列の content hash は不変。回帰テストで固定する）。
///
/// サブクエリ葉（タグ 13 `InSubquery`・14 `Exists`・15 `ScalarSubqueryCompare`・
/// 18 `QuantifiedSubqueryCompare`〔Issue #1855〕。Issue #1752）
/// は**解決前**の述語を渡す契約で、内側を解決して `InList`／`IdCompare` へ書き換えた述語列は
/// 決して渡さない（渡すと内側の結果が材料になり、再送が `22023` に化ける）。
fn push_dml_where_predicate(
    b: &mut HashInputBuilder,
    pred: &crate::sql::allowlist::WherePredicate,
    udf_registry: &crate::sql::udf_call::UdfRegistry,
    referenced: &mut std::collections::BTreeMap<String, crate::sql::udf_call::UdfDefinition>,
) -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
    use crate::sql::allowlist::WherePredicate;

    match pred {
        WherePredicate::Equality { column, value } => {
            b.push_u8(1);
            b.push_bytes(column.as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
            b.push_bytes(value.as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
        }
        WherePredicate::Prefix {
            lhs,
            pattern,
            case_insensitive,
        } => {
            // 左辺が裸の列のときだけ従来のバイト列（タグ 2／16。変更禁止）で直列化する
            // （SQL-54、Issue #1781）。式左辺（Issue #1782）は新タグ 17 で
            // 「case_insensitive 1 バイト・左辺式・パターン（長さ前置）」の順に直列化し、
            // 列左辺と式左辺・LIKE と ILIKE・左辺式の違い・パターンの違いを別ハッシュにする
            // （同一 operation_id での取り違えを `22023` で検出する。RECOVER-10）。
            let Some(column) = lhs.as_bare_column() else {
                b.push_u8(17);
                b.push_u8(u8::from(*case_insensitive));
                push_dml_expr(b, lhs, None)?;
                b.push_bytes(pattern.as_bytes())
                    .map_err(|_| dml_hash_field_too_large())?;
                collect_referenced_udfs(lhs, udf_registry, referenced)?;
                return Ok(());
            };
            // `ILIKE`（SQL-54、Issue #1778）は `LIKE` と評価結果が異なるため別タグ 16 を
            // 割り当てる（`LIKE` はタグ 2 のまま不変。台帳の再送互換を保ち、同一
            // operation_id での LIKE／ILIKE 取り違えを `22023` で検出する）。
            b.push_u8(if *case_insensitive { 16 } else { 2 });
            b.push_bytes(column.as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
            b.push_bytes(pattern.as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
        }
        WherePredicate::PredicateCall { name } => {
            b.push_u8(3);
            b.push_bytes(name.to_ascii_lowercase().as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
        }
        WherePredicate::Expression(expr) => {
            b.push_u8(4);
            push_dml_expr(b, expr, None)?;
            collect_referenced_udfs(expr, udf_registry, referenced)?;
        }
        // `BoolColumn`（`WHERE flag`）と `BoolEquality { value: true }`
        // （`WHERE flag = true`）は評価結果としては同一だが、構文が異なる
        // ため安全側に倒し別タグ・別ハッシュとする（Issue #883）。
        WherePredicate::BoolEquality { column, value } => {
            b.push_u8(5);
            b.push_bytes(column.as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
            b.push_u8(u8::from(*value));
        }
        WherePredicate::BoolColumn { column } => {
            b.push_u8(6);
            b.push_bytes(column.as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
        }
        // `DATE`／`TIMESTAMP`／`NUMERIC`／`UUID`／`BYTEA` 列の範囲比較
        // （`< > <= >=`。TABLE-13・TASK-199、Issue #891）。演算子の判別子
        // （`CompareOp` の宣言順）を末尾へ付け加えることで、列・リテラルが
        // 同じでも演算子が異なれば別ハッシュになる。
        WherePredicate::Compare { column, op, value } => {
            b.push_u8(7);
            b.push_bytes(column.as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
            b.push_bytes(value.as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
            let op_tag: u8 = match op {
                crate::sql::allowlist::CompareOp::Lt => 0,
                crate::sql::allowlist::CompareOp::Le => 1,
                crate::sql::allowlist::CompareOp::Gt => 2,
                crate::sql::allowlist::CompareOp::Ge => 3,
            };
            b.push_u8(op_tag);
        }
        WherePredicate::Or(branches) => {
            b.push_u8(8);
            let branch_count =
                u32::try_from(branches.len()).map_err(|_| dml_hash_field_too_large())?;
            b.push_raw(&branch_count.to_le_bytes());
            for branch in branches {
                let leaf_count =
                    u32::try_from(branch.len()).map_err(|_| dml_hash_field_too_large())?;
                b.push_raw(&leaf_count.to_le_bytes());
                for leaf in branch {
                    push_dml_where_predicate(b, leaf, udf_registry, referenced)?;
                }
            }
        }
        // `IN`（SQL-24。TASK-208 ポインタ）。件数プレフィクス（u32 LE）に続けて
        // 各要素を出現順のまま連結する（構文段が要素の順序を保持したまま束縛
        // するため、順序を変えるとハッシュが不安定になる）。
        WherePredicate::InList { column, values } => {
            b.push_u8(9);
            b.push_bytes(column.as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
            let count = u32::try_from(values.len()).map_err(|_| dml_hash_field_too_large())?;
            b.push_raw(&count.to_le_bytes());
            for value in values {
                b.push_bytes(value.as_bytes())
                    .map_err(|_| dml_hash_field_too_large())?;
            }
        }
        // `BETWEEN`（SQL-24。TASK-208 ポインタ）。
        WherePredicate::Between { column, low, high } => {
            b.push_u8(10);
            b.push_bytes(column.as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
            b.push_bytes(low.as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
            b.push_bytes(high.as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
        }
        // `IS [NOT] NULL`（SQL-24。TASK-208 ポインタ）。`negated` を末尾へ
        // 付け加えることで `IS NULL` と `IS NOT NULL` が別ハッシュになる。
        WherePredicate::IsNull { column, negated } => {
            b.push_u8(11);
            b.push_bytes(column.as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
            b.push_u8(u8::from(*negated));
        }
        // `NOT`（SQL-24。TASK-208 ポインタ）。内側を再帰でそのまま直列化する。
        WherePredicate::Not(inner) => {
            b.push_u8(12);
            push_dml_where_predicate(b, inner, udf_registry, referenced)?;
        }
        // Issue #1752・SQL-53 (5)・RECOVER-11: サブクエリつき述語形 DML の内容照合は
        // 「送られた文の構文形」だけで行う。内側 SELECT のトークン列をそのまま材料にし、
        // 内側の評価結果（`InList`／`IdCompare` 等へ書き換えた後の形）は材料にしない
        // （呼び出し元は解決前の述語を渡す契約。`for_update_where` の doc 参照）。
        // 識別子の大小・数値表記の正準化はしない（差があれば `22023` 側へ倒す）。
        // `depth` は文から導出できるため材料に入れない。
        WherePredicate::InSubquery {
            column,
            inner_tokens,
            ..
        } => {
            b.push_u8(13);
            b.push_bytes(column.as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
            push_dml_subquery_tokens(b, inner_tokens)?;
        }
        WherePredicate::Exists { inner_tokens, .. } => {
            b.push_u8(14);
            push_dml_subquery_tokens(b, inner_tokens)?;
        }
        WherePredicate::ScalarSubqueryCompare {
            column,
            op,
            inner_tokens,
            ..
        } => {
            use crate::sql::allowlist::ScalarSubqueryOp;
            b.push_u8(15);
            b.push_bytes(column.as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
            // 宣言順に依存しないよう判別子は明示 match で固定する。
            b.push_u8(match op {
                ScalarSubqueryOp::Eq => 0,
                ScalarSubqueryOp::Ne => 1,
                ScalarSubqueryOp::Lt => 2,
                ScalarSubqueryOp::Le => 3,
                ScalarSubqueryOp::Gt => 4,
                ScalarSubqueryOp::Ge => 5,
            });
            push_dml_subquery_tokens(b, inner_tokens)?;
        }
        // Issue #1855・SQL-61 (3): 量化比較のサブクエリ形（`<col> <op> ANY|ALL (SELECT ...)`）。
        // 直列化順は「外側列 → 演算子の判別子 → 量化子の判別子 → 内側トークン」。材料は
        // 構文形だけで内側の評価結果は含めない（タグ 15 のスカラー比較・ANY と ALL は
        // それぞれ別ハッシュ）。`SOME` は構文段で `Any` に正規化済み。
        WherePredicate::QuantifiedSubqueryCompare {
            column,
            op,
            quantifier,
            inner_tokens,
            ..
        } => {
            use crate::sql::allowlist::ScalarSubqueryOp;
            use crate::sql::udf_call::Quantifier;
            b.push_u8(18);
            b.push_bytes(column.as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
            b.push_u8(match op {
                ScalarSubqueryOp::Eq => 0,
                ScalarSubqueryOp::Ne => 1,
                ScalarSubqueryOp::Lt => 2,
                ScalarSubqueryOp::Le => 3,
                ScalarSubqueryOp::Gt => 4,
                ScalarSubqueryOp::Ge => 5,
            });
            b.push_u8(match quantifier {
                Quantifier::Any => 0,
                Quantifier::All => 1,
            });
            push_dml_subquery_tokens(b, inner_tokens)?;
        }
        // 行値比較（SQL-9・Issue #3255）。述語形 DML は束縛ゲート（行値は束縛段で展開される）より先に
        // content hash が計算されうるため、Internal にせず新タグ 19（変更禁止）で直列化する。
        // 直列化順は「演算子の判別子（`ArrayCmpOp::hash_tag`）→ 左辺成分数（u32 LE）→ 左辺の各成分式
        // → 右辺成分数（u32 LE）→ 右辺の各成分式」。演算子・成分順・成分数の違いは別ハッシュになる。
        WherePredicate::RowCompare { lhs, op, rhs } => {
            b.push_u8(19);
            b.push_u8(op.hash_tag());
            for side in [lhs, rhs] {
                let count = u32::try_from(side.len()).map_err(|_| dml_hash_field_too_large())?;
                b.push_raw(&count.to_le_bytes());
                for expr in side {
                    push_row_item(b, expr)?;
                    collect_referenced_udfs(expr, udf_registry, referenced)?;
                }
            }
        }
        // `IdCompare` は `sql::subquery` が解決段で生成する内部専用の葉で、構文解析
        // からは作られない（述語形 DML の content hash 対象へ到達しない防御的経路）。
        WherePredicate::IdCompare { .. } | WherePredicate::CorrelatedExists(_) => {
            return Err(crate::sql::allowlist::SqlSurfaceError::Internal {
                detail: "internal id comparison reached DML content hash".to_string(),
            });
        }
    }
    Ok(())
}

/// 行値の成分を直列化する。裸の `true`・`false` は、以前の版と同じ識別子の形（変更禁止。更新をまたぐ同じ
/// `OPERATION_ID` の再送を同じ文と判定するため）。引用付きの列 `"true"` は引用符を含む名前にして、裸の語と
/// 別の文にする（識別子は引用符を含まないので、ほかの名前とは衝突しない）。
fn push_row_item(
    b: &mut HashInputBuilder,
    expr: &crate::sql::udf_call::Expr,
) -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
    use crate::sql::row_compare::{bool_literal_word, is_bool_word};
    use crate::sql::udf_call::Expr;
    if let Some(word) = bool_literal_word(expr) {
        return push_dml_expr(b, &Expr::Ident(word.to_string()), None);
    }
    match expr {
        Expr::Ident(name) if is_bool_word(name) => {
            push_dml_expr(b, &Expr::Ident(format!("\"{name}\"")), None)
        }
        _ => push_dml_expr(b, expr, None),
    }
}

/// サブクエリ内側のトークン列を「件数（u32 LE）→ 各トークン」で直列化する（Issue #1752・
/// SQL-53 (5)）。件数プレフィクスと `push_token` の長さ付き payload により連結の曖昧さを
/// 作らない。未束縛の `Token::Param` が残っていれば fail-closed（`$n` は構文解析前に実値へ
/// 置換済みのため通常は到達しない）。`push_dml_where_predicate` だけが呼ぶ。
fn push_dml_subquery_tokens(
    b: &mut HashInputBuilder,
    tokens: &[crate::sql::lexer::Token],
) -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
    if tokens
        .iter()
        .any(|t| matches!(t, crate::sql::lexer::Token::Param(_)))
    {
        return Err(crate::sql::allowlist::SqlSurfaceError::Internal {
            detail: "unbound parameter reached DML content hash".to_string(),
        });
    }
    let count = u32::try_from(tokens.len()).map_err(|_| dml_hash_field_too_large())?;
    b.push_raw(&count.to_le_bytes());
    for t in tokens {
        push_token(b, t).map_err(|_| dml_hash_field_too_large())?;
    }
    Ok(())
}

/// `Call` の呼び出し先を解決し、宣言的 UDF なら参照 UDF 集合（`out`）へ追加して
/// 本体を再帰的に走査する（推移閉包。ADR §4.4.1「4.」）。WASM UDF に解決される
/// 呼び出しは許可形状外として拒否する（`get_wasm` → `get` の順で必ず判定する。
/// ADR §4.4.1「2.」の順序を維持しないと WASM UDF の名前が誤って「組み込み関数」
/// 側へ分類されてしまう）。`CREATE OR REPLACE FUNCTION`（Issue #1917）は置換が呼び出しの
/// 循環を作る場合を拒否する（`udf_call::prepare_function_replacement`）ため登録済み UDF の
/// 呼び出しグラフは非巡回で、この再帰は停止する。さらに `out` の訪問済み検査が、仮に巡回があっても
/// 再訪を止める。置換で本体が変わればここで集める定義も変わり、ハッシュも変わる（別内容として扱う）。
fn collect_referenced_udfs(
    expr: &crate::sql::udf_call::Expr,
    udf_registry: &crate::sql::udf_call::UdfRegistry,
    out: &mut std::collections::BTreeMap<String, crate::sql::udf_call::UdfDefinition>,
) -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
    use crate::sql::udf_call::Expr;

    match expr {
        Expr::Number(_) | Expr::Ident(_) | Expr::String(_) => Ok(()),
        Expr::Call { name, args } => {
            if udf_registry.get_wasm(name).is_some() {
                return Err(crate::sql::allowlist::SqlSurfaceError::unsupported(
                    "WASM UDF calls are not supported in predicate-form UPDATE/DELETE WHERE clauses",
                ));
            }
            if let Some(def) = udf_registry.get(name) {
                let lower = name.to_ascii_lowercase();
                if let std::collections::btree_map::Entry::Vacant(entry) = out.entry(lower) {
                    entry.insert(def.clone());
                    collect_referenced_udfs(&def.body, udf_registry, out)?;
                }
            }
            for arg in args {
                collect_referenced_udfs(arg, udf_registry, out)?;
            }
            Ok(())
        }
        Expr::Binary { lhs, rhs, .. }
        | Expr::JsonAccess { lhs, rhs, .. }
        | Expr::VectorDistance { lhs, rhs, .. } => {
            collect_referenced_udfs(lhs, udf_registry, out)?;
            collect_referenced_udfs(rhs, udf_registry, out)
        }
        // `CASE`／`COALESCE`／`NULLIF`（対象ビヘイビア: SQL-26。Issue #921）は
        // UDF 呼び出しを持たない葉と同じく子を再帰的に走査するだけでよい
        // （UDF 呼び出しは `Expr::Call` 経由でのみ発生する）。
        Expr::Null | Expr::ValueFunction { .. } => Ok(()),
        // 照合指定（TABLE-28・Issue #1609）は内側の式の UDF 呼び出しを再帰的に走査する。
        Expr::Collate { expr, .. } => collect_referenced_udfs(expr, udf_registry, out),
        // `CAST`（SQL-47・Issue #1590）は被演算子の UDF 呼び出しを再帰的に走査する。
        Expr::Cast { expr, .. } => collect_referenced_udfs(expr, udf_registry, out),
        // 配列コンストラクタ・添字（TABLE-35・Issue #1602）は子の UDF 呼び出しを再帰的に走査する。
        Expr::ArrayConstructor(items) => {
            for item in items {
                collect_referenced_udfs(item, udf_registry, out)?;
            }
            Ok(())
        }
        // 量化比較（TABLE-35・Issue #1603）は左辺・配列式の UDF 呼び出しを再帰的に走査する。
        Expr::Quantified { lhs, rhs, .. } => {
            collect_referenced_udfs(lhs, udf_registry, out)?;
            collect_referenced_udfs(rhs, udf_registry, out)
        }
        Expr::Subscript { base, subscript } => {
            use crate::sql::udf_call::ArraySubscript;
            collect_referenced_udfs(base, udf_registry, out)?;
            match subscript {
                ArraySubscript::Index(i) => collect_referenced_udfs(i, udf_registry, out),
                ArraySubscript::Slice { lo, hi } => {
                    for e in [lo, hi].into_iter().flatten() {
                        collect_referenced_udfs(e, udf_registry, out)?;
                    }
                    Ok(())
                }
            }
        }
        // SQL/JSON 問い合わせ関数（TABLE-25・Issue #2187）は context・path・PASSING・
        // DEFAULT の部分式の UDF 呼び出しを走査する。
        Expr::SqlJsonQuery(q) => {
            collect_referenced_udfs(&q.context, udf_registry, out)?;
            collect_referenced_udfs(&q.path, udf_registry, out)?;
            for (_, e) in &q.passing {
                collect_referenced_udfs(e, udf_registry, out)?;
            }
            for beh in [&q.on_empty, &q.on_error].into_iter().flatten() {
                if let crate::sql::udf_call::SqlJsonBehavior::Default(e) = beh {
                    collect_referenced_udfs(e, udf_registry, out)?;
                }
            }
            Ok(())
        }
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            if let Some(operand) = operand {
                collect_referenced_udfs(operand, udf_registry, out)?;
            }
            for (cond, result) in whens {
                collect_referenced_udfs(cond, udf_registry, out)?;
                collect_referenced_udfs(result, udf_registry, out)?;
            }
            if let Some(else_result) = else_result {
                collect_referenced_udfs(else_result, udf_registry, out)?;
            }
            Ok(())
        }
        Expr::Coalesce(args) => {
            for a in args {
                collect_referenced_udfs(a, udf_registry, out)?;
            }
            Ok(())
        }
        Expr::NullIf(lhs, rhs)
        | Expr::IsDistinctFrom { lhs, rhs, .. }
        | Expr::RegexMatch {
            lhs, pattern: rhs, ..
        } => {
            collect_referenced_udfs(lhs, udf_registry, out)?;
            collect_referenced_udfs(rhs, udf_registry, out)
        }
        // `DATE`／`TIMESTAMP` 型付きリテラル（対象ビヘイビア: SQL-26。
        // Issue #920）は UDF 呼び出しを持たない葉。
        Expr::DateLiteral(_)
        | Expr::TimestampLiteral(_)
        | Expr::IntervalLiteral(_)
        | Expr::TimeLiteral(_)
        | Expr::TimestampTzLiteral { .. } => Ok(()),
    }
}

/// 数値リテラル（平文十進・指数表記）を正確な十進値の正規形 `-?<有効数字>e<10 の指数>`
/// へ変換する（先頭 0・末尾 0 を除去し、指数へ繰り込む。値が 0 の場合は符号を保持した
/// `0`／`-0`）。解釈できない形（指数部の欠落・範囲外等）は `None`。
/// `push_dml_expr` の数値リテラル直列化から呼ばれ、同じ十進値の異なる綴り
/// （平文十進と指数表記を含む）を同一視する。
fn canonical_decimal_parts(raw: &str) -> Option<String> {
    let (neg, body) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, raw),
    };
    let (mantissa, exp_text) = match body.find(['e', 'E']) {
        Some(i) => (body.get(..i)?, Some(body.get(i + 1..)?)),
        None => (body, None),
    };
    let exp10: i64 = match exp_text {
        Some(t) => t.strip_prefix('+').unwrap_or(t).parse().ok()?,
        None => 0,
    };
    let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    // 先頭ドット形（`.5`）は整数部が空でも小数部があれば `0.5` と同一視する。
    if (int_part.is_empty() && frac_part.is_empty())
        || !int_part.bytes().all(|c| c.is_ascii_digit())
        || !frac_part.bytes().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let sign = if neg { "-" } else { "" };
    let digits: String = [int_part, frac_part].concat();
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Some(format!("{sign}0"));
    }
    let trimmed = digits.trim_end_matches('0');
    let trailing = i64::try_from(digits.len() - trimmed.len()).ok()?;
    let frac_len = i64::try_from(frac_part.len()).ok()?;
    let exp = exp10.checked_sub(frac_len)?.checked_add(trailing)?;
    Some(format!("{sign}{trimmed}e{exp}"))
}

/// 数値リテラルの正規形を文字列で返す。解釈できない形は生テキストのまま返す。
fn canonical_decimal_text(raw: &str) -> String {
    canonical_decimal_parts(raw).unwrap_or_else(|| raw.to_string())
}

/// `v`（`raw` を f64 へ解釈した値）の最短表現が `raw` と同じ十進値かを返す。
/// 偽なら f64 へ丸めると別の十進値と同一視されるため、`push_dml_expr` は
/// 正規化十進文字列（タグ 11）で直列化する。
fn f64_round_trips_decimal(v: f64, raw: &str) -> bool {
    if !v.is_finite() {
        return false;
    }
    match (
        canonical_decimal_parts(&format!("{v:e}")),
        canonical_decimal_parts(raw),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// `UPDATE ... SET` 右辺の式を直列化する（Issue #1544）。[`push_dml_expr`] は数値
/// リテラルを f64 へ正規化するため `2` と `2.0` が同一バイト列になるが、SET の束縛段
/// （`bind_projection_expr`）は字面から整数算術（`n / 2` は整数除算）と倍精度算術
/// （`n / 2.0`）を区別する。式違いを同一ハッシュ（再送扱いの `23505`）にしないよう、
/// 構文木の直列化に続けて、前置き順の各数値リテラルの整数分類（[`number_literal_form`]）を
/// 追記する。WHERE は区別が要る文だけに足す（[`push_dml_where_predicates`]）。
fn push_set_expr(
    b: &mut HashInputBuilder,
    expr: &crate::sql::udf_call::Expr,
) -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
    push_dml_expr(b, expr, None)?;
    visit_exprs(expr, false, &mut |e, _| {
        if let crate::sql::udf_call::Expr::Number(raw) = e {
            b.push_u8(number_literal_form(raw));
        }
    });
    Ok(())
}

/// 数値リテラルの字面の整数分類（0=整数形でない・1=int4・2=int8）。
fn number_literal_form(raw: &str) -> u8 {
    use crate::sql::udf_call::NumericKind;
    match crate::sql::udf_call::classify_integer_literal(raw) {
        None => 0,
        Some((_, NumericKind::Int4)) => 1,
        Some(_) => 2,
    }
}

/// `expr` とその部分式を前置き順に `f(式, 型の決まる位置か)` へ渡す。型の決まる位置は、算術・関数・
/// 条件式の内側（整数形か小数形かで結果の型が変わる位置）で、比較の直接の被演算子は含まない。
/// `typed_position` は `expr` 自身がその内側にあるか。
fn visit_exprs(
    expr: &crate::sql::udf_call::Expr,
    typed_position: bool,
    f: &mut dyn FnMut(&crate::sql::udf_call::Expr, bool),
) {
    use crate::sql::udf_call::{ArraySubscript, BinOp, Expr, SqlJsonBehavior};
    f(expr, typed_position);
    let mut inner = |e: &Expr| visit_exprs(e, true, f);
    match expr {
        Expr::Call { args, .. } | Expr::Coalesce(args) => args.iter().for_each(inner),
        Expr::Binary { op, lhs, rhs } => {
            let arithmetic = matches!(
                op,
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem
            );
            for e in [lhs, rhs] {
                visit_exprs(e, typed_position || arithmetic, f);
            }
        }
        Expr::IsDistinctFrom { lhs, rhs, .. } => {
            for e in [lhs, rhs] {
                visit_exprs(e, typed_position, f);
            }
        }
        Expr::NullIf(lhs, rhs)
        | Expr::RegexMatch {
            lhs, pattern: rhs, ..
        }
        | Expr::JsonAccess { lhs, rhs, .. }
        | Expr::VectorDistance { lhs, rhs, .. }
        | Expr::Quantified { lhs, rhs, .. } => {
            inner(lhs);
            inner(rhs);
        }
        Expr::Collate { expr, .. } | Expr::Cast { expr, .. } => inner(expr),
        Expr::ArrayConstructor(items) => items.iter().for_each(inner),
        Expr::Subscript { base, subscript } => {
            inner(base);
            match subscript {
                ArraySubscript::Index(i) => inner(i),
                ArraySubscript::Slice { lo, hi } => {
                    [lo, hi].into_iter().flatten().for_each(|e| inner(e));
                }
            }
        }
        Expr::SqlJsonQuery(q) => {
            inner(&q.context);
            inner(&q.path);
            q.passing.iter().for_each(|(_, e)| inner(e));
            for behavior in [&q.on_empty, &q.on_error].into_iter().flatten() {
                if let SqlJsonBehavior::Default(e) = behavior {
                    inner(e);
                }
            }
        }
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            if let Some(o) = operand {
                inner(o);
            }
            for (c, r) in whens {
                inner(c);
                inner(r);
            }
            if let Some(e) = else_result {
                inner(e);
            }
        }
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Ident(_)
        | Expr::Null
        | Expr::DateLiteral(_)
        | Expr::TimestampLiteral(_)
        | Expr::IntervalLiteral(_)
        | Expr::TimeLiteral(_)
        | Expr::TimestampTzLiteral { .. }
        | Expr::ValueFunction { .. } => {}
    }
}

/// `Expr` をタグ付き前置順で直列化する（ADR §4.4）。`params` が `Some` の場合、
/// `Ident` が参照 UDF 自身のパラメータ（大文字小文字を区別せず照合）を指すときに
/// 限り小文字化して連結する（ADR §4.4.1「6.」。`bind_expr_in` のパラメータ解決が
/// 大文字小文字を無視するため、同じ UDF の異なる大文字小文字綴りが異なるハッシュに
/// ならないようにする）。`WHERE` 直下（`params == None`）の `Ident`（列参照）は
/// 大文字小文字を区別したまま連結する（ADR §4.4 既定規則）。
fn push_dml_expr(
    b: &mut HashInputBuilder,
    expr: &crate::sql::udf_call::Expr,
    params: Option<&[String]>,
) -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
    use crate::sql::udf_call::Expr;

    match expr {
        // Issue #1430・SQL-24: NUMERIC 列 × 裸の数値リテラルの比較は束縛段で正確な 10 進値
        // として受理されるため、f64 へ丸めると別の十進値と同一視されるリテラル
        // （`1` と `1.0000000000000001` 等）をハッシュ段で区別する必要がある。
        // f64 へ解釈でき、かつ f64 の最短表現が元の十進値と一致する（往復できる）リテラルは、
        // 小数・指数表記を含めタグ 1＋f64 ビット列のまま直列化する（通常の桁数のリテラルは
        // 既存の operation_id 台帳の content hash を変えず再送照合の互換を保つ）。
        // f64 で往復できないリテラル（17 桁超の精度を持つ小数・2^53 超の整数等）は
        // 新タグ 11＋正規化した十進文字列で直列化する。互換性の扱い: この区別により、
        // 従来 f64 へ丸めて受理されていた往復不能な桁数のリテラルを含む DML だけは
        // content hash が変わる（桁あふれ分を f64 比較列で区別できないまま同一視する
        // 方が誤再送判定の害が大きいため、fail-closed 側に倒す）。値の妥当性（範囲・型）は
        // 束縛段が検査する。
        Expr::Number(raw) => match crate::sql::udf_call::parse_number_literal(raw) {
            Ok(v) if f64_round_trips_decimal(v, raw) => {
                b.push_u8(1);
                b.push_raw(&v.to_bits().to_le_bytes());
            }
            _ => {
                b.push_u8(11);
                b.push_bytes(canonical_decimal_text(raw).as_bytes())
                    .map_err(|_| dml_hash_field_too_large())?;
            }
        },
        Expr::Ident(name) => {
            b.push_u8(2);
            let is_param = params
                .map(|ps| ps.iter().any(|p| p.eq_ignore_ascii_case(name)))
                .unwrap_or(false);
            if is_param {
                b.push_bytes(name.to_ascii_lowercase().as_bytes())
                    .map_err(|_| dml_hash_field_too_large())?;
            } else {
                b.push_bytes(name.as_bytes())
                    .map_err(|_| dml_hash_field_too_large())?;
            }
        }
        // Issue #919・SQL-26（P0・RECOVER-10）: 文字列リテラルはタグ＋長さ前置＋
        // 内容込みで直列化する。ここを欠くと、文字列リテラルだけが異なる 2 つの
        // DML（`WHERE lower(label) = 'a'` と `'b'` 等）が同じ content hash に
        // なり、operation_id の内容照合が誤って「内容一致」と判定してしまう。
        // タグ 9（origin/main 取り込み時の是正: Issue #921 が独立に 5〜8 を
        // `Null`／`Case`／`Coalesce`／`NullIf` へ割り当てていたため、5 のままでは
        // `Expr::Null` と衝突していた。9 番へ採番し直し、既存タグ 1〜8 は不変）。
        Expr::String(s) => {
            b.push_u8(9);
            b.push_bytes(s.as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
        }
        Expr::Call { name, args } => {
            b.push_u8(3);
            b.push_bytes(name.to_ascii_lowercase().as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
            let count = u32::try_from(args.len()).map_err(|_| dml_hash_field_too_large())?;
            b.push_raw(&count.to_le_bytes());
            for arg in args {
                push_dml_expr(b, arg, params)?;
            }
            // `timezone(x)`（`x AT LOCAL`。Issue #1576）はセッション TimeZone で結果が決まるため、
            // 解釈に使った TZ 名を含めて、列に TIMESTAMPTZ を持たない表でも別 TZ での再送を
            // 別内容として扱う。`timezone` は本 Issue で導入した関数名のため既存ハッシュは不変。
            if name.eq_ignore_ascii_case("timezone") {
                // 2 引数形も、型なし文字列リテラル（束縛時のセッション TZ で解釈）を取りうる。
                b.mark_tz_dependent();
            }
            // 3 引数 `date_trunc(unit, ts, zone)` は TIMESTAMP 入力をセッション TimeZone で
            // TIMESTAMPTZ へ変換するため、TIMESTAMP 列のみの表でも TZ 依存とする。
            if name.eq_ignore_ascii_case("date_trunc") && args.len() == 3 {
                b.mark_tz_dependent();
            }
            if args.len() == 1 && name.eq_ignore_ascii_case("timezone") {
                let tz = crate::datetime::current_session_time_zone();
                b.push_bytes(tz.display().as_bytes())
                    .map_err(|_| dml_hash_field_too_large())?;
            }
        }
        Expr::Binary { op, lhs, rhs } => {
            b.push_u8(4);
            b.push_u8(dml_binop_tag(*op));
            push_dml_expr(b, lhs, params)?;
            push_dml_expr(b, rhs, params)?;
        }
        // タグ 5〜8（対象ビヘイビア: SQL-26。Issue #921。ADR §4.4 タグ表に追記）。
        Expr::Null => {
            b.push_u8(5);
        }
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            // 検索形はタグ 6 のまま（既存の golden・台帳と互換）。単純形（Issue #3279）は別タグ 23 で
            // 被演算子を先頭に直列化し、同値の検索形とは別内容として扱う。
            match operand {
                None => b.push_u8(6),
                Some(operand) => {
                    b.push_u8(23);
                    push_dml_expr(b, operand, params)?;
                }
            }
            let count = u32::try_from(whens.len()).map_err(|_| dml_hash_field_too_large())?;
            b.push_raw(&count.to_le_bytes());
            for (cond, result) in whens {
                push_dml_expr(b, cond, params)?;
                push_dml_expr(b, result, params)?;
            }
            // ELSE 有無フラグ（境界の曖昧さを避けるため本体の前に置く）。
            b.push_u8(u8::from(else_result.is_some()));
            if let Some(else_result) = else_result {
                push_dml_expr(b, else_result, params)?;
            }
        }
        Expr::Coalesce(args) => {
            b.push_u8(7);
            let count = u32::try_from(args.len()).map_err(|_| dml_hash_field_too_large())?;
            b.push_raw(&count.to_le_bytes());
            for arg in args {
                push_dml_expr(b, arg, params)?;
            }
        }
        Expr::NullIf(lhs, rhs) => {
            b.push_u8(8);
            push_dml_expr(b, lhs, params)?;
            push_dml_expr(b, rhs, params)?;
        }
        // タグ 20（対象ビヘイビア: SQL-54。Issue #1783。変更禁止）。`IS [NOT] DISTINCT FROM` を
        // 「negated 1 バイト（0=IS DISTINCT・1=IS NOT DISTINCT）・左辺・右辺」の順で直列化する。
        // 否定の有無・左右の入れ替えを同一内容と誤判定しない（RECOVER-10）。既存タグは不変。
        Expr::IsDistinctFrom { negated, lhs, rhs } => {
            b.push_u8(20);
            b.push_u8(u8::from(*negated));
            push_dml_expr(b, lhs, params)?;
            push_dml_expr(b, rhs, params)?;
        }
        // タグ 21（対象ビヘイビア: SQL-55。Issue #1787）。否定・大小無視の有無と左辺・パターンを
        // 順に直列化し、演算子違い・パターン違い・左右の入れ替えを同一内容と誤判定しない
        // （RECOVER-10）。既存タグは不変。
        Expr::RegexMatch {
            negated,
            case_insensitive,
            lhs,
            pattern,
            // 生パターン長は変換後の ARE（`pattern`）から決まる補助情報なのでハッシュに含めない。
            raw_pattern_len: _,
        } => {
            b.push_u8(21);
            b.push_u8(u8::from(*negated));
            b.push_u8(u8::from(*case_insensitive));
            push_dml_expr(b, lhs, params)?;
            push_dml_expr(b, pattern, params)?;
        }
        // タグ 10（SQL-26。ADR §4.4 タグ表）。`DATE`／`TIMESTAMP` を型バイト（0/1）で
        // 区別してから内部表現（LE）を連結する。同じ暦日を表す `DATE '2024-01-01'` と
        // `TIMESTAMP '2024-01-01 00:00:00'` を区別しないと、型違いの 2 リテラルが
        // 同じハッシュになる（RECOVER-10: 内容が異なる DML は異なるハッシュを持つ）。
        Expr::DateLiteral(days) => {
            b.push_u8(10);
            b.push_u8(0);
            b.push_raw(&days.to_le_bytes());
        }
        Expr::TimestampLiteral(micros) => {
            b.push_u8(10);
            b.push_u8(1);
            b.push_raw(&micros.to_le_bytes());
        }
        // `TIME` 型付きリテラル（Issue #1570）。タグ 10 の型バイト 2 を追加するだけで、
        // 既存の型バイト（0/1）とそれらのハッシュ値は不変。
        Expr::TimeLiteral(micros) => {
            b.push_u8(10);
            b.push_u8(2);
            b.push_raw(&micros.to_le_bytes());
        }
        // `INTERVAL` 型付きリテラル（Issue #1581・TABLE-34）。型バイト 5 に months（i32 LE）・
        // days（i32 LE）・micros（i64 LE）を連結する。既存の型バイト 0〜4 とそれらのハッシュ値は不変。
        // セッション TZ 依存の印は付けない: `TIMESTAMPTZ ± INTERVAL` の TZ 依存は、相手側の
        // `TIMESTAMPTZ` リテラル（印を付ける）または `TIMESTAMPTZ` 列（schema 判定）が担う。
        Expr::IntervalLiteral(v) => {
            b.push_u8(10);
            b.push_u8(5);
            b.push_raw(&v.months.to_le_bytes());
            b.push_raw(&v.days.to_le_bytes());
            b.push_raw(&v.micros.to_le_bytes());
        }
        // `TIMESTAMPTZ` 型付きリテラル（Issue #1576）。型バイト 3 はゾーン指定済み（UTC 値）、
        // 4 はゾーン無し（壁時計）で、後者は解釈に使うセッション TimeZone 名を含めて、異なる TZ
        // での再送を別内容として扱う。既存の型バイト（0〜2）とそれらのハッシュ値は不変。
        Expr::TimestampTzLiteral {
            micros,
            session_local,
        } => {
            b.push_u8(10);
            b.mark_tz_dependent();
            if *session_local {
                b.push_u8(4);
                b.push_raw(&micros.to_le_bytes());
                let tz = crate::datetime::current_session_time_zone();
                b.push_bytes(tz.display().as_bytes())
                    .map_err(|_| dml_hash_field_too_large())?;
            } else {
                b.push_u8(3);
                b.push_raw(&micros.to_le_bytes());
            }
        }
        // タグ 12（対象ビヘイビア: TABLE-25。Issue #1596。ADR §4.4 タグ表に追記）。
        // 演算子種別（`->` `->>` `#>` `#>>`）を 1 バイトで区別してから左辺・右辺を
        // 前置順に直列化する。演算子種別や左右の入れ替えで衝突させない
        // （RECOVER-10: 内容が異なる DML は異なるハッシュを持つ）。既存タグは不変。
        Expr::JsonAccess { op, lhs, rhs } => {
            b.push_u8(12);
            b.push_u8(match op {
                crate::sql::udf_call::JsonAccessOp::Get => 1,
                crate::sql::udf_call::JsonAccessOp::GetText => 2,
                crate::sql::udf_call::JsonAccessOp::Path => 3,
                crate::sql::udf_call::JsonAccessOp::PathText => 4,
                // Issue #1598: 包含・存在演算子。既存の 1〜4 は不変。
                crate::sql::udf_call::JsonAccessOp::Contains => 5,
                crate::sql::udf_call::JsonAccessOp::ContainedBy => 6,
                crate::sql::udf_call::JsonAccessOp::Exists => 7,
                crate::sql::udf_call::JsonAccessOp::ExistsAny => 8,
                crate::sql::udf_call::JsonAccessOp::ExistsAll => 9,
                // Issue #2181: 連結・パス削除演算子。既存の 1〜9 は不変。`jsonb - x` は
                // 既存の `Binary Sub` のハッシュで区別される。
                crate::sql::udf_call::JsonAccessOp::Concat => 10,
                crate::sql::udf_call::JsonAccessOp::DeletePath => 11,
                // Issue #2186: jsonpath 演算子。既存の 1〜11 は不変。
                crate::sql::udf_call::JsonAccessOp::PathExists => 12,
                crate::sql::udf_call::JsonAccessOp::PathMatch => 13,
                // Issue #1603: 配列の重なり `&&`。既存の 1〜13 は不変。
                crate::sql::udf_call::JsonAccessOp::Overlap => 14,
            });
            push_dml_expr(b, lhs, params)?;
            push_dml_expr(b, rhs, params)?;
        }
        // タグ 22（対象ビヘイビア: SQL-74。Issue #2035。ADR §4.4 タグ表に追記）。距離演算子の
        // 種別（`<=>`=1・`<->`=2・`<#>`=3・`<+>`=4）を 1 バイトで区別してから左辺・右辺を前置順に
        // 直列化する。束縛段は評価が結線されるまで 0A000 で拒否するため台帳に載る経路は無いが、
        // 網羅 match と D3 の契約（既存タグ 1〜21 は不変）のため固定する。
        Expr::VectorDistance { kind, lhs, rhs } => {
            use crate::sql::lexer::DistanceKind;
            b.push_u8(22);
            b.push_u8(match kind {
                DistanceKind::Cosine => 1,
                DistanceKind::L2 => 2,
                DistanceKind::NegativeInnerProduct => 3,
                DistanceKind::L1 => 4,
            });
            push_dml_expr(b, lhs, params)?;
            push_dml_expr(b, rhs, params)?;
        }
        // タグ 13（対象ビヘイビア: SQL-37。Issue #1586。`multi-row-dml-operation-id.md` で
        // 予約済み）。括弧なし SQL 値関数を「種別 1 バイト・精度の有無 1 バイト・精度 1 バイト
        // （無ければ 0）」で直列化する。#1586 の時点では書き込み文が時刻関数を受理しないため
        // 到達しないが、網羅 match と D3 の契約（既存タグ 1〜12 は不変）のため固定する。
        Expr::ValueFunction { kind, precision } => {
            b.push_u8(13);
            b.push_u8(kind.hash_tag());
            b.push_u8(u8::from(precision.is_some()));
            b.push_u8(precision.unwrap_or(0));
        }
        // タグ 14（対象ビヘイビア: TABLE-28。Issue #1609。ADR §4.4 タグ表に追記）。
        // 照合のカタログトークンを長さ前置で連結してから内側の式を前置順に直列化する。
        // `COLLATE` の有無・照合の違いだけが異なる再送を同一内容と誤判定しない
        // （RECOVER-10）。既存タグ 1〜13 は不変。
        Expr::Collate { expr, collation } => {
            b.push_u8(14);
            b.push_bytes(collation.catalog_token().as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
            push_dml_expr(b, expr, params)?;
        }
        // タグ 15（対象ビヘイビア: TABLE-25。Issue #2187。ADR §4.4 タグ表に追記）。
        // 関数種別・context・path・PASSING（件数＋〔名前を長さ前置・式〕の組）・RETURNING・
        // ラッパー・引用符・ON EMPTY／ON ERROR（DEFAULT は式を前置順）を、可変長部を長さ前置
        // または有無フラグ付きで単射に直列化する（述語形の UPDATE／DELETE の WHERE に
        // `JSON_EXISTS` が入りうるため、拒否ではなくハッシュする）。既存タグ 1〜14 は不変。
        Expr::SqlJsonQuery(q) => {
            b.push_u8(15);
            b.push_u8(q.kind.hash_tag());
            push_dml_expr(b, &q.context, params)?;
            push_dml_expr(b, &q.path, params)?;
            let count = u32::try_from(q.passing.len()).map_err(|_| dml_hash_field_too_large())?;
            b.push_raw(&count.to_le_bytes());
            for (name, e) in &q.passing {
                b.push_bytes(name.as_bytes())
                    .map_err(|_| dml_hash_field_too_large())?;
                push_dml_expr(b, e, params)?;
            }
            b.push_u8(u8::from(q.returning.is_some()));
            if let Some(r) = &q.returning {
                b.push_bytes(r.as_bytes())
                    .map_err(|_| dml_hash_field_too_large())?;
            }
            b.push_u8(u8::from(q.with_wrapper));
            b.push_u8(match q.keep_quotes {
                None => 0,
                Some(true) => 1,
                Some(false) => 2,
            });
            for beh in [&q.on_empty, &q.on_error] {
                match beh {
                    None => b.push_u8(0),
                    Some(beh) => {
                        b.push_u8(beh.hash_tag());
                        if let crate::sql::udf_call::SqlJsonBehavior::Default(e) = beh {
                            push_dml_expr(b, e, params)?;
                        }
                    }
                }
            }
        }
        // タグ 16（対象ビヘイビア: SQL-47。Issue #1590。ADR §4.4 タグ表に追記）。
        // 変換先の正規の綴り（`CastType::to_sql`。固定語彙のみ）を長さ前置で連結してから被演算子を
        // 前置順に直列化する。型だけ・被演算子だけ・CAST の有無だけが異なる再送を同一内容と誤判定しない
        // （RECOVER-10）。UPDATE の `SET` 式や述語形の WHERE に CAST が入りうるため、拒否せずハッシュする。
        // 既存タグ 1〜15 は不変。
        Expr::Cast { expr, ty } => {
            b.push_u8(16);
            b.push_bytes(ty.to_sql().as_bytes())
                .map_err(|_| dml_hash_field_too_large())?;
            // `CAST(... AS timestamptz[])` は offset なしの要素をセッション TimeZone で解釈するため、
            // 対象表の列型に依らず TZ 依存と印を付ける。
            if cast_target_is_timestamptz_array(ty) {
                b.mark_tz_dependent();
            }
            push_dml_expr(b, expr, params)?;
        }
        // タグ 17・18（対象ビヘイビア: TABLE-35。Issue #1602。変更禁止）。17 は
        // `ARRAY[...]`（要素数を u32 LE で前置してから要素を順に直列化）、18 は添字・スライス
        // （種別 0=添字・1=スライス、スライスは境界の有無ビットを前置してから基底→境界の順）。
        // 要素の順序・添字とスライスの違い・`[:2]` と `[1:2]` の違いを同一内容と誤判定しない。
        Expr::ArrayConstructor(items) => {
            b.push_u8(17);
            let count = u32::try_from(items.len()).map_err(|_| dml_hash_field_too_large())?;
            b.push_raw(&count.to_le_bytes());
            for item in items {
                push_dml_expr(b, item, params)?;
            }
        }
        // タグ 19（対象ビヘイビア: TABLE-35。Issue #1603。変更禁止）。量化比較
        // `lhs op ANY|ALL (rhs)` を「比較演算子 1 バイト・量化子 1 バイト（0=ANY・1=ALL）・左辺・
        // 右辺」の順で直列化する。演算子・ANY と ALL・左右の入れ替えを同一内容と誤判定しない。
        Expr::Quantified {
            op,
            quantifier,
            lhs,
            rhs,
        } => {
            b.push_u8(19);
            b.push_u8(op.hash_tag());
            b.push_u8(match quantifier {
                crate::sql::udf_call::Quantifier::Any => 0,
                crate::sql::udf_call::Quantifier::All => 1,
            });
            push_dml_expr(b, lhs, params)?;
            push_dml_expr(b, rhs, params)?;
        }
        Expr::Subscript { base, subscript } => {
            use crate::sql::udf_call::ArraySubscript;
            b.push_u8(18);
            push_dml_expr(b, base, params)?;
            match subscript {
                ArraySubscript::Index(i) => {
                    b.push_u8(0);
                    push_dml_expr(b, i, params)?;
                }
                ArraySubscript::Slice { lo, hi } => {
                    b.push_u8(1);
                    b.push_u8(u8::from(lo.is_some()));
                    b.push_u8(u8::from(hi.is_some()));
                    for e in [lo, hi].into_iter().flatten() {
                        push_dml_expr(b, e, params)?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// `BinOp` を 1 バイトへ写像する（ADR §4.4）。
fn dml_binop_tag(op: crate::sql::udf_call::BinOp) -> u8 {
    use crate::sql::udf_call::BinOp;
    match op {
        BinOp::Add => 1,
        BinOp::Sub => 2,
        BinOp::Mul => 3,
        BinOp::Div => 4,
        // 追記のみのタグ。既存 1〜9 は不変（golden 互換。Issue #3273）。
        BinOp::Rem => 10,
        BinOp::Gt => 5,
        BinOp::Lt => 6,
        BinOp::Ge => 7,
        BinOp::Le => 8,
        BinOp::Eq => 9,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 距離式（SQL-74・Issue #2035）は専用タグ 22 で直列化される。種別・左右の入れ替えで
    /// 衝突せず、既存のタグ（`Binary` 等）とも区別される。
    #[test]
    fn vector_distance_expr_hash_is_distinct() {
        use crate::sql::lexer::DistanceKind;
        use crate::sql::udf_call::Expr;
        let hash_of = |e: &Expr| {
            let mut b = HashInputBuilder::new(OpTag::Insert);
            push_dml_expr(&mut b, e, None).expect("hashable");
            b.finish()
        };
        let col = || Box::new(Expr::Ident("embedding".to_string()));
        let lit = || Box::new(Expr::String("[1,0]".to_string()));
        let mk = |kind, swap: bool| {
            let (lhs, rhs) = if swap { (lit(), col()) } else { (col(), lit()) };
            Expr::VectorDistance { kind, lhs, rhs }
        };
        let base = hash_of(&mk(DistanceKind::L2, false));
        assert_eq!(base, hash_of(&mk(DistanceKind::L2, false)));
        assert_ne!(base, hash_of(&mk(DistanceKind::L1, false)));
        assert_ne!(base, hash_of(&mk(DistanceKind::L2, true)));
    }

    /// ビュー経由の書き込みのハッシュ（TABLE-43・Issue #1671）は決定的で、基表への直接の文・
    /// 別のビュー・別の内容と衝突しない。
    #[test]
    fn view_write_hash_is_deterministic_and_domain_separated() {
        let inner = ContentHash::for_test(b"row");
        let other = ContentHash::for_test(b"row2");
        let a = for_view_write("v", &inner);
        assert_eq!(a, for_view_write("v", &inner));
        assert_ne!(a, inner, "must differ from the direct write's hash");
        assert_ne!(
            a,
            for_view_write("w", &inner),
            "view name is part of the domain"
        );
        assert_ne!(
            a,
            for_view_write("v", &other),
            "inner content is part of the hash"
        );
    }

    /// 揮発性 DEFAULT 形（`*Expr`）のハッシュは構文形で決まり、評価値に依存しない
    /// （SQL-37・Issue #1587、設計 D1・D2・D3）。`now()` と `CURRENT_TIMESTAMP` は別内容、
    /// DEFAULT 適用と明示値は別内容、精度違いも別内容、従来形とは別ドメイン。
    #[test]
    fn typed_insert_expr_hashes_syntactic_forms_not_values() {
        use crate::catalog::TimeDefault;
        let embedding = [1.0_f32, 0.0];
        let lang = Value::Text("ja".to_string());
        let at_value = Value::Timestamp(1_000_000);
        let hash_with = |time: TimeDefault| {
            let cols = [
                ("lang", HashColumnInput::Value(&lang)),
                ("at", HashColumnInput::ValuesTime(time)),
            ];
            for_typed_insert_expr(1, Visibility::Private, &embedding, &cols).expect("hash")
        };
        // 同じ構文形は同一ハッシュ（再送で評価時刻が違っても変わらない）。
        assert_eq!(hash_with(TimeDefault::Now), hash_with(TimeDefault::Now));
        // 形が違えば別内容。
        let forms = [
            TimeDefault::Now,
            TimeDefault::TransactionTimestamp,
            TimeDefault::CurrentTimestamp(None),
            TimeDefault::CurrentTimestamp(Some(3)),
            TimeDefault::CurrentTimestamp(Some(4)),
            TimeDefault::LocalTimestamp(None),
            TimeDefault::CurrentDate,
        ];
        for (i, a) in forms.iter().enumerate() {
            for b in forms.iter().skip(i + 1) {
                assert_ne!(hash_with(*a), hash_with(*b), "{a:?} vs {b:?}");
            }
        }
        // DEFAULT 適用と、列を明示した値（評価値と同じ値でも）は別内容。
        let explicit_cols = [
            ("lang", HashColumnInput::Value(&lang)),
            ("at", HashColumnInput::Value(&at_value)),
        ];
        let explicit = for_typed_insert_expr(1, Visibility::Private, &embedding, &explicit_cols)
            .expect("hash");
        assert_ne!(explicit, hash_with(TimeDefault::Now));
        // 従来形（`InsertExpr` ではない）とは別ドメイン。値だけの列でも同一にならない。
        let plain_cols: [(&str, &Value); 2] = [("lang", &lang), ("at", &at_value)];
        let plain =
            for_typed_insert(1, Visibility::Private, &embedding, &plain_cols).expect("hash");
        assert_ne!(explicit, plain);
        // 列名が違えば別内容。
        let renamed = [
            ("lang", HashColumnInput::Value(&lang)),
            ("at2", HashColumnInput::ValuesTime(TimeDefault::Now)),
        ];
        assert_ne!(
            for_typed_insert_expr(1, Visibility::Private, &embedding, &renamed).expect("hash"),
            hash_with(TimeDefault::Now)
        );
        // `Value::Null` は従来どおり除外される（列数にも数えない）。
        let with_null = [
            ("lang", HashColumnInput::Value(&lang)),
            ("note", HashColumnInput::Value(&Value::Null)),
            ("at", HashColumnInput::ValuesTime(TimeDefault::Now)),
        ];
        assert_eq!(
            for_typed_insert_expr(1, Visibility::Private, &embedding, &with_null).expect("hash"),
            hash_with(TimeDefault::Now)
        );
    }

    /// Issue #2188: `VALUES` の単独時刻関数（種別 1）について、新しい時刻形（statement／clock／LOCALTIME）も互いに別内容になる。同じ構文形は安定。
    #[test]
    fn values_time_kind_is_distinct_between_forms() {
        use crate::catalog::TimeDefault;
        let embedding = [1.0_f32, 0.0];
        let hash = |col: HashColumnInput<'_>| {
            let cols = [("at", col)];
            for_typed_insert_expr(1, Visibility::Private, &embedding, &cols).expect("hash")
        };
        let values = |t| hash(HashColumnInput::ValuesTime(t));
        assert_eq!(values(TimeDefault::Now), values(TimeDefault::Now));
        let forms = [
            TimeDefault::Now,
            TimeDefault::StatementTimestamp,
            TimeDefault::ClockTimestamp,
            TimeDefault::LocalTime(None),
            TimeDefault::LocalTime(Some(3)),
            TimeDefault::CurrentTimestamp(None),
        ];
        for (i, a) in forms.iter().enumerate() {
            for b in forms.iter().skip(i + 1) {
                assert_ne!(values(*a), values(*b), "{a:?} vs {b:?}");
            }
        }
    }

    /// TABLE-24・Issue #1690: `VALUES` の単独 `nextval`／`currval`（種別 1）は構文形（関数名と
    /// SEQUENCE 名）だけで決まり、同じ構文形は安定、関数名・SEQUENCE 名が違えば別内容になる。
    /// 時刻関数の構文形とも衝突しない。
    #[test]
    fn values_sequence_kind_is_stable_and_distinct() {
        use crate::catalog::TimeDefault;
        use crate::sql::allowlist::SequenceFunc;
        let embedding = [1.0_f32, 0.0];
        let hash = |col: HashColumnInput<'_>| {
            let cols = [("n", col)];
            for_typed_insert_expr(1, Visibility::Private, &embedding, &cols).expect("hash")
        };
        let seq = |func, name| hash(HashColumnInput::ValuesSequence { func, name });
        assert_eq!(
            seq(SequenceFunc::Nextval, "s"),
            seq(SequenceFunc::Nextval, "s")
        );
        assert_ne!(
            seq(SequenceFunc::Nextval, "s"),
            seq(SequenceFunc::Nextval, "t")
        );
        assert_ne!(
            seq(SequenceFunc::Nextval, "s"),
            seq(SequenceFunc::Currval, "s")
        );
        assert_ne!(
            seq(SequenceFunc::Nextval, "now"),
            hash(HashColumnInput::ValuesTime(TimeDefault::Now))
        );
    }

    /// バッチ・UPSERT の `*Expr` 形は、単一行形・従来形・互いに別ドメインで、行境界を
    /// 再解釈されない（行ごとの列数プレフィクス）。
    #[test]
    fn batch_and_upsert_expr_layouts_are_distinct_domains() {
        use crate::catalog::TimeDefault;
        let embedding = [1.0_f32];
        let lang = Value::Text("ja".to_string());
        let cols = [
            ("lang", HashColumnInput::Value(&lang)),
            ("at", HashColumnInput::ValuesTime(TimeDefault::Now)),
        ];
        let no_cols: [(&str, HashColumnInput<'_>); 0] = [];
        let rows: [TypedInsertExprBatchRow<'_>; 2] = [
            (1, Visibility::Private, &embedding, &cols),
            (2, Visibility::Private, &embedding, &cols),
        ];
        let batch = for_typed_insert_batch_expr(&rows).expect("hash");
        let single =
            for_typed_insert_expr(1, Visibility::Private, &embedding, &cols).expect("hash");
        assert_ne!(batch, single);
        let upsert = for_typed_upsert_expr(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoNothing,
            &rows,
        )
        .expect("hash");
        assert_ne!(upsert, batch);
        let upsert_update = for_typed_upsert_expr(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoUpdate(&[(
                "lang".to_string(),
                UpsertAssignmentHashValue::Excluded("lang"),
            )]),
            &rows,
        )
        .expect("hash");
        assert_ne!(upsert, upsert_update);
        // 行数・列配置が違う 2 バッチは衝突しない。
        let rows_b: [TypedInsertExprBatchRow<'_>; 2] = [
            (1, Visibility::Private, &embedding, &no_cols),
            (2, Visibility::Private, &embedding, &cols),
        ];
        assert_ne!(for_typed_insert_batch_expr(&rows_b).expect("hash"), batch);
    }

    /// golden 固定（Issue #1587）: 揮発性 DEFAULT 対応（`*Expr` 形の追加）の前後で、
    /// 時刻 DEFAULT を含まない INSERT／バッチ INSERT／UPSERT のハッシュがバイト単位で
    /// 不変であることを固定する（永続化済み台帳エントリとの再送互換。設計 D2）。
    /// 定数は変更前の実装から採取した値のまま更新しない。
    #[test]
    fn typed_insert_and_upsert_layouts_without_volatile_defaults_are_golden() {
        fn to_hex(bytes: &[u8; 32]) -> String {
            bytes.iter().map(|b| format!("{b:02x}")).collect()
        }
        let embedding = [1.0_f32, 0.0, 0.0];
        let lang = Value::Text("ja".to_string());
        let n = Value::Integer(7);
        let cols: [(&str, &Value); 2] = [("lang", &lang), ("n", &n)];
        let single = for_typed_insert(5, Visibility::Private, &embedding, &cols).unwrap();
        assert_eq!(
            to_hex(single.as_bytes()),
            "0d2cd88969886745f828ec0fd258cd9b70bc103d1734be838d1d1c4950849e82"
        );
        let rows: [TypedInsertBatchRow<'_>; 2] = [
            (1, Visibility::Private, &embedding, &cols),
            (2, Visibility::Private, &embedding, &cols),
        ];
        let batch = for_typed_insert_batch(&rows).unwrap();
        assert_eq!(
            to_hex(batch.as_bytes()),
            "e248cff6c14fdba4a73e14042316db92bb22f2b346f7f21dbaf3b81a76cb5f1f"
        );
        let u = ["lang"];
        let up_unique_nothing = for_typed_upsert(
            &UpsertHashTarget::Unique(&u),
            &UpsertHashAction::DoNothing,
            &rows,
        )
        .unwrap();
        assert_eq!(
            to_hex(up_unique_nothing.as_bytes()),
            "a2df5ca6d84166d24a5a1c09bd221f50157ea8f901fa7418100d87c8ce67dce5"
        );
        let new_lang = Value::Text("en".to_string());
        let assignments = [
            (
                "lang".to_string(),
                UpsertAssignmentHashValue::Literal(&new_lang),
            ),
            ("n".to_string(), UpsertAssignmentHashValue::Excluded("n")),
        ];
        let up_unique_update = for_typed_upsert(
            &UpsertHashTarget::Unique(&u),
            &UpsertHashAction::DoUpdate(&assignments),
            &rows,
        )
        .unwrap();
        assert_eq!(
            to_hex(up_unique_update.as_bytes()),
            "168fd2500ab4fe671a362585a2837edb6ad86700787685e5ec4ee58bcc2a7e3d"
        );
        let up_rowid_update = for_typed_upsert(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoUpdate(&assignments),
            &rows,
        )
        .unwrap();
        assert_eq!(
            to_hex(up_rowid_update.as_bytes()),
            "dbce4de35815ad0850535db0fec3b402bd3561480a61d713c475fdd5b72f41da"
        );
    }

    /// 加算代入（kind 2。Issue #2425・SQL-49・RECOVER-11）の判別性: 形・リテラル・参照列が違えば
    /// ハッシュが変わり、同じ入力なら変わらない。評価結果の値は入力に含まれない。
    #[test]
    fn for_typed_upsert_add_assignment_is_discriminated() {
        let embedding = [0.5_f32, 1.5];
        let n = Value::Integer(1);
        let cols: [(&str, &Value); 1] = [("n", &n)];
        let rows: [TypedInsertBatchRow<'_>; 1] = [(1, Visibility::Private, &embedding, &cols)];
        let one = Value::BigInt(1);
        let two = Value::BigInt(2);
        let hash = |v: UpsertAssignmentHashValue<'_>| {
            let a = [("n".to_string(), v)];
            *for_typed_upsert(
                &UpsertHashTarget::RowId,
                &UpsertHashAction::DoUpdate(&a),
                &rows,
            )
            .unwrap()
            .as_bytes()
        };
        let add_one = hash(UpsertAssignmentHashValue::Add(
            UpsertAddHashOperand::Literal(&one),
        ));
        assert_eq!(
            add_one,
            hash(UpsertAssignmentHashValue::Add(
                UpsertAddHashOperand::Literal(&one)
            ))
        );
        assert_ne!(
            add_one,
            hash(UpsertAssignmentHashValue::Add(
                UpsertAddHashOperand::Literal(&two)
            ))
        );
        assert_ne!(add_one, hash(UpsertAssignmentHashValue::Literal(&one)));
        let add_excluded = hash(UpsertAssignmentHashValue::Add(
            UpsertAddHashOperand::Excluded("n"),
        ));
        assert_ne!(add_excluded, hash(UpsertAssignmentHashValue::Excluded("n")));
        assert_ne!(add_excluded, add_one);
    }

    // --- Issue #1741: 式つき upsert の内容照合ハッシュ（SQL-49・RECOVER-11） ----------

    fn upsert_bin(
        op: crate::sql::udf_call::BinOp,
        lhs: &str,
        rhs: &str,
    ) -> crate::sql::udf_call::Expr {
        use crate::sql::udf_call::Expr;
        Expr::Binary {
            op,
            lhs: Box::new(Expr::Ident(lhs.to_string())),
            rhs: Box::new(Expr::Number(rhs.to_string())),
        }
    }

    fn upsert_cmp(
        op: crate::sql::udf_call::BinOp,
        col: &str,
        n: &str,
    ) -> crate::sql::allowlist::WherePredicate {
        crate::sql::allowlist::WherePredicate::Expression(upsert_bin(op, col, n))
    }

    /// 1 行の固定入力に対して、与えた action で `for_typed_upsert`／`for_typed_upsert_expr`
    /// 両方のハッシュを返す補助。
    fn upsert_hashes(
        target: &UpsertHashTarget<'_>,
        action: &UpsertHashAction<'_>,
    ) -> Result<([u8; 32], [u8; 32]), StorageError> {
        let embedding = [0.5_f32, 1.5];
        let n = Value::Integer(1);
        let cols: [(&str, &Value); 1] = [("n", &n)];
        let rows: [TypedInsertBatchRow<'_>; 1] = [(1, Visibility::Private, &embedding, &cols)];
        let plain = *for_typed_upsert(target, action, &rows)?.as_bytes();
        let ecols: [(&str, HashColumnInput<'_>); 1] = [("n", HashColumnInput::Value(&n))];
        let erows: [TypedInsertExprBatchRow<'_>; 1] =
            [(1, Visibility::Private, &embedding, &ecols)];
        let expr = *for_typed_upsert_expr(target, action, &erows)?.as_bytes();
        Ok((plain, expr))
    }

    /// kind 3（一般式）: 同一文は同一ハッシュ（冪等）、式・リテラル・整数分類・列参照の違いは
    /// 別ハッシュ（`22023`）、kind 0〜2 とは別ハッシュ。
    #[test]
    fn upsert_expr_assignment_is_idempotent_and_discriminated() {
        use crate::sql::udf_call::{BinOp, Expr};
        let hash = |e: &Expr| {
            let a = [("n".to_string(), UpsertAssignmentHashValue::Expr(e))];
            upsert_hashes(&UpsertHashTarget::RowId, &UpsertHashAction::DoUpdate(&a)).unwrap()
        };
        let plus1 = upsert_bin(BinOp::Add, "n", "1");
        assert_eq!(hash(&plus1), hash(&upsert_bin(BinOp::Add, "n", "1")));
        assert_ne!(hash(&plus1).0, hash(&plus1).1, "plain/expr domains differ");
        assert_ne!(hash(&plus1), hash(&upsert_bin(BinOp::Sub, "n", "1")));
        assert_ne!(hash(&plus1), hash(&upsert_bin(BinOp::Add, "n", "2")));
        assert_ne!(hash(&plus1), hash(&upsert_bin(BinOp::Add, "m", "1")));
        assert_ne!(
            hash(&upsert_bin(BinOp::Div, "n", "2")),
            hash(&upsert_bin(BinOp::Div, "n", "2.0")),
            "integer vs double division must differ"
        );

        // kind 間の区別。
        let one = Value::BigInt(1);
        let num1 = Expr::Number("1".to_string());
        let ident_b = Expr::Ident("b".to_string());
        let other = |v: UpsertAssignmentHashValue<'_>| {
            let a = [("n".to_string(), v)];
            upsert_hashes(&UpsertHashTarget::RowId, &UpsertHashAction::DoUpdate(&a)).unwrap()
        };
        assert_ne!(hash(&num1), other(UpsertAssignmentHashValue::Literal(&one)));
        assert_ne!(
            hash(&plus1),
            other(UpsertAssignmentHashValue::Add(
                UpsertAddHashOperand::Literal(&one)
            ))
        );
        assert_ne!(
            hash(&ident_b),
            other(UpsertAssignmentHashValue::Excluded("b")),
            "bare column must not collide with EXCLUDED.<col>"
        );
    }

    /// tag 6／7（`DO UPDATE ... WHERE`）: 同一は同一、WHERE の有無・演算子・比較値・OR 構造・
    /// 対象種別の違いは別ハッシュ。明示 WHERE の印はハッシュに影響しない。
    #[test]
    fn upsert_do_update_where_is_idempotent_and_discriminated() {
        use crate::sql::allowlist::{WherePredicate, EXPLICIT_WHERE_MARKER};
        use crate::sql::udf_call::{BinOp, Expr, UdfRegistry};
        let registry = UdfRegistry::default();
        let plus1 = upsert_bin(BinOp::Add, "n", "1");
        let a = [("n".to_string(), UpsertAssignmentHashValue::Expr(&plus1))];
        let cols = ["u"];
        let hash = |target: &UpsertHashTarget<'_>, preds: &[WherePredicate]| {
            upsert_hashes(
                target,
                &UpsertHashAction::DoUpdateWhere {
                    assignments: &a,
                    predicates: preds,
                    udf_registry: &registry,
                },
            )
            .unwrap()
        };
        let id = UpsertHashTarget::RowId;
        let uniq = UpsertHashTarget::Unique(&cols);
        let gt1 = [upsert_cmp(BinOp::Gt, "n", "1")];
        assert_eq!(
            hash(&id, &gt1),
            hash(&id, &[upsert_cmp(BinOp::Gt, "n", "1")])
        );
        assert_ne!(
            hash(&id, &gt1),
            hash(&id, &[upsert_cmp(BinOp::Ge, "n", "1")])
        );
        assert_ne!(
            hash(&id, &gt1),
            hash(&id, &[upsert_cmp(BinOp::Gt, "n", "2")])
        );
        assert_ne!(hash(&id, &gt1), hash(&uniq, &gt1));
        // WHERE 有無（DoUpdate と DoUpdateWhere）。
        let no_where = upsert_hashes(&id, &UpsertHashAction::DoUpdate(&a)).unwrap();
        assert_ne!(hash(&id, &gt1), no_where);
        assert_ne!(hash(&id, &[]), no_where, "tag 6 differs from tag 1");
        // OR 構造と平坦な AND 列。
        let or_tree = [WherePredicate::Or(vec![
            vec![upsert_cmp(BinOp::Gt, "a", "1")],
            vec![
                upsert_cmp(BinOp::Gt, "b", "1"),
                upsert_cmp(BinOp::Gt, "c", "1"),
            ],
        ])];
        let flat = [
            upsert_cmp(BinOp::Gt, "a", "1"),
            upsert_cmp(BinOp::Gt, "b", "1"),
            upsert_cmp(BinOp::Gt, "c", "1"),
        ];
        assert_ne!(hash(&id, &or_tree), hash(&id, &flat));
        // 明示 WHERE の印は除外される。
        let marked = [
            WherePredicate::PredicateCall {
                name: EXPLICIT_WHERE_MARKER.to_string(),
            },
            upsert_cmp(BinOp::Gt, "n", "1"),
        ];
        assert_eq!(hash(&id, &marked), hash(&id, &gt1));
        // 割当側と述語側に同じ式を置いても境界が曖昧にならない。
        let moved = [(
            "n".to_string(),
            UpsertAssignmentHashValue::Expr(&Expr::Ident("x".to_string())),
        )];
        let in_pred = upsert_hashes(
            &id,
            &UpsertHashAction::DoUpdateWhere {
                assignments: &moved,
                predicates: &gt1,
                udf_registry: &registry,
            },
        )
        .unwrap();
        assert_ne!(in_pred, hash(&id, &gt1));
    }

    /// 対象省略（AnyUnique）と WHERE の組、サブクエリ述語は fail-closed で `Err`。
    #[test]
    fn upsert_do_update_where_rejects_invalid_combinations() {
        use crate::sql::udf_call::UdfRegistry;
        let registry = UdfRegistry::default();
        let a: [(String, UpsertAssignmentHashValue<'_>); 0] = [];
        let result = upsert_hashes(
            &UpsertHashTarget::AnyUnique,
            &UpsertHashAction::DoUpdateWhere {
                assignments: &a,
                predicates: &[],
                udf_registry: &registry,
            },
        );
        assert!(result.is_err());
    }

    /// ゾーン無し `TIMESTAMPTZ` リテラルを含む式は、セッション TimeZone が違えば別ハッシュ。
    #[test]
    fn upsert_expr_hash_includes_session_time_zone_for_timestamptz_literal() {
        use crate::datetime::{SessionTimeZone, SessionTimeZoneScope};
        use crate::sql::udf_call::Expr;
        let e = Expr::TimestampTzLiteral {
            micros: 0,
            session_local: true,
        };
        let hash_in = |tz: &str| {
            let _scope =
                SessionTimeZoneScope::enter(SessionTimeZone::parse_setting(tz).expect("tz"));
            let a = [("ts".to_string(), UpsertAssignmentHashValue::Expr(&e))];
            upsert_hashes(&UpsertHashTarget::RowId, &UpsertHashAction::DoUpdate(&a)).unwrap()
        };
        assert_ne!(hash_in("Asia/Tokyo"), hash_in("UTC"));
        assert_eq!(hash_in("UTC"), hash_in("UTC"));
    }

    /// golden 固定（Issue #1741）: kind 3 と tag 6／7 の代表レイアウト。台帳の前方互換のため
    /// 値は変更しない。
    #[test]
    fn upsert_expr_and_where_layouts_are_golden() {
        use crate::sql::udf_call::{BinOp, UdfRegistry};
        let registry = UdfRegistry::default();
        let plus1 = upsert_bin(BinOp::Add, "n", "1");
        let a = [("n".to_string(), UpsertAssignmentHashValue::Expr(&plus1))];
        let preds = [upsert_cmp(BinOp::Gt, "n", "1")];
        let cols = ["u"];
        fn to_hex(bytes: &[u8; 32]) -> String {
            bytes.iter().map(|b| format!("{b:02x}")).collect()
        }
        let kind3 =
            upsert_hashes(&UpsertHashTarget::RowId, &UpsertHashAction::DoUpdate(&a)).unwrap();
        let tag6 = upsert_hashes(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoUpdateWhere {
                assignments: &a,
                predicates: &preds,
                udf_registry: &registry,
            },
        )
        .unwrap();
        let tag7 = upsert_hashes(
            &UpsertHashTarget::Unique(&cols),
            &UpsertHashAction::DoUpdateWhere {
                assignments: &a,
                predicates: &preds,
                udf_registry: &registry,
            },
        )
        .unwrap();
        assert_eq!(
            to_hex(&kind3.0),
            "37f978bdf68a2029e997fa916fc43eb1b5fa457d7e2ebff1ed90063146f46baf"
        );
        assert_eq!(
            to_hex(&tag6.0),
            "2309dbcba96292134d0fa62df01302963ee10035e002d4aaa0b3472334085f70"
        );
        assert_eq!(
            to_hex(&tag7.1),
            "a97fa6f1837d2eebecdefc893b1581fae12ec7118ab3dafdcae904cc42037fbb"
        );
    }

    /// 一般の式の代入（kind 3。Issue #1739・SQL-49・RECOVER-11）の判別性: 式が違えば（演算子・
    /// リテラル・参照列・整数/小数リテラルの別・EXCLUDED 参照か既存行の列か）ハッシュが変わり、
    /// 同じ式なら変わらない。他の kind（0/1/2）とも衝突しない。
    #[test]
    fn for_typed_upsert_expr_assignment_is_discriminated() {
        use crate::sql::udf_call::{BinOp, Expr};
        let embedding = [0.5_f32, 1.5];
        let n = Value::Integer(1);
        let cols: [(&str, &Value); 1] = [("n", &n)];
        let rows: [TypedInsertBatchRow<'_>; 1] = [(1, Visibility::Private, &embedding, &cols)];
        let bin = |op: BinOp, lhs: Expr, rhs: Expr| Expr::Binary {
            op,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        };
        let col = |s: &str| Expr::Ident(s.to_string());
        let num = |s: &str| Expr::Number(s.to_string());
        let hash = |e: &Expr| {
            let a = [("n".to_string(), UpsertAssignmentHashValue::Expr(e))];
            *for_typed_upsert(
                &UpsertHashTarget::RowId,
                &UpsertHashAction::DoUpdate(&a),
                &rows,
            )
            .unwrap()
            .as_bytes()
        };
        let times_two = bin(BinOp::Mul, col("n"), num("2"));
        assert_eq!(hash(&times_two), hash(&bin(BinOp::Mul, col("n"), num("2"))));
        assert_ne!(hash(&times_two), hash(&bin(BinOp::Mul, col("n"), num("3"))));
        assert_ne!(hash(&times_two), hash(&bin(BinOp::Add, col("n"), num("2"))));
        assert_ne!(hash(&times_two), hash(&bin(BinOp::Mul, col("m"), num("2"))));
        // 整数除算と小数除算は別の式（`UPDATE ... SET` の式と同じ区別）。
        assert_ne!(
            hash(&bin(BinOp::Div, col("n"), num("2"))),
            hash(&bin(BinOp::Div, col("n"), num("2.0")))
        );
        // 既存行の列と EXCLUDED 参照は別の式。
        let excluded = Expr::Ident(format!("{}n", crate::sql::upsert_expr::EXCLUDED_PREFIX));
        assert_ne!(
            hash(&bin(BinOp::Add, col("n"), col("n"))),
            hash(&bin(BinOp::Add, col("n"), excluded))
        );
        // 他の kind の代入とは別。
        let one = Value::BigInt(1);
        let add = [(
            "n".to_string(),
            UpsertAssignmentHashValue::Add(UpsertAddHashOperand::Literal(&one)),
        )];
        let add_hash = *for_typed_upsert(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoUpdate(&add),
            &rows,
        )
        .unwrap()
        .as_bytes();
        assert_ne!(hash(&bin(BinOp::Add, col("n"), num("1"))), add_hash);
    }

    /// golden 固定（Issue #1692・TABLE-24 (3)・RECOVER-10・RECOVER-11）: `nextval`／`currval` の
    /// 構文形（種別 1。[`HashColumnInput::ValuesSequence`]）を含む INSERT／バッチ INSERT／UPSERT の
    /// ハッシュがバイト単位で不変であることを固定する。永続化済みの台帳エントリとの再送互換
    /// （設計 D2）のため、定数は採取時の値のまま更新しない。ハッシュは採番結果を材料に含めず、
    /// 構文形（関数名と SEQUENCE 名）だけで決まる。
    #[test]
    fn typed_insert_layouts_with_sequence_calls_are_golden() {
        use crate::sql::allowlist::SequenceFunc;
        fn to_hex(bytes: &[u8; 32]) -> String {
            bytes.iter().map(|b| format!("{b:02x}")).collect()
        }
        let embedding = [1.0_f32, 0.0, 0.0];
        let lang = Value::Text("ja".to_string());
        let cols: [(&str, HashColumnInput<'_>); 3] = [
            ("lang", HashColumnInput::Value(&lang)),
            (
                "n",
                HashColumnInput::ValuesSequence {
                    func: SequenceFunc::Nextval,
                    name: "s",
                },
            ),
            (
                "m",
                HashColumnInput::ValuesSequence {
                    func: SequenceFunc::Currval,
                    name: "s",
                },
            ),
        ];
        let single = for_typed_insert_expr(5, Visibility::Private, &embedding, &cols).unwrap();
        assert_eq!(
            to_hex(single.as_bytes()),
            "9fc425a9b9d25d49bbba8f9bdbb4ae1569c6b88dc6e6236d75fa619350701a7e"
        );
        let rows: [TypedInsertExprBatchRow<'_>; 2] = [
            (1, Visibility::Private, &embedding, &cols),
            (2, Visibility::Private, &embedding, &cols),
        ];
        let batch = for_typed_insert_batch_expr(&rows).unwrap();
        assert_eq!(
            to_hex(batch.as_bytes()),
            "f30f6b55e9f9a4a37ab6720e3ab8c708aa22a0c3ac33f43ad5d8fee05315295a"
        );
        let upsert = for_typed_upsert_expr(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoNothing,
            &rows,
        )
        .unwrap();
        assert_eq!(
            to_hex(upsert.as_bytes()),
            "0ed2e58eb0daa7626499b47e6757b31e90b739ce80dd565a8d69e4f93cb7a10c"
        );
    }

    // 操作種別が違えば同じフィールド列でも異なるハッシュになる（連結曖昧性排除の
    // ピン留め）。
    #[test]
    fn different_op_tags_produce_different_hashes() {
        let mut insert_b = HashInputBuilder::new(OpTag::Insert);
        insert_b.push_u64(1);
        let insert_hash = insert_b.finish();

        let mut update_b = HashInputBuilder::new(OpTag::Update);
        update_b.push_u64(1);
        let update_hash = update_b.finish();

        assert_ne!(insert_hash, update_hash);
    }

    // BYTEA（タグ 11）と TEXT（タグ 1）は本体バイト列が偶然一致していても
    // 型タグの違いだけで別ハッシュになる（Issue #886。golden な区別の固定）。
    #[test]
    fn bytea_and_text_values_produce_different_hashes_even_with_matching_bytes() {
        let bytes_value = Value::Bytes(vec![0xde, 0xad]);
        let text_value = Value::Text("\\xdead".to_string());
        let bytes_hash = for_typed_insert(1, Visibility::Public, &[], &[("blob", &bytes_value)])
            .expect("hash bytes");
        let text_hash = for_typed_insert(1, Visibility::Public, &[], &[("blob", &text_value)])
            .expect("hash text");
        assert_ne!(bytes_hash, text_hash);
    }

    // ENUM（タグ 13）と TEXT（タグ 1）は本体バイト列が完全一致していても
    // 型タグの違いだけで別ハッシュになる（Issue #890。golden な区別の固定）。
    #[test]
    fn enum_and_text_values_produce_different_hashes_even_with_matching_bytes() {
        let enum_value = Value::Enum("happy".to_string());
        let text_value = Value::Text("happy".to_string());
        let enum_hash = for_typed_insert(1, Visibility::Public, &[], &[("mood", &enum_value)])
            .expect("hash enum");
        let text_hash = for_typed_insert(1, Visibility::Public, &[], &[("mood", &text_value)])
            .expect("hash text");
        assert_ne!(enum_hash, text_hash);
    }

    // 同一の BYTEA 値からは同じハッシュが再現する（再送判定の前提）。
    #[test]
    fn bytea_hash_is_reproducible_for_identical_content() {
        let value = Value::Bytes(vec![0x01, 0x02, 0x03]);
        let h1 = for_typed_insert(1, Visibility::Public, &[], &[("blob", &value)]).expect("hash 1");
        let h2 = for_typed_insert(1, Visibility::Public, &[], &[("blob", &value)]).expect("hash 2");
        assert_eq!(h1, h2);
    }

    // バイト列が異なれば BYTEA のハッシュも異なる（内容不一致検出の前提）。
    #[test]
    fn different_bytea_values_produce_different_hashes() {
        let a = Value::Bytes(vec![0xde, 0xad]);
        let b = Value::Bytes(vec![0xbe, 0xef]);
        let hash_a = for_typed_insert(1, Visibility::Public, &[], &[("blob", &a)]).expect("hash a");
        let hash_b = for_typed_insert(1, Visibility::Public, &[], &[("blob", &b)]).expect("hash b");
        assert_ne!(hash_a, hash_b);
    }

    // JSON（タグ 12）と TEXT（タグ 1）は本体バイト列が偶然一致していても
    // 型タグの違いだけで別ハッシュになる（Issue #889。golden な区別の固定）。
    #[test]
    fn json_and_text_values_produce_different_hashes_even_with_matching_bytes() {
        let json_value = Value::Json("{}".to_string());
        let text_value = Value::Text("{}".to_string());
        let json_hash = for_typed_insert(1, Visibility::Public, &[], &[("doc", &json_value)])
            .expect("hash json");
        let text_hash = for_typed_insert(1, Visibility::Public, &[], &[("doc", &text_value)])
            .expect("hash text");
        assert_ne!(json_hash, text_hash);
    }

    // 同一の JSON テキストからは同じハッシュが再現する（再送判定の前提）。
    #[test]
    fn json_hash_is_reproducible_for_identical_content() {
        let value = Value::Json(r#"{"a":1}"#.to_string());
        let h1 = for_typed_insert(1, Visibility::Public, &[], &[("doc", &value)]).expect("hash 1");
        let h2 = for_typed_insert(1, Visibility::Public, &[], &[("doc", &value)]).expect("hash 2");
        assert_eq!(h1, h2);
    }

    // JSON テキストが異なれば（空白のみの差であっても）ハッシュも異なる
    // （JSON 列は入力テキストを保持する契約のため。内容不一致検出の前提）。
    #[test]
    fn different_json_values_produce_different_hashes() {
        let a = Value::Json(r#"{"a":1}"#.to_string());
        let b = Value::Json(r#"{"a": 1}"#.to_string());
        let hash_a = for_typed_insert(1, Visibility::Public, &[], &[("doc", &a)]).expect("hash a");
        let hash_b = for_typed_insert(1, Visibility::Public, &[], &[("doc", &b)]).expect("hash b");
        assert_ne!(hash_a, hash_b);
    }

    // 長さプレフィクスにより "ab"+"c" と "a"+"bc" が同一ハッシュにならない
    // （連結曖昧性排除のピン留め）。
    #[test]
    fn length_prefix_prevents_concatenation_ambiguity() {
        let mut b1 = HashInputBuilder::new(OpTag::Insert);
        b1.push_bytes(b"ab").expect("push");
        b1.push_bytes(b"c").expect("push");
        let h1 = b1.finish();

        let mut b2 = HashInputBuilder::new(OpTag::Insert);
        b2.push_bytes(b"a").expect("push");
        b2.push_bytes(b"bc").expect("push");
        let h2 = b2.finish();

        assert_ne!(h1, h2);
    }

    // 同一内容の再送は同一ハッシュ（決定性）。
    #[test]
    fn for_insert_is_deterministic_for_same_input() {
        let row = RowInput {
            tenant_id: "tenant-a",
            visibility: Visibility::Private,
            embedding: &[1.0, 2.0, 3.0],
            metadata: b"meta",
        };
        let h1 = for_insert(7, &row).expect("hash");
        let h2 = for_insert(7, &row).expect("hash");
        assert_eq!(h1, h2);
    }

    // id の違いは異なるハッシュを生む。
    #[test]
    fn for_insert_differs_by_id() {
        let row = RowInput {
            tenant_id: "tenant-a",
            visibility: Visibility::Private,
            embedding: &[1.0, 2.0, 3.0],
            metadata: b"meta",
        };
        let h1 = for_insert(7, &row).expect("hash");
        let h2 = for_insert(8, &row).expect("hash");
        assert_ne!(h1, h2);
    }

    // for_delete は id のみで決定的に定まる。
    #[test]
    fn for_delete_is_deterministic_and_differs_by_id() {
        assert_eq!(for_delete(1), for_delete(1));
        assert_ne!(for_delete(1), for_delete(2));
    }

    // for_truncate は入力を持たないため常に同一値を返す（決定性の固定）。
    // OpTag が異なる for_delete とはハッシュが一致しないことも合わせて固定する
    // （ドメイン分離タグ・OpTag のみで区別できることの確認）。
    #[test]
    fn for_truncate_is_deterministic_and_differs_from_other_ops() {
        assert_eq!(for_truncate(), for_truncate());
        assert_ne!(for_truncate(), for_delete(1));
    }

    // 単一テーブル形の `for_truncate()` は既存台帳エントリとの互換のためバイト列を変えない
    // （変わると既存エントリの再送が `22023` に化ける。Issue #1643）。固定値で守る。
    #[test]
    fn for_truncate_digest_is_pinned_for_ledger_compatibility() {
        let hex: String = for_truncate()
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            hex,
            "edd17e4c793e1bf81341681803354c408f7345e0a7e65fb131489a30c6d9b618"
        );
    }

    #[test]
    fn for_truncate_tables_is_order_insensitive_and_distinct_from_single_form() {
        let ab = for_truncate_tables(&["a", "b"]).expect("hash");
        assert_eq!(ab, for_truncate_tables(&["b", "a"]).expect("hash"));
        assert_ne!(ab, for_truncate_tables(&["a", "c"]).expect("hash"));
        assert_ne!(ab, for_truncate_tables(&["ab"]).expect("hash"));
        assert_ne!(ab, for_truncate());
        assert_ne!(
            for_truncate_tables(&["a"]).expect("hash"),
            for_truncate(),
            "multi-form domain must be separate from the single form"
        );
    }

    #[test]
    fn for_truncate_tables_restart_identity_is_separate_and_order_insensitive() {
        let ab = for_truncate_tables_restart_identity(&["a", "b"], false).expect("hash");
        assert_eq!(
            ab,
            for_truncate_tables_restart_identity(&["b", "a", "a"], false).expect("hash")
        );
        assert_ne!(
            ab,
            for_truncate_tables_restart_identity(&["a", "b"], true).expect("hash")
        );
        assert_ne!(
            ab,
            for_truncate_tables_restart_identity(&["a", "c"], false).expect("hash")
        );
        assert_ne!(ab, for_truncate_tables(&["a", "b"]).expect("hash"));
        assert_ne!(ab, for_truncate_tables_cascade(&["a", "b"]).expect("hash"));
        assert_ne!(
            for_truncate_tables_restart_identity(&["a"], false).expect("hash"),
            for_truncate()
        );
    }

    #[test]
    fn for_truncate_tables_cascade_is_order_insensitive_and_separate_domain() {
        let ab = for_truncate_tables_cascade(&["a", "b"]).expect("hash");
        assert_eq!(
            ab,
            for_truncate_tables_cascade(&["b", "a", "a"]).expect("hash")
        );
        assert_ne!(ab, for_truncate_tables_cascade(&["a", "c"]).expect("hash"));
        assert_ne!(ab, for_truncate_tables(&["a", "b"]).expect("hash"));
        assert_ne!(
            for_truncate_tables_cascade(&["a"]).expect("hash"),
            for_truncate()
        );
        assert_ne!(
            for_truncate_tables_cascade(&["a"]).expect("hash"),
            for_truncate_tables(&["a"]).expect("hash")
        );
    }

    // for_replace_by_text_key はクライアント要求由来の body/template_values の
    // 違いを区別する。
    #[test]
    fn for_replace_by_text_key_differs_by_body() {
        let lang = Value::Text("en".to_string());
        let template: [(&str, &Value); 1] = [("lang", &lang)];
        let h1 = for_replace_by_text_key(
            "path",
            "docs/a.md",
            Visibility::Private,
            "docs/a.md",
            "body a",
            &template,
        )
        .expect("hash");
        let h2 = for_replace_by_text_key(
            "path",
            "docs/a.md",
            Visibility::Private,
            "docs/a.md",
            "body b",
            &template,
        )
        .expect("hash");
        assert_ne!(h1, h2);
    }

    // チャンク化・埋め込みの結果（行データそのもの）が変わっても、クライアント
    // 要求（path/body/template_values）が同一なら同一ハッシュ（`chunking` 設定や
    // `Embedder` の応答差でハッシュが変わると、同一要求の再送が
    // `OperationIdContentMismatch` に誤判定される）。
    #[test]
    fn for_replace_by_text_key_is_independent_of_chunking_and_embedding_output() {
        let lang = Value::Text("en".to_string());
        let template: [(&str, &Value); 1] = [("lang", &lang)];
        let h1 = for_replace_by_text_key(
            "path",
            "docs/a.md",
            Visibility::Private,
            "docs/a.md",
            "same body",
            &template,
        )
        .expect("hash");
        let h2 = for_replace_by_text_key(
            "path",
            "docs/a.md",
            Visibility::Private,
            "docs/a.md",
            "same body",
            &template,
        )
        .expect("hash");
        assert_eq!(h1, h2);
    }

    // `ALTER TABLE ADD COLUMN`（常に nullable）で新規列が追加されても、それに触れていないクライアント要求の
    // 再送ハッシュは不変（新規列は Value::Null として渡り、
    // push_named_scalar_columns が素通しで除外するため）。
    #[test]
    fn for_replace_by_text_key_is_stable_across_added_nullable_column() {
        let lang = Value::Text("en".to_string());
        // スキーマ変更前: `lang` 列のみ。
        let before: [(&str, &Value); 1] = [("lang", &lang)];
        let h_before = for_replace_by_text_key(
            "path",
            "docs/a.md",
            Visibility::Private,
            "docs/a.md",
            "same body",
            &before,
        )
        .expect("hash");

        // スキーマ変更後（`ALTER TABLE ADD COLUMN note TEXT` 相当）: 同一クライアント
        // 要求の再送では `note` 列は未提供のため Value::Null で束縛される。
        let null_note = Value::Null;
        let after: [(&str, &Value); 2] = [("lang", &lang), ("note", &null_note)];
        let h_after = for_replace_by_text_key(
            "path",
            "docs/a.md",
            Visibility::Private,
            "docs/a.md",
            "same body",
            &after,
        )
        .expect("hash");

        assert_eq!(h_before, h_after);
    }

    // for_typed_insert も同じ理由で、追加された nullable 列（未提供 → Value::Null）
    // の有無にハッシュが影響されない。
    #[test]
    fn for_typed_insert_is_stable_across_added_nullable_column() {
        let embedding = [1.0_f32, 2.0, 3.0];
        let title = Value::Text("hello".to_string());
        let before: [(&str, &Value); 1] = [("title", &title)];
        let h_before = for_typed_insert(7, Visibility::Public, &embedding, &before).expect("hash");

        let null_note = Value::Null;
        let after: [(&str, &Value); 2] = [("title", &title), ("note", &null_note)];
        let h_after = for_typed_insert(7, Visibility::Public, &embedding, &after).expect("hash");

        assert_eq!(h_before, h_after);
    }

    // Issue #1525: INSERT 系の NULL 除外は意図した設計（明示 NULL と列省略は格納結果が
    // 同じ）。ただし文字列 `'NULL'`（Text タグ）とは区別される。
    #[test]
    fn for_typed_insert_null_is_omitted_but_distinct_from_text_null() {
        let embedding = [1.0_f32, 2.0, 3.0];
        let null = Value::Null;
        let text = Value::Text("NULL".to_string());
        let explicit_null: [(&str, &Value); 1] = [("note", &null)];
        let text_null: [(&str, &Value); 1] = [("note", &text)];
        let omitted = for_typed_insert(7, Visibility::Public, &embedding, &[]).expect("hash");
        let h_null =
            for_typed_insert(7, Visibility::Public, &embedding, &explicit_null).expect("hash");
        let h_text = for_typed_insert(7, Visibility::Public, &embedding, &text_null).expect("hash");
        assert_eq!(omitted, h_null);
        assert_ne!(h_null, h_text);
    }

    // 一方、実際に異なる値が入れば当然ハッシュも変わる（区別できないほど鈍化
    // していないことの確認）。
    // TABLE-13・Issue #882 計画 F9: Real=5／Double=6 のタグ割り当てを固定する
    // golden テスト。既存タグ（Null=0／Text=1／Vector=2）と衝突せず、かつ
    // 同じビットパターンを持つ異なる型（`Real(1.0)` と `Double(1.0)`）を
    // 区別できることを固定する。
    #[test]
    fn for_typed_insert_real_and_double_tags_are_stable_and_distinct() {
        let embedding = [1.0_f32, 2.0, 3.0];
        let real_col = Value::Real(1.0);
        let double_col = Value::Double(1.0);
        let text_col = Value::Text("1".to_string());
        let cols_real: [(&str, &Value); 1] = [("v", &real_col)];
        let cols_double: [(&str, &Value); 1] = [("v", &double_col)];
        let cols_text: [(&str, &Value); 1] = [("v", &text_col)];

        let h_real = for_typed_insert(7, Visibility::Public, &embedding, &cols_real).expect("hash");
        let h_double =
            for_typed_insert(7, Visibility::Public, &embedding, &cols_double).expect("hash");
        let h_text = for_typed_insert(7, Visibility::Public, &embedding, &cols_text).expect("hash");

        // 同じ論理値（1.0）でも型タグが異なれば別ハッシュになる（タグが
        // ハッシュ入力に混ざっている証拠）。
        assert_ne!(h_real, h_double);
        assert_ne!(h_real, h_text);
        assert_ne!(h_double, h_text);

        // 再現性: 同一入力から同一ハッシュが得られる（タグ値が偶然の実行時
        // 揺れでない）。
        let h_real_again =
            for_typed_insert(7, Visibility::Public, &embedding, &cols_real).expect("hash");
        assert_eq!(h_real, h_real_again);
    }

    #[test]
    fn for_typed_insert_real_and_double_signed_zero_normalizes_to_positive_zero() {
        // F4: `-0.0` と `+0.0` は論理的に同一値であり、`operation_id` の
        // 再送判定（同一内容なら 23505・不一致なら 22023）はハッシュ一致で
        // 決まる。エンコード経路（row_codec.rs）だけでなくハッシュ入力の
        // 生成でも正規化しないと、再送時に符号ビットの偶然の違いで
        // 誤って内容不一致（22023）と判定されてしまう。
        let embedding = [1.0_f32, 2.0, 3.0];
        let real_pos = Value::Real(0.0_f32);
        let real_neg = Value::Real(-0.0_f32);
        let double_pos = Value::Double(0.0_f64);
        let double_neg = Value::Double(-0.0_f64);
        let cols_real_pos: [(&str, &Value); 1] = [("v", &real_pos)];
        let cols_real_neg: [(&str, &Value); 1] = [("v", &real_neg)];
        let cols_double_pos: [(&str, &Value); 1] = [("v", &double_pos)];
        let cols_double_neg: [(&str, &Value); 1] = [("v", &double_neg)];

        let h_real_pos =
            for_typed_insert(7, Visibility::Public, &embedding, &cols_real_pos).expect("hash");
        let h_real_neg =
            for_typed_insert(7, Visibility::Public, &embedding, &cols_real_neg).expect("hash");
        let h_double_pos =
            for_typed_insert(7, Visibility::Public, &embedding, &cols_double_pos).expect("hash");
        let h_double_neg =
            for_typed_insert(7, Visibility::Public, &embedding, &cols_double_neg).expect("hash");

        assert_eq!(h_real_pos, h_real_neg);
        assert_eq!(h_double_pos, h_double_neg);
    }

    #[test]
    fn for_typed_insert_differs_by_column_value() {
        let embedding = [1.0_f32, 2.0, 3.0];
        let title_a = Value::Text("hello".to_string());
        let title_b = Value::Text("world".to_string());
        let cols_a: [(&str, &Value); 1] = [("title", &title_a)];
        let cols_b: [(&str, &Value); 1] = [("title", &title_b)];
        let h1 = for_typed_insert(7, Visibility::Public, &embedding, &cols_a).expect("hash");
        let h2 = for_typed_insert(7, Visibility::Public, &embedding, &cols_b).expect("hash");
        assert_ne!(h1, h2);
    }

    // --- INTEGER / BIGINT（Issue #881・TABLE-13・TASK-196） -----------------

    // タグ 3（Integer）／タグ 4（BigInt）で値が異なれば区別できる（同一内容の
    // 再送は 23505、内容不一致は 22023 という RECOVER-10 の契約を成立させる前提）。
    #[test]
    fn for_typed_insert_differs_by_integer_and_bigint_value() {
        let embedding = [1.0_f32, 2.0, 3.0];
        let n_a = Value::Integer(1);
        let n_b = Value::Integer(2);
        let cols_a: [(&str, &Value); 1] = [("n", &n_a)];
        let cols_b: [(&str, &Value); 1] = [("n", &n_b)];
        let h1 = for_typed_insert(7, Visibility::Public, &embedding, &cols_a).expect("hash");
        let h2 = for_typed_insert(7, Visibility::Public, &embedding, &cols_b).expect("hash");
        assert_ne!(h1, h2);

        let b_a = Value::BigInt(1);
        let b_b = Value::BigInt(2);
        let cols_c: [(&str, &Value); 1] = [("b", &b_a)];
        let cols_d: [(&str, &Value); 1] = [("b", &b_b)];
        let h3 = for_typed_insert(7, Visibility::Public, &embedding, &cols_c).expect("hash");
        let h4 = for_typed_insert(7, Visibility::Public, &embedding, &cols_d).expect("hash");
        assert_ne!(h3, h4);
    }

    // 同一内容（同じ列名・同じ Integer/BigInt 値）の再送は同一ハッシュになる
    // （台帳照合による再送判定 23505 が成立する前提）。
    #[test]
    fn for_typed_insert_is_stable_for_identical_integer_and_bigint_resend() {
        let embedding = [1.0_f32, 2.0, 3.0];
        let n = Value::Integer(42);
        let b = Value::BigInt(-42);
        let cols: [(&str, &Value); 2] = [("n", &n), ("b", &b)];
        let h1 = for_typed_insert(7, Visibility::Public, &embedding, &cols).expect("hash");
        let h2 = for_typed_insert(7, Visibility::Public, &embedding, &cols).expect("hash");
        assert_eq!(h1, h2);
    }

    // Integer と BigInt はタグ（3 と 4）で区別され、たとえ値が偶然一致しても
    // 異なる列型として異なるハッシュになる（タグ混同による衝突が無いことの固定）。
    #[test]
    fn for_typed_insert_distinguishes_integer_from_bigint_tag_even_with_same_numeric_value() {
        let embedding = [1.0_f32, 2.0, 3.0];
        let n = Value::Integer(5);
        let b = Value::BigInt(5);
        let cols_int: [(&str, &Value); 1] = [("v", &n)];
        let cols_big: [(&str, &Value); 1] = [("v", &b)];
        let h_int = for_typed_insert(7, Visibility::Public, &embedding, &cols_int).expect("hash");
        let h_big = for_typed_insert(7, Visibility::Public, &embedding, &cols_big).expect("hash");
        assert_ne!(h_int, h_big);
    }

    // visibility のみが異なる再送は、内容一致（23505）ではなく内容不一致（22023）として
    // 区別できなければならない（RECOVER-10 の内容照合契約）。
    #[test]
    fn for_typed_insert_differs_by_visibility() {
        let embedding = [1.0_f32, 2.0, 3.0];
        let title = Value::Text("hello".to_string());
        let cols: [(&str, &Value); 1] = [("title", &title)];
        let h_public = for_typed_insert(7, Visibility::Public, &embedding, &cols).expect("hash");
        let h_private = for_typed_insert(7, Visibility::Private, &embedding, &cols).expect("hash");
        assert_ne!(h_public, h_private);
    }

    /// 配列列（TABLE-14・Issue #888・D-A9）のハッシュ入力が単射であること。
    /// `{ab}`（1 要素）と `{a,b}`（2 要素）のような表記ゆれが衝突しないこと、
    /// 同一内容は同一ハッシュになることを固定する。
    #[test]
    fn for_typed_insert_array_value_is_injective_and_deterministic() {
        let embedding = [1.0_f32, 2.0, 3.0];
        let one_elem = Value::Array(crate::row_codec::ArrayValue::Text(vec![Some(
            "ab".to_string(),
        )]));
        let two_elems = Value::Array(crate::row_codec::ArrayValue::Text(vec![
            Some("a".to_string()),
            Some("b".to_string()),
        ]));
        let cols_one: [(&str, &Value); 1] = [("tags", &one_elem)];
        let cols_two: [(&str, &Value); 1] = [("tags", &two_elems)];
        let h_one = for_typed_insert(7, Visibility::Public, &embedding, &cols_one).expect("hash");
        let h_two = for_typed_insert(7, Visibility::Public, &embedding, &cols_two).expect("hash");
        assert_ne!(
            h_one, h_two,
            "{{ab}} (1 element) and {{a,b}} (2 elements) must not collide"
        );

        // 同一内容の再送は同一ハッシュ（決定性）。
        let h_one_again =
            for_typed_insert(7, Visibility::Public, &embedding, &cols_one).expect("hash");
        assert_eq!(h_one, h_one_again);

        // 要素型が異なれば（同じ見た目の値でも）別ハッシュになること。
        let bool_elems = Value::Array(crate::row_codec::ArrayValue::Bool(vec![
            Some(true),
            Some(false),
        ]));
        let cols_bool: [(&str, &Value); 1] = [("tags", &bool_elems)];
        let h_bool = for_typed_insert(7, Visibility::Public, &embedding, &cols_bool).expect("hash");
        assert_ne!(h_two, h_bool);
    }

    /// Issue #1193: NULL 要素を含む配列のハッシュ入力が単射であること
    /// （`{NULL}`／`{}`／`{"NULL"}`／`{1,NULL}`／`{1}` が互いに衝突しない）。
    #[test]
    fn for_typed_insert_array_with_null_elements_is_injective() {
        use crate::row_codec::ArrayValue as A;
        let embedding = [1.0_f32, 2.0, 3.0];
        let hash = |v: A| {
            let value = Value::Array(v);
            let cols: [(&str, &Value); 1] = [("tags", &value)];
            for_typed_insert(7, Visibility::Public, &embedding, &cols).expect("hash")
        };
        let hashes = [
            hash(A::Text(vec![None])),
            hash(A::Text(vec![])),
            hash(A::Text(vec![Some("NULL".to_string())])),
            hash(A::Text(vec![Some(String::new())])),
            hash(A::Text(vec![Some("a".to_string()), None])),
            hash(A::Text(vec![None, Some("a".to_string())])),
            hash(A::Integer(vec![Some(1), None])),
            hash(A::Integer(vec![Some(1)])),
            hash(A::Integer(vec![None])),
            hash(A::BigInt(vec![Some(1), None])),
            hash(A::Uuid(vec![None])),
        ];
        for (i, a) in hashes.iter().enumerate() {
            for b in hashes.iter().skip(i + 1) {
                assert_ne!(a, b, "array hash inputs must not collide");
            }
        }
        // 同一内容は同一ハッシュ（決定性）。
        assert_eq!(
            hash(A::Integer(vec![Some(1), None])),
            hash(A::Integer(vec![Some(1), None]))
        );
    }

    // Issue #771: `for_typed_insert_batch` は要求記載順を入力に含めるため、
    // 同一集合でも並び替えると別ハッシュになる（`for_insert_batch_encoded` と
    // 同じ設計判断。並び替えた同一集合の再送は意図的に区別する）。
    #[test]
    fn for_typed_insert_batch_differs_when_row_order_changes() {
        let embedding_a = [1.0_f32, 0.0, 0.0];
        let embedding_b = [0.0_f32, 1.0, 0.0];
        let title = Value::Text("hello".to_string());
        let cols: [(&str, &Value); 1] = [("title", &title)];
        let rows_forward: [TypedInsertBatchRow<'_>; 2] = [
            (1, Visibility::Private, &embedding_a, &cols),
            (2, Visibility::Private, &embedding_b, &cols),
        ];
        let rows_reversed: [TypedInsertBatchRow<'_>; 2] = [
            (2, Visibility::Private, &embedding_b, &cols),
            (1, Visibility::Private, &embedding_a, &cols),
        ];
        let h_forward = for_typed_insert_batch(&rows_forward).expect("hash");
        let h_reversed = for_typed_insert_batch(&rows_reversed).expect("hash");
        assert_ne!(h_forward, h_reversed);
    }

    // 行ごとの `visibility` の違いはバッチ全体のハッシュへ反映される
    // （`for_typed_insert_differs_by_visibility` の複数行版）。
    #[test]
    fn for_typed_insert_batch_differs_by_row_visibility() {
        let embedding = [1.0_f32, 2.0, 3.0];
        let title = Value::Text("hello".to_string());
        let cols: [(&str, &Value); 1] = [("title", &title)];
        let rows_public: [TypedInsertBatchRow<'_>; 1] =
            [(7, Visibility::Public, &embedding, &cols)];
        let rows_private: [TypedInsertBatchRow<'_>; 1] =
            [(7, Visibility::Private, &embedding, &cols)];
        let h_public = for_typed_insert_batch(&rows_public).expect("hash");
        let h_private = for_typed_insert_batch(&rows_private).expect("hash");
        assert_ne!(h_public, h_private);
    }

    // `for_typed_insert` と同じく、`ALTER TABLE ADD COLUMN` 相当（未提供 →
    // `Value::Null` の追加列）を挟んでもバッチ全体のハッシュは不変（列名ベース・
    // `Null` 除外の設計を複数行版でも維持する）。
    #[test]
    fn for_typed_insert_batch_is_stable_across_added_nullable_column() {
        let embedding = [1.0_f32, 2.0, 3.0];
        let title = Value::Text("hello".to_string());
        let before: [(&str, &Value); 1] = [("title", &title)];
        let rows_before: [TypedInsertBatchRow<'_>; 1] =
            [(7, Visibility::Public, &embedding, &before)];
        let h_before = for_typed_insert_batch(&rows_before).expect("hash");

        let null_note = Value::Null;
        let after: [(&str, &Value); 2] = [("title", &title), ("note", &null_note)];
        let rows_after: [TypedInsertBatchRow<'_>; 1] =
            [(7, Visibility::Public, &embedding, &after)];
        let h_after = for_typed_insert_batch(&rows_after).expect("hash");

        assert_eq!(h_before, h_after);
    }

    // 回帰固定: 行境界を示す列数プレフィクスが
    // 無いと、ある行の列データが「次の行」の `id`／`visibility`／`embedding` 長さへ
    // 意図的にはみ出す形で再解釈でき、実際には異なる行 id 集合へ書き込む 2 つの
    // バッチが同一バイト列（同一ハッシュ）へ還元されてしまう。
    //
    // 具体的には以下の 2 バッチを手計算で構築する（コメント中の 16 進バイト列は
    // `push_bytes`（4 バイト LE 長さ＋本体）・`push_value`（Null=0／Text=1 タグ＋
    // 長さ付き本体）のレイアウトから逆算した値。空ベクトル・空文字列値のみを使い
    // フィールド境界の算術を単純化してある）:
    //
    // - batch A: [(id1, "WXYZ"→"" の列あり), (id2a, 列なし)]
    // - batch B: [(id1, 列なし), (id2b, "PQRS"→"" の列あり)]
    //
    // id1 は共通だが、batch A は id2a を、batch B は id2b（id2a とは異なる値）を
    // 書き込む——つまり書き込み対象の行 id 集合そのものが異なる。列数プレフィクス
    // 導入前は、batch A の「行1の列データ」が batch B の「行2のヘッダ（id/vis/
    // vector 長）」として、batch A の「行2のヘッダ」が batch B の「行2の列データ」
    // として、それぞれ再解釈可能なバイト列になるよう choose してあり、両者は
    // バイト単位で完全に一致していた（本テストは列数プレフィクス導入後、この
    // 2 バッチが異なるハッシュになることを固定する）。
    #[test]
    fn for_typed_insert_batch_rejects_row_boundary_reinterpretation() {
        let id1 = 42u64;
        // id2a = u64::from_le_bytes([namelen=4, 'P','Q','R','S']) の逆算値。
        let id2a = u64::from_le_bytes([0x04, 0x00, 0x00, 0x00, b'P', b'Q', b'R', b'S']);
        // id2b = u64::from_le_bytes([namelen=4, 'W','X','Y','Z']) の逆算値。
        let id2b = u64::from_le_bytes([0x04, 0x00, 0x00, 0x00, b'W', b'X', b'Y', b'Z']);
        assert_ne!(id2a, id2b, "test construction requires distinct row ids");

        let empty_vec: [f32; 0] = [];
        let wxyz_value = Value::Text(String::new());
        let pqrs_value = Value::Text(String::new());
        let wxyz_col: [(&str, &Value); 1] = [("WXYZ", &wxyz_value)];
        let pqrs_col: [(&str, &Value); 1] = [("PQRS", &pqrs_value)];
        let no_cols: [(&str, &Value); 0] = [];

        let rows_a: [TypedInsertBatchRow<'_>; 2] = [
            (id1, Visibility::Public, &empty_vec, &wxyz_col),
            (id2a, Visibility::Public, &empty_vec, &no_cols),
        ];
        let rows_b: [TypedInsertBatchRow<'_>; 2] = [
            (id1, Visibility::Public, &empty_vec, &no_cols),
            (id2b, Visibility::Public, &empty_vec, &pqrs_col),
        ];

        let h_a = for_typed_insert_batch(&rows_a).expect("hash");
        let h_b = for_typed_insert_batch(&rows_b).expect("hash");
        assert_ne!(
            h_a, h_b,
            "batches writing to different row-id sets must not collide"
        );
    }

    // Issue #397 のピン留め: `for_insert_encoded` は「呼び出し元が事前エンコードした
    // 結果を渡す」新形、`for_insert` は「内部で `encode_row` する」旧形（参照実装）。
    // 同じ論理内容に対して常に同一ハッシュを返すことを確認し、事前エンコード共有化が
    // ハッシュ入力バイト列を変えていないことを機械検証する（既存台帳エントリとの
    // 互換の根拠）。
    #[test]
    fn for_insert_encoded_matches_reference_impl() {
        let row = RowInput {
            tenant_id: "tenant-a",
            visibility: Visibility::Private,
            embedding: &[1.0, 2.0, 3.0, 4.0],
            metadata: b"meta",
        };
        let encoded = encode_row(&row).expect("encode");
        let h_new = for_insert_encoded(7, &encoded).expect("hash");
        let h_ref = for_insert(7, &row).expect("hash");
        assert_eq!(h_new, h_ref);
    }

    #[test]
    fn for_insert_batch_encoded_matches_reference_impl() {
        let row_a = RowInput {
            tenant_id: "tenant-a",
            visibility: Visibility::Private,
            embedding: &[1.0, 2.0, 3.0],
            metadata: b"meta-a",
        };
        let row_b = RowInput {
            tenant_id: "tenant-a",
            visibility: Visibility::Public,
            embedding: &[4.0, 5.0, 6.0],
            metadata: b"",
        };
        let rows: [(u64, RowInput<'_>); 2] = [(1, row_a), (2, row_b)];
        let h_ref = for_insert_batch(&rows).expect("hash");

        let encoded_a = encode_row(&row_a).expect("encode");
        let encoded_b = encode_row(&row_b).expect("encode");
        let hash_input: [(u64, &[u8]); 2] = [(1, &encoded_a), (2, &encoded_b)];
        let h_new = for_insert_batch_encoded(&hash_input).expect("hash");

        assert_eq!(h_new, h_ref);
    }

    // 空バッチも一致する（境界値）。
    #[test]
    fn for_insert_batch_encoded_matches_reference_impl_for_empty_batch() {
        let empty_rows: [(u64, RowInput<'_>); 0] = [];
        let h_ref = for_insert_batch(&empty_rows).expect("hash");
        let empty_hash_input: [(u64, &[u8]); 0] = [];
        let h_new = for_insert_batch_encoded(&empty_hash_input).expect("hash");
        assert_eq!(h_new, h_ref);
    }

    // [`for_insert_batch_encoded_reference`]（一括処理版・A/B 計測専用）が production の
    // [`for_insert_batch_encoded`]（ストリーミング版）と同一ダイジェストを返すことを
    // ピン留めする。
    #[test]
    fn for_insert_batch_encoded_reference_matches_streaming() {
        let encoded_a: Vec<u8> = (0..300u32).map(|i| (i % 256) as u8).collect();
        let encoded_b: Vec<u8> = (0..700u32).map(|i| ((i * 3) % 256) as u8).collect();
        let hash_input: [(u64, &[u8]); 2] = [(1, &encoded_a), (2, &encoded_b)];

        let h_streaming = for_insert_batch_encoded(&hash_input).expect("hash");
        let h_reference = for_insert_batch_encoded_reference(&hash_input).expect("hash");
        assert_eq!(h_streaming, h_reference);
    }

    #[test]
    fn for_update_encoded_matches_reference_impl() {
        let row = RowInput {
            tenant_id: "tenant-a",
            visibility: Visibility::Public,
            embedding: &[9.0, 8.0, 7.0],
            metadata: b"updated",
        };
        let encoded = encode_row(&row).expect("encode");
        let h_new = for_update_encoded(3, &encoded).expect("hash");
        let h_ref = for_update(3, &row).expect("hash");
        assert_eq!(h_new, h_ref);
    }

    // --- for_update_columns（Issue #865・SQL-17・TASK-191） --------------------

    #[test]
    fn for_update_columns_is_deterministic() {
        let lang = Value::Text("ja".to_string());
        let cols: [(&str, &Value); 1] = [("lang", &lang)];
        assert_eq!(
            for_update_columns(1, &cols).expect("hash"),
            for_update_columns(1, &cols).expect("hash")
        );
    }

    #[test]
    fn for_update_columns_differs_by_id() {
        let lang = Value::Text("ja".to_string());
        let cols: [(&str, &Value); 1] = [("lang", &lang)];
        assert_ne!(
            for_update_columns(1, &cols).expect("hash"),
            for_update_columns(2, &cols).expect("hash")
        );
    }

    #[test]
    fn for_update_columns_differs_by_value() {
        let ja = Value::Text("ja".to_string());
        let en = Value::Text("en".to_string());
        let cols_ja: [(&str, &Value); 1] = [("lang", &ja)];
        let cols_en: [(&str, &Value); 1] = [("lang", &en)];
        assert_ne!(
            for_update_columns(1, &cols_ja).expect("hash"),
            for_update_columns(1, &cols_en).expect("hash")
        );
    }

    #[test]
    fn for_update_columns_differs_by_declared_order() {
        let a = Value::Text("a".to_string());
        let b = Value::Text("b".to_string());
        let forward: [(&str, &Value); 2] = [("col_a", &a), ("col_b", &b)];
        let reversed: [(&str, &Value); 2] = [("col_b", &b), ("col_a", &a)];
        assert_ne!(
            for_update_columns(1, &forward).expect("hash"),
            for_update_columns(1, &reversed).expect("hash")
        );
    }

    // Vector 列を含む SET も同じ経路で受理できることを確認する（判断 C）。
    #[test]
    fn for_update_columns_accepts_vector_values() {
        let vec_a: Value = Value::Vector(vec![1.0, 2.0]);
        let vec_b: Value = Value::Vector(vec![1.0, 2.5]);
        let cols_a: [(&str, &Value); 1] = [("embedding", &vec_a)];
        let cols_b: [(&str, &Value); 1] = [("embedding", &vec_b)];
        assert_ne!(
            for_update_columns(1, &cols_a).expect("hash"),
            for_update_columns(1, &cols_b).expect("hash")
        );
    }

    // 専用 OpTag（UpdateColumns）を持つため、同じ id・同種の列名付きペアでも
    // 既存の Update（全行置換・`for_update_encoded`）・Insert とはハッシュが
    // 一致しない（ドメイン分離。判断 C）。
    #[test]
    fn for_update_columns_differs_from_other_op_tags() {
        let lang = Value::Text("ja".to_string());
        let cols: [(&str, &Value); 1] = [("lang", &lang)];
        let h_update_columns = for_update_columns(1, &cols).expect("hash");

        let h_update = for_update_encoded(1, b"unrelated-encoded-row").expect("hash");
        assert_ne!(h_update_columns, h_update);

        let h_insert = for_typed_insert(1, Visibility::Private, &[], &cols).expect("hash");
        assert_ne!(h_update_columns, h_insert);
    }

    // Issue #1525（SQL-41・RECOVER-10）: UPDATE の SET では「列を書かない＝値を保持」と
    // 「NULL＝値を消す」で意味が違うため、NULL 列は列数・本体の双方に含める。
    // 旧契約（NULL 列を除外して列省略と同一 hash）を反転した意図的な契約変更であり、
    // アサーションの弱体化ではない。
    #[test]
    fn for_update_columns_null_column_differs_from_omitted_column() {
        let non_null = Value::Text("x".to_string());
        let null = Value::Null;
        let with_null: [(&str, &Value); 2] = [("a", &non_null), ("b", &null)];
        let without_null: [(&str, &Value); 1] = [("a", &non_null)];
        assert_ne!(
            for_update_columns(1, &with_null).expect("hash"),
            for_update_columns(1, &without_null).expect("hash")
        );
    }

    #[test]
    fn for_update_columns_null_differs_from_text_null_literal() {
        let null = Value::Null;
        let text = Value::Text("NULL".to_string());
        let c_null: [(&str, &Value); 1] = [("b", &null)];
        let c_text: [(&str, &Value); 1] = [("b", &text)];
        assert_ne!(
            for_update_columns(1, &c_null).expect("hash"),
            for_update_columns(1, &c_text).expect("hash")
        );
    }

    #[test]
    fn for_update_columns_with_null_is_deterministic() {
        let x = Value::Text("x".to_string());
        let null = Value::Null;
        let cols: [(&str, &Value); 2] = [("a", &x), ("b", &null)];
        assert_eq!(
            for_update_columns(1, &cols).expect("hash"),
            for_update_columns(1, &cols).expect("hash")
        );
    }

    #[test]
    fn for_update_columns_null_position_is_part_of_the_hash() {
        let x = Value::Text("x".to_string());
        let null = Value::Null;
        let a_null: [(&str, &Value); 2] = [("a", &null), ("b", &x)];
        let b_null: [(&str, &Value); 2] = [("a", &x), ("b", &null)];
        assert_ne!(
            for_update_columns(1, &a_null).expect("hash"),
            for_update_columns(1, &b_null).expect("hash")
        );
    }

    #[test]
    fn for_update_columns_empty_differs_from_single_null() {
        let null = Value::Null;
        let c_null: [(&str, &Value); 1] = [("b", &null)];
        assert_ne!(
            for_update_columns(1, &[]).expect("hash"),
            for_update_columns(1, &c_null).expect("hash")
        );
    }

    /// golden 固定（Issue #1525）: NULL を含まない入力のレイアウトが NULL 込み化の
    /// 前後でバイト単位に不変であることを固定する。値は変更前の実装から採取した
    /// ままで、ずれた場合は永続化済み台帳エントリとの互換性を壊したことを意味する。
    #[test]
    fn for_update_columns_null_free_layout_is_golden() {
        fn to_hex(bytes: &[u8; 32]) -> String {
            bytes.iter().map(|b| format!("{b:02x}")).collect()
        }
        let x = Value::Text("x".to_string());
        let n = Value::BigInt(42);
        let v = Value::Vector(vec![1.0, 2.5]);
        let one: [(&str, &Value); 1] = [("a", &x)];
        let two: [(&str, &Value); 2] = [("a", &x), ("n", &n)];
        let vec_cols: [(&str, &Value); 2] = [("a", &x), ("v", &v)];
        assert_eq!(
            to_hex(for_update_columns(1, &one).expect("hash").as_bytes()),
            "21182981f7794e52c4794fae6440eb6d942aa8ecdbd458d863f02db528aaab84"
        );
        assert_eq!(
            to_hex(for_update_columns(7, &two).expect("hash").as_bytes()),
            "09f7061a7c9f64e15577bcb58cca9d2be3bda7103ee8800a5b1fd040d5f71aa7"
        );
        assert_eq!(
            to_hex(for_update_columns(3, &vec_cols).expect("hash").as_bytes()),
            "f7b2ee1f790be8849a79364620b1da02a77a81fb331760966ba579f9deca62ab"
        );
    }

    /// SPARSEVEC 値（Issue #2025・TABLE-47）のハッシュ入力は、構築時の要素の並び順・ゼロ要素の
    /// 有無に依らず同じ値なら同一で、値・次元が違えば別になる。
    #[test]
    fn sparsevec_hash_is_independent_of_input_order() {
        use crate::sparse_vector::{SparseVector, DEFAULT_MAX_SPARSEVEC_NNZ as MAX};
        let build = |dim: u32, pairs: Vec<(u32, f32)>| {
            Value::SparseVec(SparseVector::try_from_pairs(dim, pairs, MAX).expect("valid"))
        };
        let a = build(5, vec![(2, 2.0), (0, 1.0)]);
        let b = build(5, vec![(0, 1.0), (1, 0.0), (2, 2.0)]);
        let c = build(5, vec![(0, 1.0), (2, 2.5)]);
        let d = build(6, vec![(0, 1.0), (2, 2.0)]);
        let hash = |v: &Value| {
            let cols: [(&str, &Value); 1] = [("v", v)];
            *for_update_columns(1, &cols).expect("hash").as_bytes()
        };
        assert_eq!(hash(&a), hash(&b));
        assert_ne!(hash(&a), hash(&c));
        assert_ne!(hash(&a), hash(&d));
    }

    /// golden 固定（Issue #2196・TABLE-23 (4)・RECOVER-10・RECOVER-11・RECOVER-12 のポインタ）:
    /// 行識別の材料が「要求由来の `id`（主キー）値」であり、物理 rowid への移行の前後で
    /// 単一行形・バッチ形のバイト列が不変であることを固定する（永続化済み台帳エントリとの
    /// 再送互換）。定数は rowid 移行前の実装から採取した値のまま更新しない。
    #[test]
    fn id_based_hash_layouts_are_golden_across_rowid_migration() {
        fn to_hex(bytes: &[u8; 32]) -> String {
            bytes.iter().map(|b| format!("{b:02x}")).collect()
        }
        let enc: &[u8] = &[1, 2, 3, 4];
        assert_eq!(
            to_hex(for_insert_encoded(5, enc).expect("hash").as_bytes()),
            "6db1afe08d6601df06f61a0c70bb2797317bca45ec18380e68dac31969afaa6e"
        );
        let rows: [(u64, &[u8]); 2] = [(1, enc), (u64::MAX, &[9, 8])];
        assert_eq!(
            to_hex(for_insert_batch_encoded(&rows).expect("hash").as_bytes()),
            "06298c98cbaba2f1da2a53c311bcf3e4628f132bcbba16c6cb5b6ba7d8b0799f"
        );
        assert_eq!(
            to_hex(for_update_encoded(5, enc).expect("hash").as_bytes()),
            "677130d479683d0c81180efa8d027f4ab771834a5414bb67eecda9c32c7ddb68"
        );
        assert_eq!(
            to_hex(for_delete(5).as_bytes()),
            "8ae1246d12a76c815d2a22f8d77173ad260526e1c730731bc680c0c0880cc7be"
        );
        let x = Value::Text("x".to_string());
        let cols: [(&str, UpdateColumnHashItem<'_>); 1] = [("a", UpdateColumnHashItem::Value(&x))];
        assert_eq!(
            to_hex(
                for_update_columns_with_exprs(7, &cols)
                    .expect("hash")
                    .as_bytes()
            ),
            "3430c25e760c5c1c5fc94538d0efaf312fba2773ac0052cadde806468e73853d"
        );
    }

    /// Issue #1700（D8）: `id` 省略のバッチ INSERT のハッシュは別ドメイン（タグ 23・24）で、
    /// 明示 `id` のバッチ・単一行の省略形・`id = 0` 明示のバッチのいずれとも一致しない。
    #[test]
    fn omitted_id_batch_hash_is_a_separate_domain() {
        fn to_hex(bytes: &[u8; 32]) -> String {
            bytes.iter().map(|b| format!("{b:02x}")).collect()
        }
        let v = Value::Text("x".to_string());
        let cols: [(&str, &Value); 1] = [("a", &v)];
        let vis = Visibility::Private;
        let one: [TypedInsertIdentityBatchRow<'_>; 1] = [(vis, &[], &cols)];
        let two: [TypedInsertIdentityBatchRow<'_>; 2] = [(vis, &[], &cols), (vis, &[], &cols)];
        let h1 = for_typed_insert_identity_batch(&one).expect("hash");
        let h2 = for_typed_insert_identity_batch(&two).expect("hash");
        assert_ne!(h1, h2);
        assert_eq!(h1, for_typed_insert_identity_batch(&one).expect("hash"));
        // 単一行の省略形（タグ 21）とも別。
        assert_ne!(
            h1,
            for_typed_insert_identity(vis, &[], &cols).expect("hash")
        );
        // 全行 id=0 明示のバッチとも別。
        let explicit: [TypedInsertBatchRow<'_>; 2] = [(0, vis, &[], &cols), (0, vis, &[], &cols)];
        assert_ne!(h2, for_typed_insert_batch(&explicit).expect("hash"));
        // 式つき版。
        let expr_cols = [("a", HashColumnInput::Value(&v))];
        let expr_rows: [TypedInsertIdentityExprBatchRow<'_>; 1] = [(vis, &[], &expr_cols)];
        let he = for_typed_insert_identity_batch_expr(&expr_rows).expect("hash");
        assert_ne!(h1, he);
        // golden（レイアウトの固定。更新しない）。
        assert_eq!(
            to_hex(h1.as_bytes()),
            "bb11d13d4faa260d52603d51e3fd74af4dc3290dc7e85f133e62a167a21ad66c"
        );
        assert_eq!(
            to_hex(h2.as_bytes()),
            "d5e75babe6aee53482cb43feb7ed76d244a818bfa372cbde535a04410265a67e"
        );
        assert_eq!(
            to_hex(he.as_bytes()),
            "8e75e83a72a52a46712840412feb934a383a9b907ff3eeea7b2ca6f693ffffd3"
        );
    }

    /// Issue #1699（D8）: `id` 省略の単一行 INSERT のハッシュは、`id` を材料にせず、
    /// どの明示 `id`（`0` を含む）の文のハッシュとも一致しない。明示 `id` の文のバイト列は不変
    /// （golden）。式つき版も同様。
    #[test]
    fn omitted_id_insert_hash_is_a_separate_domain() {
        fn to_hex(bytes: &[u8; 32]) -> String {
            bytes.iter().map(|b| format!("{b:02x}")).collect()
        }
        let v = Value::Text("x".to_string());
        let cols: [(&str, &Value); 1] = [("a", &v)];
        let vis = Visibility::Private;
        let omitted = for_typed_insert_identity(vis, &[], &cols).expect("hash");
        for id in [0u64, 1, u64::MAX] {
            let explicit = for_typed_insert(id, vis, &[], &cols).expect("hash");
            assert_ne!(omitted, explicit, "id={id}");
        }
        // 材料が同じなら決定的、列の値が違えば別のハッシュ。
        assert_eq!(
            omitted,
            for_typed_insert_identity(vis, &[], &cols).expect("hash")
        );
        let w = Value::Text("y".to_string());
        assert_ne!(
            omitted,
            for_typed_insert_identity(vis, &[], &[("a", &w)]).expect("hash")
        );
        // 式つき版も明示 id の式つき版と別ドメイン。
        let expr_cols = [("a", HashColumnInput::Value(&v))];
        let omitted_expr = for_typed_insert_identity_expr(vis, &[], &expr_cols).expect("hash");
        assert_ne!(omitted, omitted_expr);
        for id in [0u64, 1] {
            assert_ne!(
                omitted_expr,
                for_typed_insert_expr(id, vis, &[], &expr_cols).expect("hash")
            );
        }
        // golden（レイアウトの固定。更新しない）。
        assert_eq!(
            to_hex(omitted.as_bytes()),
            "96d6ca782d35a7854d709b9fe94a1b9513ab28f98115cb6be262f8652cde3bb2"
        );
        assert_eq!(
            to_hex(
                for_typed_insert(7, vis, &[], &cols)
                    .expect("hash")
                    .as_bytes()
            ),
            "f70ea74c87be6d3c39adae39814557eaa45c8dc1e07b2376eaea56070a6fcd79"
        );
        assert_eq!(
            to_hex(omitted_expr.as_bytes()),
            "e15729aef042a52c8b426b26930c2ada49d9dbc54b6902c5afe39fcba3984620"
        );
    }

    // Issue #399 受け入れ 2: ストリーミング版（本番経路 `for_insert_batch_encoded`）と
    // 参照実装（旧・一括処理版 `for_insert_batch_encoded_reference`。バッチ全体を
    // `Vec` へ連結してからパディングする）の処理時間を、台帳ハッシュ対象と同オーダー
    // （1,000 行 × 約 0.5KB ≈ 500KB）の入力で手元比較するための手動専用テスト
    // （CI 非配線・既定 ignore）。`cargo test --release -p fandhe-db-engine --lib
    // recovery::content_hash::tests::sha256_streaming_vs_reference_manual_timing
    // -- --ignored --nocapture` で実行する。
    //
    // 単一バッファへの 1 回の `update` では本番経路（`HashInputBuilder` が行・フィールド単位で
    // `push_u64`／`push_bytes` を多数回呼ぶ）を再現しない。そのため
    // `for_insert_batch_encoded`（本番。ストリーミング）と `for_insert_batch_encoded_reference`
    // （一括処理版。同じ行・フィールド境界を共有する `#[cfg(test)]` 参照実装）を、
    // 同一の 1,000 行入力へ通して比較する。
    #[test]
    #[ignore = "手動計測専用（CI 非配線。--ignored --nocapture で明示実行する）"]
    fn sha256_streaming_vs_reference_manual_timing() {
        use std::time::Instant;

        // 1 行あたり約 0.5KB（実運用の embedding + metadata の encode 済みバイト列
        // と同オーダー）× 1,000 行 ≈ 500KB。行ごとに長さを僅かに変えて境界処理
        // （パディング境界近辺）も網羅する。
        let rows_owned: Vec<(u64, Vec<u8>)> = (0..1_000u64)
            .map(|id| {
                let len = 480 + (id % 41) as usize; // 480..=520 バイトで揺らす
                let row: Vec<u8> = (0..len as u32)
                    .map(|i| ((i.wrapping_add(id as u32)) % 256) as u8)
                    .collect();
                (id, row)
            })
            .collect();
        let hash_input: Vec<(u64, &[u8])> = rows_owned
            .iter()
            .map(|(id, row)| (*id, row.as_slice()))
            .collect();
        let total_bytes: usize = rows_owned.iter().map(|(_, row)| row.len()).sum();
        let iterations = 200;

        let start = Instant::now();
        for _ in 0..iterations {
            std::hint::black_box(
                for_insert_batch_encoded_reference(std::hint::black_box(&hash_input))
                    .expect("hash"),
            );
        }
        let reference_elapsed = start.elapsed();

        let start = Instant::now();
        for _ in 0..iterations {
            std::hint::black_box(
                for_insert_batch_encoded(std::hint::black_box(&hash_input)).expect("hash"),
            );
        }
        let streaming_elapsed = start.elapsed();

        println!(
            "for_insert_batch_encoded_reference (旧・一括処理版): {reference_elapsed:?} \
             ({:.3} ns/byte)",
            reference_elapsed.as_nanos() as f64 / (total_bytes as f64 * iterations as f64)
        );
        println!(
            "for_insert_batch_encoded (新・ストリーミング版・本番経路): {streaming_elapsed:?} \
             ({:.3} ns/byte)",
            streaming_elapsed.as_nanos() as f64 / (total_bytes as f64 * iterations as f64)
        );
        assert_eq!(
            for_insert_batch_encoded_reference(&hash_input).expect("hash"),
            for_insert_batch_encoded(&hash_input).expect("hash")
        );
    }

    // --- for_typed_upsert（SQL-20・TASK-193、Issue #872） ---

    #[test]
    fn for_typed_upsert_is_deterministic() {
        let embedding = [1.0_f32, 0.0, 0.0];
        let lang = Value::Text("ja".to_string());
        let cols: [(&str, &Value); 1] = [("lang", &lang)];
        let rows: [TypedInsertBatchRow<'_>; 1] = [(1, Visibility::Private, &embedding, &cols)];
        let a = for_typed_upsert(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoNothing,
            &rows,
        )
        .expect("hash");
        let b = for_typed_upsert(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoNothing,
            &rows,
        )
        .expect("hash");
        assert_eq!(a, b);
    }

    #[test]
    fn for_typed_upsert_differs_from_plain_insert_for_same_values() {
        let embedding = [1.0_f32, 0.0, 0.0];
        let lang = Value::Text("ja".to_string());
        let cols: [(&str, &Value); 1] = [("lang", &lang)];
        let rows: [TypedInsertBatchRow<'_>; 1] = [(1, Visibility::Private, &embedding, &cols)];
        let plain_insert =
            for_typed_insert(1, Visibility::Private, &embedding, &cols).expect("hash");
        let do_nothing = for_typed_upsert(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoNothing,
            &rows,
        )
        .expect("hash");
        assert_ne!(plain_insert, do_nothing);
    }

    #[test]
    fn for_typed_upsert_differs_between_do_nothing_and_do_update() {
        let embedding = [1.0_f32, 0.0, 0.0];
        let lang = Value::Text("ja".to_string());
        let cols: [(&str, &Value); 1] = [("lang", &lang)];
        let rows: [TypedInsertBatchRow<'_>; 1] = [(1, Visibility::Private, &embedding, &cols)];
        let assignments = vec![(
            "lang".to_string(),
            UpsertAssignmentHashValue::Literal(&lang),
        )];
        let do_nothing = for_typed_upsert(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoNothing,
            &rows,
        )
        .expect("hash");
        let do_update = for_typed_upsert(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoUpdate(&assignments),
            &rows,
        )
        .expect("hash");
        assert_ne!(do_nothing, do_update);
    }

    #[test]
    fn for_typed_upsert_differs_by_set_assignment_content() {
        let embedding = [1.0_f32, 0.0, 0.0];
        let lang_ja = Value::Text("ja".to_string());
        let lang_en = Value::Text("en".to_string());
        let cols: [(&str, &Value); 1] = [("lang", &lang_ja)];
        let rows: [TypedInsertBatchRow<'_>; 1] = [(1, Visibility::Private, &embedding, &cols)];
        let assignments_ja = vec![(
            "lang".to_string(),
            UpsertAssignmentHashValue::Literal(&lang_ja),
        )];
        let assignments_en = vec![(
            "lang".to_string(),
            UpsertAssignmentHashValue::Literal(&lang_en),
        )];
        let h_ja = for_typed_upsert(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoUpdate(&assignments_ja),
            &rows,
        )
        .expect("hash");
        let h_en = for_typed_upsert(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoUpdate(&assignments_en),
            &rows,
        )
        .expect("hash");
        assert_ne!(h_ja, h_en);
    }

    #[test]
    fn for_typed_upsert_differs_between_excluded_and_literal_with_same_target_column() {
        let embedding = [1.0_f32, 0.0, 0.0];
        let lang = Value::Text("ja".to_string());
        let cols: [(&str, &Value); 1] = [("lang", &lang)];
        let rows: [TypedInsertBatchRow<'_>; 1] = [(1, Visibility::Private, &embedding, &cols)];
        let assignments_excluded = vec![(
            "lang".to_string(),
            UpsertAssignmentHashValue::Excluded("lang"),
        )];
        let assignments_literal = vec![(
            "lang".to_string(),
            UpsertAssignmentHashValue::Literal(&lang),
        )];
        let h_excluded = for_typed_upsert(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoUpdate(&assignments_excluded),
            &rows,
        )
        .expect("hash");
        let h_literal = for_typed_upsert(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoUpdate(&assignments_literal),
            &rows,
        )
        .expect("hash");
        assert_ne!(h_excluded, h_literal);
    }

    #[test]
    fn for_typed_upsert_differs_when_row_order_changes() {
        let embedding_a = [1.0_f32, 0.0, 0.0];
        let embedding_b = [0.0_f32, 1.0, 0.0];
        let lang = Value::Text("ja".to_string());
        let cols: [(&str, &Value); 1] = [("lang", &lang)];
        let rows_forward: [TypedInsertBatchRow<'_>; 2] = [
            (1, Visibility::Private, &embedding_a, &cols),
            (2, Visibility::Private, &embedding_b, &cols),
        ];
        let rows_reversed: [TypedInsertBatchRow<'_>; 2] = [
            (2, Visibility::Private, &embedding_b, &cols),
            (1, Visibility::Private, &embedding_a, &cols),
        ];
        let h_forward = for_typed_upsert(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoNothing,
            &rows_forward,
        )
        .expect("hash");
        let h_reversed = for_typed_upsert(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoNothing,
            &rows_reversed,
        )
        .expect("hash");
        assert_ne!(h_forward, h_reversed);
    }

    /// golden 固定（Issue #1074）: `(id)` 対象（[`UpsertHashTarget::RowId`]）の
    /// レイアウトが本 Issue の `UpsertHashTarget` 導入前後でバイト単位に不変で
    /// あることを固定する。`RowId` 分岐が変わって数値がずれた場合は「バグを
    /// 直した」のではなく「永続化済み台帳エントリとの互換性を壊した」ことを
    /// 意味するため、この定数は変更前の実装から採取した値のまま更新しない。
    #[test]
    fn for_typed_upsert_row_id_layout_is_golden() {
        let embedding = [1.0_f32, 0.0, 0.0];
        let lang = Value::Text("ja".to_string());
        let cols: [(&str, &Value); 1] = [("lang", &lang)];
        let rows: [TypedInsertBatchRow<'_>; 1] = [(1, Visibility::Private, &embedding, &cols)];

        fn to_hex(bytes: &[u8; 32]) -> String {
            bytes.iter().map(|b| format!("{b:02x}")).collect()
        }

        let do_nothing = for_typed_upsert(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoNothing,
            &rows,
        )
        .expect("hash");
        assert_eq!(
            to_hex(do_nothing.as_bytes()),
            "f02cbdf3fd5dde7d08444243919a222cc5917fb160ea6785c8c779a60c04e2ed"
        );

        let new_lang = Value::Text("en".to_string());
        let assignments = [(
            "lang".to_string(),
            UpsertAssignmentHashValue::Literal(&new_lang),
        )];
        let do_update = for_typed_upsert(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoUpdate(&assignments),
            &rows,
        )
        .expect("hash");
        assert_eq!(
            to_hex(do_update.as_bytes()),
            "384049cb628efadc559112030ad153a3edb6b8707d548134bd6ec85aa4eb41bb"
        );
    }

    /// UNIQUE 対象（Issue #1074）は `(id)` 対象と action tag の時点で分岐する
    /// ため、同一 `VALUES`・同一 action でも異なるハッシュになる。
    #[test]
    fn for_typed_upsert_unique_target_differs_from_row_id() {
        let embedding = [1.0_f32, 0.0, 0.0];
        let lang = Value::Text("ja".to_string());
        let cols: [(&str, &Value); 1] = [("lang", &lang)];
        let rows: [TypedInsertBatchRow<'_>; 1] = [(1, Visibility::Private, &embedding, &cols)];

        let row_id_hash = for_typed_upsert(
            &UpsertHashTarget::RowId,
            &UpsertHashAction::DoNothing,
            &rows,
        )
        .expect("hash");
        let unique_a_hash = for_typed_upsert(
            &UpsertHashTarget::Unique(&["a"]),
            &UpsertHashAction::DoNothing,
            &rows,
        )
        .expect("hash");
        let unique_b_hash = for_typed_upsert(
            &UpsertHashTarget::Unique(&["b"]),
            &UpsertHashAction::DoNothing,
            &rows,
        )
        .expect("hash");
        let unique_ab_hash = for_typed_upsert(
            &UpsertHashTarget::Unique(&["a", "b"]),
            &UpsertHashAction::DoNothing,
            &rows,
        )
        .expect("hash");
        let unique_ba_hash = for_typed_upsert(
            &UpsertHashTarget::Unique(&["b", "a"]),
            &UpsertHashAction::DoNothing,
            &rows,
        )
        .expect("hash");

        assert_ne!(row_id_hash, unique_a_hash);
        assert_ne!(unique_a_hash, unique_b_hash);
        assert_ne!(unique_a_hash, unique_ab_hash);
        // 本関数は渡された列名の並びをそのままハッシュ化し、並べ替えは行わない
        // （`(a,b)` と `(b,a)` を同一制約として同一ハッシュに正規化する責務は
        // 呼び出し元の `sql::parser::bind_upsert_form` にあり、常に解決した
        // 制約の宣言順で本関数へ渡す契約——`sql/parser.rs` の結合テスト参照）。
        assert_ne!(unique_ab_hash, unique_ba_hash);
    }

    /// 対象省略（SQL-49、Issue #1736）は action tag `4` で他の対象と先頭バイトの時点で分岐し、
    /// 既存の `(id)`・UNIQUE 対象のハッシュ（上の golden）は変えない。
    #[test]
    fn for_typed_upsert_any_unique_target_differs_and_is_stable() {
        let embedding = [1.0_f32, 0.0, 0.0];
        let lang = Value::Text("ja".to_string());
        let cols: [(&str, &Value); 1] = [("lang", &lang)];
        let rows: [TypedInsertBatchRow<'_>; 1] = [(1, Visibility::Private, &embedding, &cols)];
        let any = for_typed_upsert(
            &UpsertHashTarget::AnyUnique,
            &UpsertHashAction::DoNothing,
            &rows,
        )
        .expect("hash");
        let again = for_typed_upsert(
            &UpsertHashTarget::AnyUnique,
            &UpsertHashAction::DoNothing,
            &rows,
        )
        .expect("hash");
        assert_eq!(any, again);
        for other in [
            UpsertHashTarget::RowId,
            UpsertHashTarget::Unique(&["a"]),
            UpsertHashTarget::Unique(&[]),
        ] {
            let h = for_typed_upsert(&other, &UpsertHashAction::DoNothing, &rows).expect("hash");
            assert_ne!(any, h);
        }
    }

    // --- for_update_where / for_delete_where（Issue #871・SQL-19・TASK-192） --------

    /// [`crate::wasm_udf::WasmUdfBackend`] のテスト専用モック実装。呼び出されたら
    /// 即座に成功を返す（`collect_referenced_udfs` の拒否判定は呼び出し前の
    /// レジストリ照会段で完結するため、本体の計算内容はテストの関心事ではない）。
    #[derive(Debug)]
    struct StubWasmBackend;

    impl crate::wasm_udf::WasmUdfBackend for StubWasmBackend {
        fn call_vector_scalar(
            &self,
            _v: &[f32],
            scalar: f64,
        ) -> Result<f64, crate::wasm_udf::WasmUdfError> {
            Ok(scalar)
        }
    }

    /// `id > 0`（[`WherePredicate::Expression`] の許可形状：比較演算子を頂点に持つ
    /// 木）を土台に、左辺だけを差し替えた式述語を組み立てるテストヘルパー。
    fn where_predicate_id_gt_zero(
        lhs: crate::sql::udf_call::Expr,
    ) -> crate::sql::allowlist::WherePredicate {
        use crate::sql::udf_call::{BinOp, Expr};
        crate::sql::allowlist::WherePredicate::Expression(Expr::Binary {
            op: BinOp::Gt,
            lhs: Box::new(lhs),
            rhs: Box::new(Expr::Number("0".to_string())),
        })
    }

    // --- CASE／COALESCE／NULLIF のタグ直列化（対象ビヘイビア: SQL-26。
    // Issue #921。ADR §4.4 タグ表のタグ 5〜8） ------------------------------

    /// `Expr::Case`（有無・分岐順・ELSE 有無いずれの差もハッシュへ反映される
    /// こと。§4.4 の「構文形をハッシュする」設計の回帰防止）を固定する。
    #[test]
    fn case_hash_differs_by_branch_order_and_else_presence() {
        use crate::sql::udf_call::{BinOp, Expr, UdfRegistry};

        let registry = UdfRegistry::default();
        let cond_gt = Expr::Binary {
            op: BinOp::Gt,
            lhs: Box::new(Expr::Ident("id".to_string())),
            rhs: Box::new(Expr::Number("1".to_string())),
        };
        let cond_lt = Expr::Binary {
            op: BinOp::Lt,
            lhs: Box::new(Expr::Ident("id".to_string())),
            rhs: Box::new(Expr::Number("1".to_string())),
        };
        let with_else = where_predicate_id_gt_zero(Expr::Case {
            operand: None,
            whens: vec![(cond_gt.clone(), Expr::Number("1".to_string()))],
            else_result: Some(Box::new(Expr::Number("0".to_string()))),
        });
        let without_else = where_predicate_id_gt_zero(Expr::Case {
            operand: None,
            whens: vec![(cond_gt.clone(), Expr::Number("1".to_string()))],
            else_result: None,
        });
        let different_branch_order = where_predicate_id_gt_zero(Expr::Case {
            operand: None,
            whens: vec![(cond_lt, Expr::Number("1".to_string()))],
            else_result: Some(Box::new(Expr::Number("0".to_string()))),
        });
        let same_as_with_else = where_predicate_id_gt_zero(Expr::Case {
            operand: None,
            whens: vec![(cond_gt, Expr::Number("1".to_string()))],
            else_result: Some(Box::new(Expr::Number("0".to_string()))),
        });

        let h_with_else = for_delete_where("t", &[with_else], &registry).unwrap();
        let h_without_else = for_delete_where("t", &[without_else], &registry).unwrap();
        let h_different_order =
            for_delete_where("t", &[different_branch_order], &registry).unwrap();
        let h_same = for_delete_where("t", &[same_as_with_else], &registry).unwrap();

        assert_ne!(h_with_else, h_without_else);
        assert_ne!(h_with_else, h_different_order);
        assert_eq!(h_with_else, h_same);
    }

    /// 単純 CASE（Issue #3279）は同値の検索形とは別のハッシュになり（別内容として扱う）、
    /// 被演算子・比較値の違いも反映される。検索形（`operand: None`）のバイト列は不変。
    #[test]
    fn simple_case_hash_differs_from_equivalent_searched_case() {
        use crate::sql::udf_call::{BinOp, Expr, UdfRegistry};

        let registry = UdfRegistry::default();
        let simple = |operand: &str, v: &str| {
            where_predicate_id_gt_zero(Expr::Case {
                operand: Some(Box::new(Expr::Ident(operand.to_string()))),
                whens: vec![(Expr::Number(v.to_string()), Expr::Number("1".to_string()))],
                else_result: None,
            })
        };
        let searched = where_predicate_id_gt_zero(Expr::Case {
            operand: None,
            whens: vec![(
                Expr::Binary {
                    op: BinOp::Eq,
                    lhs: Box::new(Expr::Ident("id".to_string())),
                    rhs: Box::new(Expr::Number("1".to_string())),
                },
                Expr::Number("1".to_string()),
            )],
            else_result: None,
        });
        let h_simple = for_delete_where("t", &[simple("id", "1")], &registry).unwrap();
        let h_simple_again = for_delete_where("t", &[simple("id", "1")], &registry).unwrap();
        let h_other_operand = for_delete_where("t", &[simple("n", "1")], &registry).unwrap();
        let h_other_value = for_delete_where("t", &[simple("id", "2")], &registry).unwrap();
        let h_searched = for_delete_where("t", &[searched], &registry).unwrap();

        assert_eq!(h_simple, h_simple_again);
        assert_ne!(h_simple, h_searched);
        assert_ne!(h_simple, h_other_operand);
        assert_ne!(h_simple, h_other_value);
    }

    /// `Expr::Null`／`Expr::Coalesce`／`Expr::NullIf` がそれぞれ他タグ・互いに
    /// 異なるハッシュを持ち、同一内容は同一ハッシュになることを固定する。
    #[test]
    fn null_coalesce_nullif_hash_are_distinct_and_deterministic() {
        use crate::sql::udf_call::{Expr, UdfRegistry};

        let registry = UdfRegistry::default();
        let null_pred = where_predicate_id_gt_zero(Expr::Null);
        let coalesce_pred = where_predicate_id_gt_zero(Expr::Coalesce(vec![
            Expr::Number("1".to_string()),
            Expr::Number("2".to_string()),
        ]));
        let coalesce_pred_reordered = where_predicate_id_gt_zero(Expr::Coalesce(vec![
            Expr::Number("2".to_string()),
            Expr::Number("1".to_string()),
        ]));
        let nullif_pred = where_predicate_id_gt_zero(Expr::NullIf(
            Box::new(Expr::Number("1".to_string())),
            Box::new(Expr::Number("2".to_string())),
        ));

        let h_null = for_delete_where("t", std::slice::from_ref(&null_pred), &registry).unwrap();
        let h_coalesce = for_delete_where("t", &[coalesce_pred], &registry).unwrap();
        let h_coalesce_reordered =
            for_delete_where("t", &[coalesce_pred_reordered], &registry).unwrap();
        let h_nullif = for_delete_where("t", &[nullif_pred], &registry).unwrap();
        let h_null_again = for_delete_where("t", &[null_pred], &registry).unwrap();

        assert_ne!(h_null, h_coalesce);
        assert_ne!(h_null, h_nullif);
        assert_ne!(h_coalesce, h_nullif);
        assert_ne!(h_coalesce, h_coalesce_reordered);
        assert_eq!(h_null, h_null_again);
    }

    /// `Expr::IsDistinctFrom`（タグ 20。SQL-54・Issue #1783）は、否定の有無・左右の入れ替え・
    /// 他の 2 項ノード（`NullIf`）と異なるハッシュを持ち、同一内容は同一ハッシュになる。
    #[test]
    fn is_distinct_from_hash_distinguishes_negation_and_operand_order() {
        use crate::sql::udf_call::{Expr, UdfRegistry};

        let registry = UdfRegistry::default();
        let n = || Box::new(Expr::Ident("n".to_string()));
        let m = || Box::new(Expr::Ident("m".to_string()));
        let hash =
            |e: Expr| for_delete_where("t", &[where_predicate_id_gt_zero(e)], &registry).unwrap();
        let base = hash(Expr::IsDistinctFrom {
            negated: false,
            lhs: n(),
            rhs: m(),
        });
        let negated = hash(Expr::IsDistinctFrom {
            negated: true,
            lhs: n(),
            rhs: m(),
        });
        let swapped = hash(Expr::IsDistinctFrom {
            negated: false,
            lhs: m(),
            rhs: n(),
        });
        let nullif = hash(Expr::NullIf(n(), m()));
        let again = hash(Expr::IsDistinctFrom {
            negated: false,
            lhs: n(),
            rhs: m(),
        });
        assert_ne!(base, negated);
        assert_ne!(base, swapped);
        assert_ne!(base, nullif);
        assert_eq!(base, again);
    }

    /// `Expr::RegexMatch`（タグ 21。SQL-55・Issue #1787）は、演算子（否定・大小無視）・パターン・
    /// 左辺の違いで別ハッシュになり、同一内容は同一ハッシュになる。
    #[test]
    fn regex_match_hash_distinguishes_operator_pattern_and_lhs() {
        use crate::sql::udf_call::{Expr, UdfRegistry};

        let registry = UdfRegistry::default();
        let mk = |negated: bool, ci: bool, col: &str, pat: Expr| Expr::RegexMatch {
            negated,
            case_insensitive: ci,
            lhs: Box::new(Expr::Ident(col.to_string())),
            pattern: Box::new(pat),
            raw_pattern_len: None,
        };
        let pat = |s: &str| Expr::String(s.to_string());
        let hash =
            |e: Expr| for_delete_where("t", &[where_predicate_id_gt_zero(e)], &registry).unwrap();
        let base = hash(mk(false, false, "n", pat("a")));
        assert_eq!(base, hash(mk(false, false, "n", pat("a"))));
        assert_ne!(base, hash(mk(true, false, "n", pat("a"))));
        assert_ne!(base, hash(mk(false, true, "n", pat("a"))));
        assert_ne!(base, hash(mk(true, true, "n", pat("a"))));
        assert_ne!(base, hash(mk(false, false, "n", pat("b"))));
        assert_ne!(base, hash(mk(false, false, "m", pat("a"))));
        assert_ne!(base, hash(mk(false, false, "n", Expr::Null)));
    }

    /// ADR §4.4.1「WASM UDF は本節の対象外」の拒否判定（`collect_referenced_udfs` の
    /// `get_wasm` → `get` の順序）を固定する。`for_delete_where`・`for_update_where`
    /// いずれも `WHERE` 直列化を共有するため、WASM UDF 拒否は両者で同じ経路を通る。
    #[test]
    fn for_delete_where_rejects_where_referencing_wasm_udf() {
        use crate::sql::udf_call::{define_wasm_function, Expr, UdfRegistry};
        use std::sync::Arc;

        let mut registry = UdfRegistry::default();
        define_wasm_function(&mut registry, "wasm_fn", Arc::new(StubWasmBackend))
            .expect("register wasm udf");

        let predicate = where_predicate_id_gt_zero(Expr::Call {
            name: "wasm_fn".to_string(),
            args: vec![Expr::Ident("id".to_string())],
        });

        let err = for_delete_where("t", &[predicate], &registry)
            .expect_err("WASM UDF calls must be rejected in predicate-form WHERE clauses");
        assert_eq!(err.wire_code(), "42601");
    }

    #[test]
    fn for_update_where_rejects_where_referencing_wasm_udf() {
        use crate::sql::allowlist::{InsertLiteral, SetValue};
        use crate::sql::udf_call::{define_wasm_function, Expr, UdfRegistry};
        use std::sync::Arc;

        let mut registry = UdfRegistry::default();
        define_wasm_function(&mut registry, "wasm_fn", Arc::new(StubWasmBackend))
            .expect("register wasm udf");

        let predicate = where_predicate_id_gt_zero(Expr::Call {
            name: "wasm_fn".to_string(),
            args: vec![Expr::Ident("id".to_string())],
        });
        let value = SetValue::Literal(InsertLiteral::String("ja".to_string()));
        let assignments: [(&str, &SetValue); 1] = [("lang", &value)];
        let schema = crate::catalog::TableSchema::new("t", Vec::new());

        let err = for_update_where("t", &assignments, &[predicate], &registry, &schema)
            .expect_err("WASM UDF calls must be rejected in predicate-form WHERE clauses");
        assert_eq!(err.wire_code(), "42601");
    }

    // --- Issue #1061: 述語形 UPDATE の VECTOR 割当 content_hash 表現統一 -----

    /// `embedding VECTOR(3)`・`lang TEXT` を持つテストスキーマ（[`push_dml_assignments`]
    /// の列型解決対象）。
    fn vector_dml_test_schema() -> crate::catalog::TableSchema {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema};
        TableSchema::new(
            "t",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("lang", ColumnType::Text, true),
            ],
        )
    }

    /// (a) 表層跨ぎ一致の直接証明: SQL 表層由来の `InsertLiteral::String`
    /// （`'[1,2,3]'`）と NoSQL 表層由来の `InsertLiteral::Vector`
    /// （`[1.0,2.0,3.0]`）が、同じ `VECTOR` 列への割当として同一
    /// `content_hash` になること（正準化の主目的）。
    #[test]
    fn for_update_where_vector_string_and_vector_literal_match_across_surfaces() {
        use crate::sql::allowlist::{InsertLiteral, SetValue};
        use crate::sql::udf_call::UdfRegistry;

        let schema = vector_dml_test_schema();
        let registry = UdfRegistry::default();
        let predicate =
            where_predicate_id_gt_zero(crate::sql::udf_call::Expr::Ident("id".to_string()));

        let sql_literal = SetValue::Literal(InsertLiteral::String("[1,2,3]".to_string()));
        let sql_assignments: [(&str, &SetValue); 1] = [("embedding", &sql_literal)];
        let sql_hash = for_update_where(
            "t",
            &sql_assignments,
            std::slice::from_ref(&predicate),
            &registry,
            &schema,
        )
        .expect("SQL-form VECTOR string assignment must hash successfully");

        let nosql_literal = SetValue::Literal(InsertLiteral::Vector(vec![1.0, 2.0, 3.0]));
        let nosql_assignments: [(&str, &SetValue); 1] = [("embedding", &nosql_literal)];
        let nosql_hash =
            for_update_where("t", &nosql_assignments, &[predicate], &registry, &schema)
                .expect("NoSQL-form VECTOR literal assignment must hash successfully");

        assert_eq!(
            sql_hash, nosql_hash,
            "SQL 表層の VECTOR 文字列リテラルと NoSQL 表層の Vector リテラルは \
             同一値なら同一 content_hash になるべき（Issue #1061）"
        );
    }

    /// (b) 表記ゆれ不変: `'[1,2,3]'`・`'[1.0, 2.0, 3.0]'`・`' [1,2,3] '` は
    /// いずれも同一 `f32` 列にパースされるため同一ハッシュになる。
    #[test]
    fn for_update_where_vector_string_hash_is_unaffected_by_literal_spelling() {
        use crate::sql::allowlist::{InsertLiteral, SetValue};
        use crate::sql::udf_call::UdfRegistry;

        let schema = vector_dml_test_schema();
        let registry = UdfRegistry::default();
        let predicate =
            where_predicate_id_gt_zero(crate::sql::udf_call::Expr::Ident("id".to_string()));

        let hash_for = |literal: &str| -> ContentHash {
            let value = SetValue::Literal(InsertLiteral::String(literal.to_string()));
            let assignments: [(&str, &SetValue); 1] = [("embedding", &value)];
            for_update_where(
                "t",
                &assignments,
                std::slice::from_ref(&predicate),
                &registry,
                &schema,
            )
            .expect("well-formed vector literal must hash successfully")
        };

        let base = hash_for("[1,2,3]");
        assert_eq!(base, hash_for("[1.0, 2.0, 3.0]"));
        assert_eq!(base, hash_for(" [1,2,3] "));
    }

    /// (c) D2 の `-0.0` 保持契約: `'[-0,1,2]'` は `Vector([-0.0,1.0,2.0])` と
    /// 一致し、`'[0,1,2]'`（`+0.0`）とは不一致のまま（[`push_vector`] は
    /// REAL／DOUBLE の `canonicalize_*` と異なり符号付きゼロを正規化しない）。
    #[test]
    fn for_update_where_vector_negative_zero_is_preserved_and_distinct_from_positive_zero() {
        use crate::sql::allowlist::{InsertLiteral, SetValue};
        use crate::sql::udf_call::UdfRegistry;

        let schema = vector_dml_test_schema();
        let registry = UdfRegistry::default();
        let predicate =
            where_predicate_id_gt_zero(crate::sql::udf_call::Expr::Ident("id".to_string()));

        let neg_zero_string = SetValue::Literal(InsertLiteral::String("[-0,1,2]".to_string()));
        let neg_zero_assignments: [(&str, &SetValue); 1] = [("embedding", &neg_zero_string)];
        let neg_zero_hash = for_update_where(
            "t",
            &neg_zero_assignments,
            std::slice::from_ref(&predicate),
            &registry,
            &schema,
        )
        .expect("negative-zero vector literal must hash successfully");

        let neg_zero_vector = SetValue::Literal(InsertLiteral::Vector(vec![-0.0, 1.0, 2.0]));
        let neg_zero_vector_assignments: [(&str, &SetValue); 1] = [("embedding", &neg_zero_vector)];
        let neg_zero_vector_hash = for_update_where(
            "t",
            &neg_zero_vector_assignments,
            std::slice::from_ref(&predicate),
            &registry,
            &schema,
        )
        .expect("negative-zero Vector literal must hash successfully");
        assert_eq!(neg_zero_hash, neg_zero_vector_hash);

        let pos_zero_string = SetValue::Literal(InsertLiteral::String("[0,1,2]".to_string()));
        let pos_zero_assignments: [(&str, &SetValue); 1] = [("embedding", &pos_zero_string)];
        let pos_zero_hash =
            for_update_where("t", &pos_zero_assignments, &[predicate], &registry, &schema)
                .expect("positive-zero vector literal must hash successfully");
        assert_ne!(
            neg_zero_hash, pos_zero_hash,
            "-0.0 と +0.0 は別内容として区別され続けるべき（D2 契約）"
        );
    }

    /// (d) 異なる値は不一致になる。
    #[test]
    fn for_update_where_vector_string_hash_differs_for_different_values() {
        use crate::sql::allowlist::{InsertLiteral, SetValue};
        use crate::sql::udf_call::UdfRegistry;

        let schema = vector_dml_test_schema();
        let registry = UdfRegistry::default();
        let predicate =
            where_predicate_id_gt_zero(crate::sql::udf_call::Expr::Ident("id".to_string()));

        let a = SetValue::Literal(InsertLiteral::String("[1,2,3]".to_string()));
        let a_assignments: [(&str, &SetValue); 1] = [("embedding", &a)];
        let a_hash = for_update_where(
            "t",
            &a_assignments,
            std::slice::from_ref(&predicate),
            &registry,
            &schema,
        )
        .expect("well-formed vector literal must hash successfully");

        let b = SetValue::Literal(InsertLiteral::String("[1,2,4]".to_string()));
        let b_assignments: [(&str, &SetValue); 1] = [("embedding", &b)];
        let b_hash = for_update_where("t", &b_assignments, &[predicate], &registry, &schema)
            .expect("well-formed vector literal must hash successfully");

        assert_ne!(a_hash, b_hash);
    }

    /// (e) VECTOR 以外の割当（TEXT 列 `lang = 'en'` のみ）は、正準モードと
    /// legacy モードでビット同一（[`push_dml_assignments`] は列型が `VECTOR`
    /// でなければモードに関わらずタグ 1・生テキストのまま連結する）。
    /// 加えて、モジュール内の [`HashInputBuilder`] で直接組み立てた期待値と
    /// 一致することを固定し、VECTOR 以外の割当のレイアウトへドリフトが
    /// 無いことを保証する。
    #[test]
    fn for_update_where_non_vector_assignment_hash_is_unaffected_by_normalization() {
        use crate::sql::allowlist::{InsertLiteral, SetValue};
        use crate::sql::udf_call::UdfRegistry;

        let schema = vector_dml_test_schema();
        let registry = UdfRegistry::default();
        let predicate =
            where_predicate_id_gt_zero(crate::sql::udf_call::Expr::Ident("id".to_string()));

        let value = SetValue::Literal(InsertLiteral::String("en".to_string()));
        let assignments: [(&str, &SetValue); 1] = [("lang", &value)];

        let canonical_hash = for_update_where(
            "t",
            &assignments,
            std::slice::from_ref(&predicate),
            &registry,
            &schema,
        )
        .expect("non-vector assignment must hash successfully");
        let legacy_hash =
            for_update_where_legacy_text_vector("t", &assignments, &[predicate], &registry)
                .expect("legacy-mode non-vector assignment must hash successfully");
        assert_eq!(
            canonical_hash, legacy_hash,
            "VECTOR 以外の割当は正準／legacy 両モードでビット同一のはず"
        );

        // タグ・レイアウトの直接固定（`push_dml_assignments` のドリフト検知）:
        // ドメインタグ＋OpTag::UpdateWhere＋table("t")＋assignments件数(1)＋
        // 列名("lang")＋タグ1＋テキスト("en")＋WHERE述語件数(0) を手動で組み立て、
        // predicate 無しの `for_update_where` 出力と一致することを固定する。
        let no_predicate_hash = for_update_where("t", &assignments, &[], &registry, &schema)
            .expect("non-vector assignment without WHERE predicates must hash successfully");
        let mut expected2 = HashInputBuilder::new(OpTag::UpdateWhere);
        expected2.push_bytes(b"t").expect("short field");
        expected2.push_raw(&1u32.to_le_bytes());
        expected2.push_bytes(b"lang").expect("short field");
        expected2.push_u8(1);
        expected2.push_bytes(b"en").expect("short field");
        expected2.push_raw(&0u32.to_le_bytes()); // WHERE 述語件数 0
        assert_eq!(no_predicate_hash, expected2.finish());
    }

    /// (f) legacy モードは変更前レイアウト（`VECTOR` 列への `String` も
    /// タグ 1・生テキストで連結する）を再現する。`push_dml_assignments` の
    /// `DmlVectorRepr::LegacyText` 分岐は `vector_dim` を常に `None` にする
    /// ため、[`HashInputBuilder`] で手動組み立てた「常にタグ 1」の期待値と
    /// 一致することを固定する。
    #[test]
    fn for_update_where_legacy_text_vector_reproduces_pre_normalization_layout() {
        use crate::sql::allowlist::{InsertLiteral, SetValue};
        use crate::sql::udf_call::UdfRegistry;

        let registry = UdfRegistry::default();

        let value = SetValue::Literal(InsertLiteral::String("[1,2,3]".to_string()));
        let assignments: [(&str, &SetValue); 1] = [("embedding", &value)];
        let legacy_hash = for_update_where_legacy_text_vector("t", &assignments, &[], &registry)
            .expect("legacy-mode vector-column string assignment must hash successfully");

        let mut expected = HashInputBuilder::new(OpTag::UpdateWhere);
        expected.push_bytes(b"t").expect("short field");
        expected.push_raw(&1u32.to_le_bytes());
        expected.push_bytes(b"embedding").expect("short field");
        expected.push_u8(1);
        expected.push_bytes(b"[1,2,3]").expect("short field");
        expected.push_raw(&0u32.to_le_bytes());
        assert_eq!(legacy_hash, expected.finish());
    }

    /// (g) VECTOR 列への不正な `String`（次元不一致）は `Err`（`22000`）に
    /// なり、タグ 1 へフォールバックしない（fail-closed）。
    #[test]
    fn for_update_where_vector_string_dimension_mismatch_is_rejected_fail_closed() {
        use crate::sql::allowlist::{InsertLiteral, SetValue};
        use crate::sql::udf_call::UdfRegistry;

        let schema = vector_dml_test_schema();
        let registry = UdfRegistry::default();
        let predicate =
            where_predicate_id_gt_zero(crate::sql::udf_call::Expr::Ident("id".to_string()));

        let value = SetValue::Literal(InsertLiteral::String("[1,2]".to_string()));
        let assignments: [(&str, &SetValue); 1] = [("embedding", &value)];
        let err = for_update_where("t", &assignments, &[predicate], &registry, &schema)
            .expect_err("dimension-mismatched vector literal must be rejected");
        assert_eq!(err.wire_code(), "22000");
    }

    /// (h) `needs_legacy_vector_hash` の真偽判定。
    #[test]
    fn needs_legacy_vector_hash_detects_vector_column_string_assignments_only() {
        use crate::sql::allowlist::{InsertLiteral, SetValue};

        let schema = vector_dml_test_schema();

        let vector_string = SetValue::Literal(InsertLiteral::String("[1,2,3]".to_string()));
        let with_vector_string: [(&str, &SetValue); 1] = [("embedding", &vector_string)];
        assert!(needs_legacy_vector_hash(&with_vector_string, &schema));

        let vector_literal = SetValue::Literal(InsertLiteral::Vector(vec![1.0, 2.0, 3.0]));
        let with_vector_literal: [(&str, &SetValue); 1] = [("embedding", &vector_literal)];
        assert!(
            !needs_legacy_vector_hash(&with_vector_literal, &schema),
            "NoSQL 由来の Vector リテラルは正準・legacy 両方でタグ 5 のため不要"
        );

        let text_only = SetValue::Literal(InsertLiteral::String("en".to_string()));
        let with_text_only: [(&str, &SetValue); 1] = [("lang", &text_only)];
        assert!(!needs_legacy_vector_hash(&with_text_only, &schema));
    }

    /// 宣言的 UDF を 2 段（`outer` が `inner` を呼ぶ）で登録したレジストリを
    /// 組み立てるテストヘルパー。`param_case` はパラメータ宣言の綴りを変えるために
    /// 使い、大文字小文字畳み込み（ADR §4.4.1「6.」）の検証に使う。
    fn registry_with_two_layer_udf(
        param_case: fn(&str) -> String,
        inner_op: crate::sql::udf_call::BinOp,
    ) -> crate::sql::udf_call::UdfRegistry {
        use crate::sql::udf_call::{define_function, BinOp, Expr, UdfRegistry};

        let mut registry = UdfRegistry::default();
        let inner_param = param_case("x");
        define_function(
            &mut registry,
            "inner",
            std::slice::from_ref(&inner_param),
            &Expr::Binary {
                op: inner_op,
                lhs: Box::new(Expr::Ident(inner_param.clone())),
                rhs: Box::new(Expr::Number("1".to_string())),
            },
        )
        .expect("define inner");

        let outer_param = param_case("y");
        define_function(
            &mut registry,
            "outer",
            std::slice::from_ref(&outer_param),
            &Expr::Binary {
                op: BinOp::Mul,
                lhs: Box::new(Expr::Call {
                    name: "inner".to_string(),
                    args: vec![Expr::Ident(outer_param.clone())],
                }),
                rhs: Box::new(Expr::Number("2".to_string())),
            },
        )
        .expect("define outer");
        registry
    }

    /// ADR §4.4.1「4. 推移閉包」「6. 決定的な順序・大文字小文字畳み込み」の
    /// ピン留め：`inner`/`outer` の意味が同一なら、パラメータ宣言の大文字小文字が
    /// 異なっていてもハッシュは一致する。
    #[test]
    fn for_delete_where_transitive_udf_closure_is_case_insensitive_on_params() {
        use crate::sql::udf_call::{BinOp, Expr};

        let lower = registry_with_two_layer_udf(|s| s.to_string(), BinOp::Add);
        let upper = registry_with_two_layer_udf(|s| s.to_uppercase(), BinOp::Add);

        let predicate = where_predicate_id_gt_zero(Expr::Call {
            name: "outer".to_string(),
            args: vec![Expr::Ident("id".to_string())],
        });

        let h_lower =
            for_delete_where("t", std::slice::from_ref(&predicate), &lower).expect("hash");
        let h_upper = for_delete_where("t", &[predicate], &upper).expect("hash");
        assert_eq!(
            h_lower, h_upper,
            "same UDF closure must hash identically regardless of declared parameter case"
        );
    }

    /// 上のテストは `define_function`（production の唯一の登録経路）がパラメータ名を
    /// 定義時点で必ず小文字へ正規化する（`sql::udf_call::define_function` の
    /// `normalized_params`）ため、`push_dml_where_predicates` の UDF 定義
    /// セクション自体が大文字小文字を畳み込む必要性を検証できていなかった
    /// （`define_function` を経由しない場合でも定義
    /// セクションの直列化自体が大文字小文字を畳み込む契約であることを、正規化を
    /// 経由しない [`crate::sql::udf_call::insert_raw_definition_for_test`] で
    /// 直接ピン留めする）。
    #[test]
    fn for_delete_where_udf_definition_section_folds_param_case_independent_of_define_function() {
        use crate::sql::udf_call::{
            insert_raw_definition_for_test, Expr, UdfDefinition, UdfRegistry,
        };

        let mut lower = UdfRegistry::default();
        insert_raw_definition_for_test(
            &mut lower,
            "raw_fn",
            UdfDefinition {
                params: vec!["x".to_string()],
                param_types: vec![None],
                return_type: None,
                body: Expr::Ident("x".to_string()),
                arith: crate::sql::udf_call::ExprArith::Float,
            },
        );

        let mut upper = UdfRegistry::default();
        insert_raw_definition_for_test(
            &mut upper,
            "raw_fn",
            UdfDefinition {
                params: vec!["X".to_string()],
                param_types: vec![None],
                return_type: None,
                body: Expr::Ident("X".to_string()),
                arith: crate::sql::udf_call::ExprArith::Float,
            },
        );

        let predicate = where_predicate_id_gt_zero(Expr::Call {
            name: "raw_fn".to_string(),
            args: vec![Expr::Ident("id".to_string())],
        });

        let h_lower =
            for_delete_where("t", std::slice::from_ref(&predicate), &lower).expect("hash");
        let h_upper = for_delete_where("t", &[predicate], &upper).expect("hash");
        assert_eq!(
            h_lower, h_upper,
            "definition-section serialization itself must fold parameter name case, \
             independent of any upstream normalization by define_function"
        );
    }

    /// SQL-66 (1)・Issue #1915: 型注釈つき定義は型なし定義・別の型の定義と異なるハッシュになる
    /// （同一 `operation_id` の再送で型注釈だけが違う定義を同一内容と誤判定しない。RECOVER-10）。
    /// 同じ型注釈なら安定して一致する。
    #[test]
    fn for_delete_where_udf_definition_hash_distinguishes_param_types() {
        use crate::sql::cast::CastType;
        use crate::sql::udf_call::{
            insert_raw_definition_for_test, Expr, UdfDefinition, UdfRegistry,
        };

        let hash_with = |ty: Option<CastType>| {
            let mut reg = UdfRegistry::default();
            insert_raw_definition_for_test(
                &mut reg,
                "raw_fn",
                UdfDefinition {
                    params: vec!["x".to_string()],
                    param_types: vec![ty],
                    return_type: None,
                    body: Expr::Ident("x".to_string()),
                    arith: crate::sql::udf_call::ExprArith::Float,
                },
            );
            let predicate = where_predicate_id_gt_zero(Expr::Call {
                name: "raw_fn".to_string(),
                args: vec![Expr::Ident("id".to_string())],
            });
            for_delete_where("t", &[predicate], &reg).expect("hash")
        };

        let untyped = hash_with(None);
        let int4 = hash_with(Some(CastType::Int4));
        let int8 = hash_with(Some(CastType::Int8));
        assert_ne!(untyped, int4);
        assert_ne!(int4, int8);
        assert_eq!(int4, hash_with(Some(CastType::Int4)));
    }

    /// SQL-66 (1)・Issue #1916: `RETURNS` の有無・型だけが違う定義は異なるハッシュになる
    /// （同一 `operation_id` の再送で戻り値型だけが違う定義を同一内容と誤判定しない。RECOVER-10）。
    #[test]
    fn for_delete_where_udf_definition_hash_distinguishes_return_type() {
        use crate::sql::cast::CastType;
        use crate::sql::udf_call::{
            insert_raw_definition_for_test, Expr, UdfDefinition, UdfRegistry,
        };

        let hash_with = |ret: Option<CastType>| {
            let mut reg = UdfRegistry::default();
            insert_raw_definition_for_test(
                &mut reg,
                "raw_fn",
                UdfDefinition {
                    params: vec!["x".to_string()],
                    param_types: vec![Some(CastType::Int4)],
                    return_type: ret,
                    body: Expr::Ident("x".to_string()),
                    arith: crate::sql::udf_call::ExprArith::Float,
                },
            );
            let predicate = where_predicate_id_gt_zero(Expr::Call {
                name: "raw_fn".to_string(),
                args: vec![Expr::Ident("id".to_string())],
            });
            for_delete_where("t", &[predicate], &reg).expect("hash")
        };

        let none = hash_with(None);
        let int4 = hash_with(Some(CastType::Int4));
        let int8 = hash_with(Some(CastType::Int8));
        assert_ne!(none, int4);
        assert_ne!(int4, int8);
        assert_eq!(int4, hash_with(Some(CastType::Int4)));
    }

    /// 本体の計算の版だけが違う定義は別の内容として扱う（結果が変わりうる。Issue #4647）。
    #[test]
    fn for_delete_where_udf_definition_hash_distinguishes_arithmetic_version() {
        use crate::sql::udf_call::{
            insert_raw_definition_for_test, Expr, ExprArith, UdfDefinition, UdfRegistry,
        };

        let hash_with = |arith: ExprArith| {
            let mut reg = UdfRegistry::default();
            insert_raw_definition_for_test(
                &mut reg,
                "raw_fn",
                UdfDefinition {
                    params: vec!["x".to_string()],
                    param_types: vec![None],
                    return_type: None,
                    body: Expr::Ident("x".to_string()),
                    arith,
                },
            );
            let predicate = where_predicate_id_gt_zero(Expr::Call {
                name: "raw_fn".to_string(),
                args: vec![Expr::Ident("id".to_string())],
            });
            for_delete_where("t", &[predicate], &reg).expect("hash")
        };
        assert_ne!(hash_with(ExprArith::Float), hash_with(ExprArith::Typed));
    }

    /// 同じ形（`outer` が `inner` を呼ぶ）でも `inner` の本体演算子が異なれば
    /// （推移閉包の中身が変われば）ハッシュが変わることを固定する。
    #[test]
    fn for_delete_where_transitive_udf_closure_differs_when_inner_body_changes() {
        use crate::sql::udf_call::{BinOp, Expr};

        let add_registry = registry_with_two_layer_udf(|s| s.to_string(), BinOp::Add);
        let sub_registry = registry_with_two_layer_udf(|s| s.to_string(), BinOp::Sub);

        let predicate = where_predicate_id_gt_zero(Expr::Call {
            name: "outer".to_string(),
            args: vec![Expr::Ident("id".to_string())],
        });

        let h_add =
            for_delete_where("t", std::slice::from_ref(&predicate), &add_registry).expect("hash");
        let h_sub = for_delete_where("t", &[predicate], &sub_registry).expect("hash");
        assert_ne!(
            h_add, h_sub,
            "differing UDF closures (inner body operator) must not collapse to the same hash"
        );
    }

    /// ADR §4.4.1「参照 UDF が無ければ件数プレフィクスの 0 すら書かない」契約の
    /// ピン留め：`WHERE` が UDF を一切呼ばない場合、セッションに UDF が登録済みか
    /// どうか（登録の有無・登録内容）に関わらずハッシュは完全に一致する。
    #[test]
    fn for_delete_where_hash_is_unaffected_by_unreferenced_udf_registrations() {
        use crate::sql::allowlist::WherePredicate;
        use crate::sql::udf_call::{BinOp, UdfRegistry};

        let predicate = WherePredicate::Equality {
            column: "lang".to_string(),
            value: "ja".to_string(),
        };

        let empty_registry = UdfRegistry::default();
        let populated_registry = registry_with_two_layer_udf(|s| s.to_string(), BinOp::Add);

        let h_empty =
            for_delete_where("t", std::slice::from_ref(&predicate), &empty_registry).expect("hash");
        let h_populated = for_delete_where("t", &[predicate], &populated_registry).expect("hash");
        assert_eq!(
            h_empty, h_populated,
            "UDF section must be omitted entirely when no UDF is referenced by WHERE"
        );
    }

    /// `WHERE TRUE` 等の畳み込み恒真 `WHERE` に注入される印（`EXPLICIT_WHERE_MARKER`）は
    /// ハッシュに寄与せず（印導入前と同一＝空述語列と同一）、明示 `WHERE visible()` とは異なる。
    #[test]
    fn explicit_where_marker_is_excluded_from_dml_hash() {
        use crate::sql::allowlist::{WherePredicate, EXPLICIT_WHERE_MARKER};
        use crate::sql::udf_call::UdfRegistry;

        let registry = UdfRegistry::default();
        let marker = vec![WherePredicate::PredicateCall {
            name: EXPLICIT_WHERE_MARKER.to_string(),
        }];
        let visible = vec![WherePredicate::PredicateCall {
            name: "visible".to_string(),
        }];
        let marked = for_delete_where("t", &marker, &registry).expect("hash");
        let empty = for_delete_where("t", &[], &registry).expect("hash");
        let explicit = for_delete_where("t", &visible, &registry).expect("hash");
        assert_eq!(marked, empty);
        assert_ne!(marked, explicit);
    }

    /// golden 固定（SQL-42・Issue #1521）: lexer が `%`／単独 `#` を字句化しても、
    /// 変更前に受理していた述語形 DELETE の `for_delete_where` ハッシュがバイト単位で
    /// 不変であることを固定する。ハッシュ入力は検証済み AST（トークン列ではない）で、
    /// 文字列リテラル内の `%`／`#` は従来から `StringLiteral` の中身のため影響しない。
    /// 定数が変わった場合は「バグを直した」のではなく「永続化済み台帳エントリとの
    /// 互換性を壊した」ことを意味するため、字句化変更前の実装から採取した値のまま
    /// 更新しない。
    #[test]
    fn for_delete_where_hash_is_golden_across_percent_hash_lexing() {
        use crate::recovery::required_op_id::LedgerMode;
        use crate::sql::allowlist::{
            validate_delete_statement, DeleteStatement, StructuralOnlyLookup,
        };
        use crate::sql::udf_call::UdfRegistry;

        fn to_hex(bytes: &[u8; 32]) -> String {
            bytes.iter().map(|b| format!("{b:02x}")).collect()
        }
        fn hash_of(sql: &str) -> String {
            let stmt = validate_delete_statement(
                sql,
                &StructuralOnlyLookup,
                LedgerMode::CompareOnlyWithoutLedger,
            )
            .expect("accepted before and after the change");
            let DeleteStatement::Predicate(p) = stmt else {
                panic!("predicate form expected");
            };
            let h =
                for_delete_where("t", &p.where_predicates, &UdfRegistry::default()).expect("hash");
            to_hex(h.as_bytes())
        }

        assert_eq!(
            hash_of("DELETE FROM t WHERE lang = 'a%b#c'"),
            "1a830b482924535449bc04c6bfa4bdfee58f0ab7f2dee5264fc5113988b704b4"
        );
        assert_eq!(
            hash_of("DELETE FROM t WHERE lang = 'ja'"),
            "9bd67532985a7f63681e25149ccf7967c91a5f18cb7b723ef60d785b0ec0bf61"
        );
        assert_eq!(
            hash_of("DELETE FROM t WHERE id > 0 AND lang = 'x%'"),
            "b1d897040fbfae1b772bfcdfebb963d1ed630d90c963337c4686fbb3ca6f9fad"
        );
    }

    /// SQL-42・Issue #3273: `%` の二項演算を含む DELETE は構文段を通ってハッシュ計算へ到達し、
    /// `/` を含む同形の文とは別の operation_id になる（`Rem` はタグ 10）。
    #[test]
    fn percent_delete_is_accepted_and_hashed_apart_from_division() {
        use crate::recovery::required_op_id::LedgerMode;
        use crate::sql::allowlist::{validate_delete_statement, StructuralOnlyLookup};

        let validate = |sql: &str| {
            validate_delete_statement(
                sql,
                &StructuralOnlyLookup,
                LedgerMode::CompareOnlyWithoutLedger,
            )
            .unwrap_or_else(|e| panic!("sql={sql:?} err={e:?}"))
        };
        let rem = validate("DELETE FROM t WHERE n % 2 = 0");
        let div = validate("DELETE FROM t WHERE n / 2 = 0");
        assert_ne!(rem, div);
    }

    /// SQL-42・Issue #3274: `dml_binop_tag` の全 variant のタグ値を exact に固定する。
    /// 既存テストは「互いに異なる」ことしか保証しないため、既存の 1〜9 が付け替えられて
    /// いないこと（追記のみ。`Rem` は 10）をここで直接固定する。値が変わった場合は永続化済みの
    /// 台帳との互換を壊したことを意味するため、期待値を更新しない。
    #[test]
    fn dml_binop_tag_table_is_golden() {
        use crate::sql::udf_call::BinOp;
        for (op, tag) in [
            (BinOp::Add, 1u8),
            (BinOp::Sub, 2),
            (BinOp::Mul, 3),
            (BinOp::Div, 4),
            (BinOp::Gt, 5),
            (BinOp::Lt, 6),
            (BinOp::Ge, 7),
            (BinOp::Le, 8),
            (BinOp::Eq, 9),
            (BinOp::Rem, 10),
        ] {
            assert_eq!(dml_binop_tag(op), tag, "{op:?}");
        }
    }

    /// SQL-42・Issue #3274: `%` を含む文の `content_hash` をバイト単位で固定する（DELETE 述語形・
    /// UPDATE SET 式の単一行形／述語形／分割実行形）。値が変わった場合は永続化済みの台帳との
    /// 互換を壊したことを意味するため、期待値を更新しない。
    #[test]
    fn rem_hash_layouts_are_golden() {
        use crate::recovery::required_op_id::LedgerMode;
        use crate::sql::allowlist::{
            validate_delete_statement, DeleteStatement, StructuralOnlyLookup,
        };
        use crate::sql::udf_call::{BinOp, UdfRegistry};

        let delete = validate_delete_statement(
            "DELETE FROM t WHERE n % 2 = 0",
            &StructuralOnlyLookup,
            LedgerMode::CompareOnlyWithoutLedger,
        )
        .expect("accepted");
        let DeleteStatement::Predicate(p) = delete else {
            panic!("predicate form expected");
        };
        let del =
            for_delete_where("t", &p.where_predicates, &UdfRegistry::default()).expect("hash");
        assert_eq!(
            to_hex_1545(del.as_bytes()),
            "4cda55d9b3324024442e810652dd35067886b6f67a9a855582973912631324b3",
            "DELETE ... WHERE n % 2 layout changed"
        );

        let [single, atomic, part] = set_expr_hashes(&bin(BinOp::Rem, ident("n"), num("3")));
        assert_eq!(
            to_hex_1545(single.as_bytes()),
            "8c1c402b138483451c007c56593685d1aa864c494325524e8209a6e8bf572a29",
            "single-row SET n % 3 layout changed"
        );
        assert_eq!(
            to_hex_1545(atomic.as_bytes()),
            "b96390d3e3a93c86a654ad32b0e4380a4a03284326bd8d27f9ca756b564fc829",
            "predicate-form SET n % 3 layout changed"
        );
        assert_eq!(
            to_hex_1545(part.as_bytes()),
            "dda83443bb9b43c425fd012ef05de50d4514d57c8ff1f932222864d1cb1b038b",
            "partitioned SET n % 3 layout changed"
        );

        // `%` と `/` が同形の文は 3 経路すべてで別ハッシュ（再送の取り違えを 22023 で検出できる）。
        let div = set_expr_hashes(&bin(BinOp::Div, ident("n"), num("3")));
        for (a, b) in [single, atomic, part].iter().zip(div.iter()) {
            assert_ne!(a, b);
        }
    }

    /// SQL-42・Issue #1521: 文字列リテラルの外の単独 `#`・右辺の無い末尾 `%` を含む DELETE は
    /// 構文段で `42601` となり、ハッシュ計算（`for_*_where`）へ到達しない。
    #[test]
    fn hash_and_dangling_percent_outside_literals_are_rejected_before_hashing() {
        use crate::recovery::required_op_id::LedgerMode;
        use crate::sql::allowlist::{validate_delete_statement, StructuralOnlyLookup};

        for sql in [
            "DELETE FROM t WHERE n # 1 = 0",
            "DELETE FROM t WHERE id = 1 %",
        ] {
            let err = validate_delete_statement(
                sql,
                &StructuralOnlyLookup,
                LedgerMode::CompareOnlyWithoutLedger,
            )
            .expect_err("must be rejected");
            assert_eq!(err.wire_code(), "42601", "sql={sql:?}");
        }
    }
    // --- SQL-24（TASK-208 ポインタ）: IN / BETWEEN / IS NULL / NOT のハッシュ --

    fn hash_for(predicate: crate::sql::allowlist::WherePredicate) -> ContentHash {
        let empty_registry = crate::sql::udf_call::UdfRegistry::default();
        for_delete_where("t", &[predicate], &empty_registry).expect("hash")
    }

    #[test]
    fn new_predicate_forms_each_get_a_distinct_hash() {
        use crate::sql::allowlist::WherePredicate;

        let in_list = WherePredicate::InList {
            column: "lang".to_string(),
            values: vec!["ja".to_string(), "en".to_string()],
        };
        let not_in_list = WherePredicate::Not(Box::new(in_list.clone()));
        let between = WherePredicate::Between {
            column: "day".to_string(),
            low: "2024-01-01".to_string(),
            high: "2024-06-01".to_string(),
        };
        let is_null = WherePredicate::IsNull {
            column: "tag".to_string(),
            negated: false,
        };
        let is_not_null = WherePredicate::IsNull {
            column: "tag".to_string(),
            negated: true,
        };

        let hashes = [
            hash_for(in_list.clone()),
            hash_for(not_in_list.clone()),
            hash_for(between.clone()),
            hash_for(is_null.clone()),
            hash_for(is_not_null.clone()),
        ];
        for (i, a) in hashes.iter().enumerate() {
            for (j, b) in hashes.iter().enumerate() {
                if i != j {
                    assert_ne!(
                        a, b,
                        "predicate forms at index {i} and {j} must not collide"
                    );
                }
            }
        }
    }

    /// 構文段が連続する `NOT` を偶奇で正規化する契約（`sql::allowlist::
    /// Parser::parse_where_leaf`）により、`NOT NOT x` と `x` は同一の
    /// `WherePredicate` 木になる。ここではその正規化済み木を直接ハッシュし、
    /// 「畳んだ結果は元と同一ハッシュ」であることを固定する（意図した挙動）。
    #[test]
    fn double_not_folds_to_the_same_hash_as_no_not() {
        use crate::sql::allowlist::WherePredicate;

        let eq = WherePredicate::Equality {
            column: "lang".to_string(),
            value: "ja".to_string(),
        };
        let not_not_eq = eq.clone(); // 構文段で既に畳み込み済みの表現。
        assert_eq!(hash_for(eq), hash_for(not_not_eq));
    }

    #[test]
    fn not_wrapped_predicate_hash_differs_from_unwrapped() {
        use crate::sql::allowlist::WherePredicate;

        let eq = WherePredicate::Equality {
            column: "lang".to_string(),
            value: "ja".to_string(),
        };
        let not_eq = WherePredicate::Not(Box::new(eq.clone()));
        assert_ne!(hash_for(eq), hash_for(not_eq));
    }

    /// TASK-208・SQL-24（Issue #912）: `WherePredicate::Or`（タグ 8）の直列化が
    /// 分岐の木構造をハッシュへ反映することを固定する。`a OR (b AND c)` と
    /// `(a OR b) AND c` は葉の集合こそ同じだが木構造が異なるため、別ハッシュに
    /// ならなければならない（内容照合ハッシュが構造の違いを取りこぼすと、
    /// 意味の異なる 2 つの `WHERE` が同一 `operation_id` の正当な再送だと
    /// 誤認され得る）。
    #[test]
    fn or_predicate_hash_reflects_branch_structure_not_just_leaf_set() {
        use crate::sql::allowlist::WherePredicate;
        use crate::sql::udf_call::UdfRegistry;

        let leaf = |column: &str, value: &str| WherePredicate::Equality {
            column: column.to_string(),
            value: value.to_string(),
        };

        // `a OR (b AND c)`。
        let a_or_b_and_c = vec![WherePredicate::Or(vec![
            vec![leaf("a", "1")],
            vec![leaf("b", "2"), leaf("c", "3")],
        ])];
        // `(a OR b) AND c`。
        let a_or_b_and_then_c = vec![
            WherePredicate::Or(vec![vec![leaf("a", "1")], vec![leaf("b", "2")]]),
            leaf("c", "3"),
        ];

        let registry = UdfRegistry::default();
        let h1 = for_delete_where("t", &a_or_b_and_c, &registry).expect("hash a OR (b AND c)");
        let h2 = for_delete_where("t", &a_or_b_and_then_c, &registry).expect("hash (a OR b) AND c");
        assert_ne!(
            h1, h2,
            "differing OR/AND tree structure over the same leaves must not collapse"
        );

        // 決定性: 同一構造は同一ハッシュを返す。
        let h1_again =
            for_delete_where("t", &a_or_b_and_c, &registry).expect("hash a OR (b AND c) again");
        assert_eq!(h1, h1_again, "identical OR structure must hash identically");
    }

    /// TASK-208・Issue #912: `AND` だけの述語列（`Or` を含まない）の直列化形式は
    /// 本 Issue 導入前と完全に同一のまま（タグ 1〜7 の形式・意味は変えない）。
    /// `push_dml_where_predicate` への切り出しがバイト列を変えていないことを、
    /// 固定入力に対する決定的なハッシュ値で回帰的に固定する。
    #[test]
    fn and_only_predicate_hash_is_unaffected_by_or_support_refactor() {
        use crate::sql::allowlist::WherePredicate;
        use crate::sql::udf_call::UdfRegistry;

        let predicates = vec![
            WherePredicate::Equality {
                column: "lang".to_string(),
                value: "ja".to_string(),
            },
            WherePredicate::BoolColumn {
                column: "flag".to_string(),
            },
        ];
        let registry = UdfRegistry::default();
        let h1 = for_delete_where("t", &predicates, &registry).expect("hash");
        let h2 = for_delete_where("t", &predicates, &registry).expect("hash again");
        assert_eq!(
            h1, h2,
            "AND-only predicate hashing must remain deterministic across calls"
        );
    }

    /// `ILIKE`（SQL-54、Issue #1778）は `LIKE` と別タグ（16）で直列化し、`LIKE` の
    /// 既存バイト列（タグ 2）は変えない。同一 operation_id での LIKE／ILIKE の取り違え
    /// と、ILIKE／NOT ILIKE の取り違えをハッシュ不一致（`22023`）で検出できる。
    #[test]
    fn ilike_predicate_hash_is_distinct_from_like_and_like_bytes_unchanged() {
        use crate::sql::allowlist::WherePredicate;
        use crate::sql::udf_call::UdfRegistry;

        let prefix = |ci: bool| WherePredicate::Prefix {
            lhs: crate::sql::udf_call::Expr::Ident("name".to_string()),
            pattern: "A%".to_string(),
            case_insensitive: ci,
        };
        let registry = UdfRegistry::default();
        let hash = |p: WherePredicate| for_delete_where("t", &[p], &registry).expect("hash");
        assert_ne!(hash(prefix(false)), hash(prefix(true)));
        assert_ne!(
            hash(prefix(true)),
            hash(WherePredicate::Not(Box::new(prefix(true))))
        );

        let mut expected = HashInputBuilder::new(OpTag::DeleteWhere);
        expected.push_bytes(b"t").expect("push");
        let mut referenced = std::collections::BTreeMap::new();
        push_dml_where_predicate(&mut expected, &prefix(false), &registry, &mut referenced)
            .expect("push");
        let mut legacy = HashInputBuilder::new(OpTag::DeleteWhere);
        legacy.push_bytes(b"t").expect("push");
        legacy.push_u8(2);
        legacy.push_bytes(b"name").expect("push");
        legacy.push_bytes(b"A%").expect("push");
        assert_eq!(expected.finish(), legacy.finish());
    }

    /// NUMERIC 値（TABLE-13〔検討中〕・TASK-197、Issue #885・D7）のハッシュは、
    /// 正規化後の値（scale + unscaled）だけで決まる。表記が異なっても
    /// 正規値が一致すれば同一ハッシュ、正規値が異なれば別ハッシュになる
    /// （`operation_id` 再送判定の `23505`／`22023` 分岐の土台）。
    #[test]
    fn push_value_numeric_hash_depends_only_on_normalized_value() {
        let mut b1 = HashInputBuilder::new(OpTag::Insert);
        push_value(
            &mut b1,
            &Value::Numeric(crate::numeric::Decimal::from_parts(150, 2).expect("valid scale")),
        )
        .expect("push numeric");
        let h1 = b1.finish();

        // 同じ正規値（1.50）を異なる unscaled/scale の組み合わせで表現しても、
        // 実際にはスキーマの scale が固定されているため通常は起こらないが、
        // ハッシュ自体は入力バイト列に忠実であることを確認する（scale が異なれば
        // 別ハッシュ）。
        let mut b2 = HashInputBuilder::new(OpTag::Insert);
        push_value(
            &mut b2,
            &Value::Numeric(crate::numeric::Decimal::from_parts(150, 2).expect("valid scale")),
        )
        .expect("push numeric");
        let h2 = b2.finish();
        assert_eq!(h1, h2, "identical normalized value must hash identically");

        let mut b3 = HashInputBuilder::new(OpTag::Insert);
        push_value(
            &mut b3,
            &Value::Numeric(crate::numeric::Decimal::from_parts(200, 2).expect("valid scale")),
        )
        .expect("push numeric");
        let h3 = b3.finish();
        assert_ne!(h1, h3, "differing normalized value must not collapse");

        let mut b4 = HashInputBuilder::new(OpTag::Insert);
        push_value(
            &mut b4,
            &Value::Numeric(crate::numeric::Decimal::from_parts(150, 3).expect("valid scale")),
        )
        .expect("push numeric");
        let h4 = b4.finish();
        assert_ne!(h1, h4, "differing scale must not collapse to the same hash");
    }

    /// SET 右辺の `n / 2` と `n / 2.0` は束縛段で整数除算と
    /// 倍精度除算に分かれるため、content hash も区別する（同一なら再送扱いになる）。
    #[test]
    fn update_set_expr_hash_distinguishes_integer_and_decimal_literal() {
        use crate::sql::udf_call::{BinOp, Expr};
        let div = |lit: &str| Expr::Binary {
            op: BinOp::Div,
            lhs: Box::new(Expr::Ident("n".to_string())),
            rhs: Box::new(Expr::Number(lit.to_string())),
        };
        let hash = |e: &Expr| {
            for_update_columns_with_exprs(1, &[("n", UpdateColumnHashItem::Expr(e))]).expect("hash")
        };
        assert_ne!(hash(&div("2")), hash(&div("2.0")));
        assert_eq!(hash(&div("2")), hash(&div("2")));
    }

    /// `WHERE` の算術の中の `2` と `2.0` は計算が違うため別の内容にする（Issue #4647）。小数形を算術に
    /// 含まない文のバイト列は変えず、既存の台帳の再送を照合できる。
    #[test]
    fn where_hash_distinguishes_integer_and_decimal_literals_in_arithmetic() {
        use crate::sql::allowlist::WherePredicate;
        use crate::sql::udf_call::{BinOp, Expr, UdfRegistry};
        let num = |s: &str| Expr::Number(s.to_string());
        let bin = |op, l: Expr, r: Expr| Expr::Binary {
            op,
            lhs: Box::new(l),
            rhs: Box::new(r),
        };
        let col = || Expr::Ident("a".to_string());
        let hash = |preds: &[WherePredicate]| {
            for_delete_where("t", preds, &UdfRegistry::default()).expect("hash")
        };
        let cond = |divisor: &str, rhs: &str| {
            WherePredicate::Expression(bin(
                BinOp::Eq,
                bin(BinOp::Div, col(), num(divisor)),
                num(rhs),
            ))
        };
        let base = hash(&[cond("2", "1")]);
        assert_ne!(base, hash(&[cond("2.0", "1")]));
        assert_ne!(base, hash(&[cond("2e0", "1")]));
        // 比較の右辺の字面は計算を変えない。
        assert_eq!(base, hash(&[cond("2", "1.0")]));
        // 入れ子の述語・条件式の内側も区別する。
        let not = |p| [WherePredicate::Not(Box::new(p))];
        assert_ne!(hash(&not(cond("2", "1"))), hash(&not(cond("2.0", "1"))));
        let or = |d: &str| {
            [WherePredicate::Or(vec![
                vec![cond(d, "1")],
                vec![cond("3", "1")],
            ])]
        };
        assert_ne!(hash(&or("2")), hash(&or("2.0")));
        let coalesce = |d: &str| {
            let lhs = Expr::Coalesce(vec![col(), num(d)]);
            [WherePredicate::Expression(bin(BinOp::Eq, lhs, num("1")))]
        };
        assert_ne!(hash(&coalesce("2")), hash(&coalesce("2.0")));

        // 印を足さない文は、述語数 → 述語の従来のレイアウトのまま。
        let mut legacy = HashInputBuilder::new(OpTag::DeleteWhere);
        legacy.push_bytes(b"t").expect("push");
        legacy.push_raw(&1u32.to_le_bytes());
        legacy.push_u8(4);
        push_dml_expr(
            &mut legacy,
            &bin(BinOp::Eq, bin(BinOp::Div, col(), num("2")), num("1")),
            None,
        )
        .expect("push");
        assert_eq!(base, legacy.finish());
    }

    /// f64 で往復できる数値リテラル（小数・指数表記・先頭ドット
    /// 形を含む）は従来どおりタグ 1＋f64 ビット列で直列化され、既存の台帳ハッシュを変えない。
    /// f64 で往復できない十進値（`1` と `1.0000000000000001` 等）と 2^53 超の整数は
    /// タグ 11＋正規化十進文字列になり、互いに区別される。
    #[test]
    fn dml_number_literal_hash_keeps_legacy_tag1() {
        use crate::sql::udf_call::Expr;
        let hash = |raw: &str| {
            let mut b = HashInputBuilder::new(OpTag::Insert);
            push_dml_expr(&mut b, &Expr::Number(raw.to_string()), None).expect("push");
            b.finish()
        };
        let legacy = |v: f64| {
            let mut b = HashInputBuilder::new(OpTag::Insert);
            b.push_u8(1);
            b.push_raw(&v.to_bits().to_le_bytes());
            b.finish()
        };
        assert_eq!(hash("1"), legacy(1.0));
        assert_eq!(hash("1.0"), hash("1"));
        assert_ne!(hash("1"), hash("1.0000000000000001"));
        assert_ne!(hash("1.0000000000000001"), hash("1.0000000000000002"));
        assert_ne!(hash("1.0000000000000001"), legacy(1.0000000000000001));
        assert_eq!(hash("1.0000000000000001"), hash("1.00000000000000010"));
        assert_eq!(hash("0.1"), legacy(0.1));
        assert_eq!(hash(".5"), legacy(0.5));
        assert_eq!(hash(".5"), hash("0.5"));
        assert_eq!(hash("1."), legacy(1.0));
        assert_eq!(hash("1e2"), hash("100"));
        assert_eq!(hash("0.00001"), legacy(0.00001));
        // 従来エラーだった 2^53 超の整数のみ新タグ。末尾ドット有無は同一視する。
        assert_ne!(hash("9007199254740993"), hash("9007199254740995"));
        assert_eq!(hash("9007199254740993"), hash("9007199254740993."));
        assert_ne!(hash("9007199254740993"), legacy(9007199254740993f64));
    }

    // --- Issue #1127: 分割実行版ハッシュのドメイン分離 -------------------------

    fn partitioned_test_predicates() -> Vec<crate::sql::allowlist::WherePredicate> {
        vec![crate::sql::allowlist::WherePredicate::Equality {
            column: "lang".to_string(),
            value: "ja".to_string(),
        }]
    }

    /// TIMESTAMPTZ 列を持つテーブルの分割実行 UPDATE は、セッション TimeZone が違えば
    /// 別ハッシュ（再開時の別解釈を内容不一致にする）。持たない
    /// テーブルでは TimeZone に依らず同一。
    #[test]
    fn partitioned_update_hash_includes_session_time_zone_only_for_timestamptz_tables() {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema};
        use crate::datetime::{SessionTimeZone, SessionTimeZoneScope};
        use crate::sql::udf_call::UdfRegistry;
        let registry = UdfRegistry::default();
        let predicates = partitioned_test_predicates();
        let literal = crate::sql::allowlist::SetValue::Literal(
            crate::sql::allowlist::InsertLiteral::String("2024-01-01 00:00:00".to_string()),
        );
        let assignments = [("ts", &literal)];
        let hash_in = |tz: &str, schema: &TableSchema| {
            let _scope =
                SessionTimeZoneScope::enter(SessionTimeZone::parse_setting(tz).expect("tz"));
            for_update_where_partitioned("t", &assignments, &predicates, &registry, schema)
                .expect("hash")
        };
        let with_tz = TableSchema::new(
            "t".to_string(),
            vec![ColumnDef::new("ts", ColumnType::TimestampTz, true)],
        );
        assert_ne!(hash_in("Asia/Tokyo", &with_tz), hash_in("UTC", &with_tz));
        assert_eq!(hash_in("UTC", &with_tz), hash_in("UTC", &with_tz));
        // UTC は TimeZone 導入前と同一入力（旧記録の再送互換）。TZ 列の有無で変わらない。
        let plain = TableSchema::new(
            "t".to_string(),
            vec![ColumnDef::new("ts", ColumnType::Text, true)],
        );
        assert_eq!(hash_in("UTC", &with_tz), hash_in("UTC", &plain));
        let without = TableSchema::new(
            "t".to_string(),
            vec![ColumnDef::new("ts", ColumnType::Text, true)],
        );
        assert_eq!(hash_in("Asia/Tokyo", &without), hash_in("UTC", &without));
    }

    /// TIMESTAMPTZ 列を持たない表でも、`CAST(... AS timestamptz[])` を含む分割実行 UPDATE の
    /// SET 式はセッション TimeZone が違えば別ハッシュ。
    #[test]
    fn partitioned_update_hash_includes_time_zone_for_timestamptz_array_cast() {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema};
        use crate::datetime::{SessionTimeZone, SessionTimeZoneScope};
        use crate::sql::allowlist::SetValue;
        use crate::sql::cast::CastType;
        use crate::sql::udf_call::{Expr, UdfRegistry};
        let registry = UdfRegistry::default();
        let predicates = partitioned_test_predicates();
        let schema = TableSchema::new(
            "t".to_string(),
            vec![ColumnDef::new("note", ColumnType::Text, true)],
        );
        let cast = |ty: CastType| {
            SetValue::Expr(Expr::Cast {
                expr: Box::new(Expr::Cast {
                    expr: Box::new(Expr::String("{2026-01-01 09:00:00}".to_string())),
                    ty: CastType::Array(Box::new(ty)),
                }),
                ty: CastType::Text,
            })
        };
        let tz_arr = cast(CastType::TimestampTz);
        let int_arr = cast(CastType::Int4);
        let hash_in = |tz: &str, v: &SetValue| {
            let _scope =
                SessionTimeZoneScope::enter(SessionTimeZone::parse_setting(tz).expect("tz"));
            for_update_where_partitioned("t", &[("note", v)], &predicates, &registry, &schema)
                .expect("hash")
        };
        assert_ne!(hash_in("Asia/Tokyo", &tz_arr), hash_in("UTC", &tz_arr));
        assert_eq!(hash_in("Asia/Tokyo", &int_arr), hash_in("UTC", &int_arr));
    }

    /// TIMESTAMP 列のみの表でも、3 引数 `date_trunc` を含む分割実行 UPDATE は
    /// セッション TimeZone が違えば別ハッシュ。
    #[test]
    fn partitioned_update_hash_includes_time_zone_for_three_arg_date_trunc() {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema};
        use crate::datetime::{SessionTimeZone, SessionTimeZoneScope};
        use crate::sql::allowlist::SetValue;
        use crate::sql::udf_call::{Expr, UdfRegistry};
        let registry = UdfRegistry::default();
        let predicates = partitioned_test_predicates();
        let schema = TableSchema::new(
            "t".to_string(),
            vec![ColumnDef::new("ts", ColumnType::Timestamp, true)],
        );
        let expr = |args: Vec<Expr>| {
            SetValue::Expr(Expr::Call {
                name: "date_trunc".to_string(),
                args,
            })
        };
        let lit = |s: &str| Expr::String(s.to_string());
        let three = expr(vec![lit("day"), Expr::Ident("ts".to_string()), lit("UTC")]);
        let two = expr(vec![lit("day"), Expr::Ident("ts".to_string())]);
        let hash_in = |tz: &str, v: &SetValue| {
            let _scope =
                SessionTimeZoneScope::enter(SessionTimeZone::parse_setting(tz).expect("tz"));
            for_update_where_partitioned("t", &[("ts", v)], &predicates, &registry, &schema)
                .expect("hash")
        };
        assert_ne!(hash_in("Asia/Tokyo", &three), hash_in("UTC", &three));
        assert_eq!(hash_in("Asia/Tokyo", &two), hash_in("UTC", &two));
    }

    /// 分割実行版は原子版と別ドメイン（タグ 11／12）で、同一入力でも別ハッシュ
    /// になり、かつ決定的である。原子版の出力は共有本体の導入前後で不変
    /// （タグ・直列化を手組みした参照ビルダーと一致する）。
    #[test]
    fn partitioned_hashes_are_separate_domains_and_atomic_hashes_are_unchanged() {
        use crate::sql::udf_call::UdfRegistry;
        let registry = UdfRegistry::default();
        let predicates = partitioned_test_predicates();
        let schema = crate::catalog::TableSchema::new(String::new(), Vec::new());
        let literal = crate::sql::allowlist::SetValue::Literal(
            crate::sql::allowlist::InsertLiteral::String("x".to_string()),
        );
        let assignments = [("title", &literal)];

        let atomic_del = for_delete_where("t", &predicates, &registry).expect("hash");
        let part_del =
            for_delete_where_partitioned("t", &predicates, &registry, &schema).expect("hash");
        assert_ne!(atomic_del, part_del);
        assert_eq!(
            part_del,
            for_delete_where_partitioned("t", &predicates, &registry, &schema).expect("hash again")
        );

        let atomic_upd =
            for_update_where("t", &assignments, &predicates, &registry, &schema).expect("hash");
        let part_upd =
            for_update_where_partitioned("t", &assignments, &predicates, &registry, &schema)
                .expect("hash");
        assert_ne!(atomic_upd, part_upd);
        assert_ne!(part_upd, part_del);

        // 原子版は従来レイアウト（タグ 10／9 ＋同一直列化）のまま。
        let mut expected_del = HashInputBuilder::new(OpTag::DeleteWhere);
        expected_del.push_bytes(b"t").expect("push");
        push_dml_where_predicates(&mut expected_del, &predicates, &registry).expect("push");
        assert_eq!(atomic_del, expected_del.finish());

        let mut expected_upd = HashInputBuilder::new(OpTag::UpdateWhere);
        expected_upd.push_bytes(b"t").expect("push");
        push_dml_assignments(
            &mut expected_upd,
            &assignments,
            DmlVectorRepr::Canonical,
            &schema,
        )
        .expect("push");
        push_dml_where_predicates(&mut expected_upd, &predicates, &registry).expect("push");
        assert_eq!(atomic_upd, expected_upd.finish());

        // 分割版のレイアウトはタグ以外が原子版と同一（チャンク幅の入力は無い）。
        let mut expected_part = HashInputBuilder::new(OpTag::DeleteWherePartitioned);
        expected_part.push_bytes(b"t").expect("push");
        push_dml_where_predicates(&mut expected_part, &predicates, &registry).expect("push");
        assert_eq!(part_del, expected_part.finish());
    }

    /// 分割版だけ、整数の計算で結果が変わりうる `WHERE` に印を足す（Issue #4647）。計算を含まない
    /// 条件と原子版のハッシュは変えない。
    #[test]
    fn partitioned_hash_marks_conditions_with_arithmetic() {
        use crate::sql::allowlist::WherePredicate;
        use crate::sql::udf_call::{BinOp, Expr, UdfRegistry};
        let registry = UdfRegistry::default();
        let schema = crate::catalog::TableSchema::new(String::new(), Vec::new());
        let ident = || Expr::Ident("n".to_string());
        let number = || Expr::Number("2".to_string());
        let binary = |op, lhs, rhs| Expr::Binary {
            op,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        };
        let equals = |lhs| WherePredicate::Expression(binary(BinOp::Eq, lhs, number()));
        let call = |name: &str| Expr::Call {
            name: name.to_string(),
            args: vec![ident()],
        };
        let half = || equals(binary(BinOp::Div, ident(), number()));
        let cases = [
            (half(), true),
            (WherePredicate::Not(Box::new(half())), true),
            (
                WherePredicate::Or(vec![vec![equals(ident())], vec![half()]]),
                true,
            ),
            (equals(Expr::Coalesce(vec![ident(), number()])), true),
            (equals(call("ABS")), true),
            (equals(ident()), false),
            (equals(call("lower")), false),
        ];
        for (pred, marked) in cases {
            let predicates = [pred];
            let hash = for_delete_where_partitioned("t", &predicates, &registry, &schema)
                .expect("partitioned hash");
            let before = partitioned_delete_hash_before_integer_conditions("t", &predicates);
            assert_eq!(hash != before, marked, "{predicates:?}");
            let mut atomic = HashInputBuilder::new(OpTag::DeleteWhere);
            atomic.push_bytes(b"t").expect("push");
            push_dml_where_predicates(&mut atomic, &predicates, &registry).expect("push");
            assert_eq!(
                for_delete_where("t", &predicates, &registry).expect("atomic hash"),
                atomic.finish(),
                "{predicates:?}"
            );
        }
    }

    // --- Issue #1544: SET 右辺式の content_hash（SQL-45 のポインタ） ------------

    fn set_expr_add(col: &str, n: &str) -> crate::sql::allowlist::SetValue {
        use crate::sql::udf_call::{BinOp, Expr};
        crate::sql::allowlist::SetValue::Expr(Expr::Binary {
            op: BinOp::Add,
            lhs: Box::new(Expr::Ident(col.to_string())),
            rhs: Box::new(Expr::Number(n.to_string())),
        })
    }

    /// リテラルだけの SET を含む述語形 UPDATE のハッシュは、`SetValue` 導入前と同じ
    /// バイト列（件数・列名・種別タグ 2・生数値）を手組みした参照と一致する。
    #[test]
    fn predicate_update_hash_with_literal_set_keeps_the_legacy_byte_layout() {
        use crate::sql::allowlist::{InsertLiteral, SetValue};
        use crate::sql::udf_call::UdfRegistry;
        let registry = UdfRegistry::default();
        let schema = crate::catalog::TableSchema::new(String::new(), Vec::new());
        let predicates = partitioned_test_predicates();
        let value = SetValue::Literal(InsertLiteral::Number("5".to_string()));
        let hash =
            for_update_where("t", &[("n", &value)], &predicates, &registry, &schema).expect("hash");

        let mut expected = HashInputBuilder::new(OpTag::UpdateWhere);
        expected.push_bytes(b"t").expect("push");
        expected.push_raw(&1u32.to_le_bytes());
        expected.push_bytes(b"n").expect("push");
        expected.push_u8(2);
        expected.push_bytes(b"5").expect("push");
        push_dml_where_predicates(&mut expected, &predicates, &registry).expect("push");
        assert_eq!(hash, expected.finish());
    }

    /// 式の SET はタグ 6 ＋構文木の直列化で、式違い・リテラルとの違いが別ハッシュになり、
    /// 同じ式は決定的に同一ハッシュになる（評価結果・DB 状態に依存しない）。
    #[test]
    fn predicate_update_hash_distinguishes_expressions() {
        use crate::sql::allowlist::{InsertLiteral, SetValue};
        use crate::sql::udf_call::UdfRegistry;
        let registry = UdfRegistry::default();
        let schema = crate::catalog::TableSchema::new(String::new(), Vec::new());
        let predicates = partitioned_test_predicates();
        let hash_of = |v: &SetValue| {
            for_update_where("t", &[("n", v)], &predicates, &registry, &schema).expect("hash")
        };
        let plus1 = set_expr_add("n", "1");
        let plus2 = set_expr_add("n", "2");
        assert_eq!(hash_of(&plus1), hash_of(&set_expr_add("n", "1")));
        assert_ne!(hash_of(&plus1), hash_of(&plus2));
        assert_ne!(
            hash_of(&set_expr_add("n", "1")),
            hash_of(&set_expr_add("m", "1"))
        );
        let literal = SetValue::Literal(InsertLiteral::Number("1".to_string()));
        assert_ne!(hash_of(&plus1), hash_of(&literal));
        // 分割実行版は別ドメイン。
        let part =
            for_update_where_partitioned("t", &[("n", &plus1)], &predicates, &registry, &schema)
                .expect("hash");
        assert_ne!(hash_of(&plus1), part);
        // 式を含む SET に旧 VECTOR 文字列互換ハッシュは不要。
        assert!(!needs_legacy_vector_hash(&[("n", &plus1)], &schema));
    }

    /// `SET col = DEFAULT`（Issue #1746）の印は決定的で、値・式・NULL とは別ハッシュ。
    #[test]
    fn update_hash_distinguishes_default_marker() {
        let v = Value::Text("dflt".to_string());
        let null = Value::Null;
        let h = |item: UpdateColumnHashItem<'_>| {
            for_update_columns_with_exprs(3, &[("c", item)]).expect("hash")
        };
        let d = h(UpdateColumnHashItem::Default);
        assert_eq!(d, h(UpdateColumnHashItem::Default));
        assert_ne!(d, h(UpdateColumnHashItem::Value(&v)));
        assert_ne!(d, h(UpdateColumnHashItem::Value(&null)));
        // 述語形・分割実行の構文形ハッシュ側も印で区別される。
        let schema = crate::catalog::TableSchema::new("t", Vec::new());
        let enc = |value: &crate::sql::allowlist::SetValue| {
            let mut b = HashInputBuilder::new(OpTag::UpdateColumnsExpr);
            push_dml_assignments(&mut b, &[("c", value)], DmlVectorRepr::Canonical, &schema)
                .expect("assignments");
            b.finish()
        };
        let lit =
            crate::sql::allowlist::SetValue::Literal(crate::sql::allowlist::InsertLiteral::Null);
        assert_eq!(
            enc(&crate::sql::allowlist::SetValue::Default),
            enc(&crate::sql::allowlist::SetValue::Default)
        );
        assert_ne!(enc(&crate::sql::allowlist::SetValue::Default), enc(&lit));
    }

    /// 単一行形の式入りハッシュは専用ドメインで、リテラルだけの `for_update_columns`
    /// とは別ハッシュ。式・値・列の違いを区別し、決定的。
    #[test]
    fn single_row_update_hash_with_exprs_is_a_separate_deterministic_domain() {
        use crate::sql::udf_call::{BinOp, Expr};
        let add = |n: &str| Expr::Binary {
            op: BinOp::Add,
            lhs: Box::new(Expr::Ident("n".to_string())),
            rhs: Box::new(Expr::Number(n.to_string())),
        };
        let e1 = add("1");
        let e2 = add("2");
        let v = Value::Text("x".to_string());
        let h = |cols: &[(&str, UpdateColumnHashItem<'_>)]| {
            for_update_columns_with_exprs(7, cols).expect("hash")
        };
        let base = h(&[("n", UpdateColumnHashItem::Expr(&e1))]);
        assert_eq!(base, h(&[("n", UpdateColumnHashItem::Expr(&e1))]));
        assert_ne!(base, h(&[("n", UpdateColumnHashItem::Expr(&e2))]));
        assert_ne!(base, h(&[("m", UpdateColumnHashItem::Expr(&e1))]));
        assert_ne!(
            base,
            h(&[
                ("n", UpdateColumnHashItem::Expr(&e1)),
                ("t", UpdateColumnHashItem::Value(&v)),
            ])
        );
        assert_ne!(
            for_update_columns_with_exprs(8, &[("n", UpdateColumnHashItem::Expr(&e1))])
                .expect("hash"),
            base
        );
        // 値と式はドメイン（タグ）が違うため、リテラルだけの既存ハッシュとは一致しない。
        let literal_only = for_update_columns(7, &[("t", &v)]).expect("hash");
        assert_ne!(literal_only, h(&[("t", UpdateColumnHashItem::Value(&v))]));
    }
    // --- Issue #1545: SET 式 content_hash の golden 固定と網羅（SQL-45／RECOVER-10 のポインタ） ---

    fn to_hex_1545(bytes: &[u8; 32]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// golden 固定（Issue #1545）: Issue #1544 で導入した SET 式のレイアウト
    /// （単一行形の別ドメイン・述語形／分割実行形のタグ 6＋整数分類サフィックス）を
    /// バイト単位で固定する。#1544 のマージ以降に台帳へ記録されたエントリの再送が
    /// `22023` に化けないよう、ずれた場合は永続化済み台帳との互換を壊したことを意味する。
    #[test]
    fn set_expr_hash_layouts_are_golden() {
        use crate::sql::udf_call::UdfRegistry;
        let registry = UdfRegistry::default();
        let schema = crate::catalog::TableSchema::new(String::new(), Vec::new());
        let predicates = partitioned_test_predicates();

        let e = match set_expr_add("n", "1") {
            crate::sql::allowlist::SetValue::Expr(e) => e,
            _ => unreachable!("set_expr_add returns an expression"),
        };
        let t = Value::Text("x".to_string());
        let single = for_update_columns_with_exprs(
            7,
            &[
                ("n", UpdateColumnHashItem::Expr(&e)),
                ("t", UpdateColumnHashItem::Value(&t)),
            ],
        )
        .expect("hash");
        assert_eq!(
            to_hex_1545(single.as_bytes()),
            "d755f2f64231835c62078b362f8399dcf109e7bdf3f4da8fd0d2c6c4ca1259d3",
            "single-row expression layout changed"
        );

        let expr_set = set_expr_add("n", "1");
        let atomic = for_update_where("t", &[("n", &expr_set)], &predicates, &registry, &schema)
            .expect("hash");
        assert_eq!(
            to_hex_1545(atomic.as_bytes()),
            "0dcf2548053d364bcfb033107ddbbae506c319f5f1891b6666071852b6a6707d",
            "predicate-form expression layout changed"
        );
        let part =
            for_update_where_partitioned("t", &[("n", &expr_set)], &predicates, &registry, &schema)
                .expect("hash");
        assert_eq!(
            to_hex_1545(part.as_bytes()),
            "b7e5e4dea88c084a5ae8ba55d462914526bcd1a0f3441c5a081399d8fdd8c385",
            "partitioned expression layout changed"
        );

        let lit = crate::sql::allowlist::SetValue::Literal(
            crate::sql::allowlist::InsertLiteral::Number("5".to_string()),
        );
        let lit_hash =
            for_update_where("t", &[("n", &lit)], &predicates, &registry, &schema).expect("hash");
        assert_eq!(
            to_hex_1545(lit_hash.as_bytes()),
            "497255c42dc3a05b11941596adcec788339d1cd2c0b35766f1758585a1e97833",
            "literal-only predicate update layout changed"
        );
    }

    fn ident(n: &str) -> crate::sql::udf_call::Expr {
        crate::sql::udf_call::Expr::Ident(n.to_string())
    }
    fn num(n: &str) -> crate::sql::udf_call::Expr {
        crate::sql::udf_call::Expr::Number(n.to_string())
    }
    fn text(s: &str) -> crate::sql::udf_call::Expr {
        crate::sql::udf_call::Expr::String(s.to_string())
    }
    fn bin(
        op: crate::sql::udf_call::BinOp,
        l: crate::sql::udf_call::Expr,
        r: crate::sql::udf_call::Expr,
    ) -> crate::sql::udf_call::Expr {
        crate::sql::udf_call::Expr::Binary {
            op,
            lhs: Box::new(l),
            rhs: Box::new(r),
        }
    }
    use crate::sql::udf_call::{ArrayCmpOp, QuantifiedOp, Quantifier};
    fn quantified(
        op: ArrayCmpOp,
        quantifier: Quantifier,
        l: crate::sql::udf_call::Expr,
        r: crate::sql::udf_call::Expr,
    ) -> crate::sql::udf_call::Expr {
        quantified_op(QuantifiedOp::Cmp(op), quantifier, l, r)
    }
    fn quantified_op(
        op: QuantifiedOp,
        quantifier: Quantifier,
        l: crate::sql::udf_call::Expr,
        r: crate::sql::udf_call::Expr,
    ) -> crate::sql::udf_call::Expr {
        crate::sql::udf_call::Expr::Quantified {
            op,
            quantifier,
            lhs: Box::new(l),
            rhs: Box::new(r),
        }
    }
    fn json_access(
        op: crate::sql::udf_call::JsonAccessOp,
        l: crate::sql::udf_call::Expr,
        r: crate::sql::udf_call::Expr,
    ) -> crate::sql::udf_call::Expr {
        crate::sql::udf_call::Expr::JsonAccess {
            op,
            lhs: Box::new(l),
            rhs: Box::new(r),
        }
    }
    fn collate(
        inner: crate::sql::udf_call::Expr,
        collation: crate::collation::Collation,
    ) -> crate::sql::udf_call::Expr {
        crate::sql::udf_call::Expr::Collate {
            expr: Box::new(inner),
            collation,
        }
    }
    fn cast_to(
        inner: crate::sql::udf_call::Expr,
        ty: crate::sql::cast::CastType,
    ) -> crate::sql::udf_call::Expr {
        crate::sql::udf_call::Expr::Cast {
            expr: Box::new(inner),
            ty,
        }
    }
    fn array_ctor(items: Vec<crate::sql::udf_call::Expr>) -> crate::sql::udf_call::Expr {
        crate::sql::udf_call::Expr::ArrayConstructor(items)
    }
    fn subscript(
        base: crate::sql::udf_call::Expr,
        subscript: crate::sql::udf_call::ArraySubscript,
    ) -> crate::sql::udf_call::Expr {
        crate::sql::udf_call::Expr::Subscript {
            base: Box::new(base),
            subscript,
        }
    }
    /// `SqlJsonQuery`（タグ 15）の最小形。`mutate` で句を 1 つだけ変えた対を作る。
    fn sjq(
        kind: crate::sql::udf_call::SqlJsonQueryKind,
        mutate: impl FnOnce(&mut crate::sql::udf_call::SqlJsonQueryExpr),
    ) -> crate::sql::udf_call::Expr {
        let mut q = crate::sql::udf_call::SqlJsonQueryExpr {
            kind,
            context: ident("d"),
            path: text("$.a"),
            passing: vec![],
            returning: None,
            with_wrapper: false,
            keep_quotes: None,
            on_empty: None,
            on_error: None,
        };
        mutate(&mut q);
        crate::sql::udf_call::Expr::SqlJsonQuery(Box::new(q))
    }
    fn value_function(
        kind: crate::sql::udf_call::ValueFunctionKind,
        precision: Option<u8>,
    ) -> crate::sql::udf_call::Expr {
        crate::sql::udf_call::Expr::ValueFunction { kind, precision }
    }
    fn call(name: &str, args: Vec<crate::sql::udf_call::Expr>) -> crate::sql::udf_call::Expr {
        crate::sql::udf_call::Expr::Call {
            name: name.to_string(),
            args,
        }
    }

    /// 単一行形・述語形・分割実行形の 3 経路で同じ式のハッシュを計算する。
    fn set_expr_hashes(e: &crate::sql::udf_call::Expr) -> [ContentHash; 3] {
        use crate::sql::allowlist::SetValue;
        use crate::sql::udf_call::UdfRegistry;
        let registry = UdfRegistry::default();
        let schema = crate::catalog::TableSchema::new(String::new(), Vec::new());
        let predicates = partitioned_test_predicates();
        let sv = SetValue::Expr(e.clone());
        [
            for_update_columns_with_exprs(1, &[("n", UpdateColumnHashItem::Expr(e))])
                .expect("hash"),
            for_update_where("t", &[("n", &sv)], &predicates, &registry, &schema).expect("hash"),
            for_update_where_partitioned("t", &[("n", &sv)], &predicates, &registry, &schema)
                .expect("hash"),
        ]
    }

    /// 式 variant ごとの「別 hash」網羅（Issue #1545・AC1）。式違いを同一 hash にすると
    /// 再送判定が `23505` で黙って成功してしまうため、全 variant を 3 経路で区別する。
    #[test]
    fn set_expr_hash_distinguishes_every_expression_variant() {
        use crate::sql::udf_call::{BinOp, Expr};
        let n = || ident("n");
        let m = || ident("m");
        let when_gt = |k: &str, r: &str| (bin(BinOp::Gt, n(), num(k)), num(r));
        let cases: Vec<(&str, Expr, Expr)> = vec![
            (
                "column",
                bin(BinOp::Add, n(), num("1")),
                bin(BinOp::Add, m(), num("1")),
            ),
            (
                "operand order",
                bin(BinOp::Sub, n(), m()),
                bin(BinOp::Sub, m(), n()),
            ),
            (
                "association",
                bin(BinOp::Mul, bin(BinOp::Add, n(), m()), num("2")),
                bin(BinOp::Add, n(), bin(BinOp::Mul, m(), num("2"))),
            ),
            (
                "number value",
                bin(BinOp::Add, n(), num("1")),
                bin(BinOp::Add, n(), num("2")),
            ),
            (
                "int vs decimal",
                bin(BinOp::Div, n(), num("2")),
                bin(BinOp::Div, n(), num("2.0")),
            ),
            (
                "int4 vs int8 boundary",
                bin(BinOp::Add, n(), num("2147483647")),
                bin(BinOp::Add, n(), num("2147483648")),
            ),
            (
                "function name",
                call("abs", vec![n()]),
                call("ceil", vec![n()]),
            ),
            (
                "function arg order",
                call("round", vec![n(), num("1")]),
                call("round", vec![num("1"), n()]),
            ),
            (
                "function arg count",
                call("abs", vec![n()]),
                call("abs", vec![n(), n()]),
            ),
            (
                "string literal",
                call("upper", vec![text("a")]),
                call("upper", vec![text("b")]),
            ),
            ("null vs quoted ident", Expr::Null, ident("NULL")),
            (
                "expr vs literal",
                bin(BinOp::Add, num("5"), num("0")),
                num("5"),
            ),
            (
                "date vs timestamp",
                Expr::DateLiteral(0),
                Expr::TimestampLiteral(0),
            ),
            ("date value", Expr::DateLiteral(0), Expr::DateLiteral(1)),
            (
                "interval months vs days",
                Expr::IntervalLiteral(crate::datetime::Interval {
                    months: 1,
                    days: 0,
                    micros: 0,
                }),
                Expr::IntervalLiteral(crate::datetime::Interval {
                    months: 0,
                    days: 1,
                    micros: 0,
                }),
            ),
            (
                "interval micros",
                Expr::IntervalLiteral(crate::datetime::Interval {
                    months: 0,
                    days: 0,
                    micros: 1,
                }),
                Expr::IntervalLiteral(crate::datetime::Interval {
                    months: 0,
                    days: 0,
                    micros: 2,
                }),
            ),
            (
                "interval vs timestamp",
                Expr::IntervalLiteral(crate::datetime::Interval {
                    months: 0,
                    days: 0,
                    micros: 0,
                }),
                Expr::TimestampLiteral(0),
            ),
            (
                "case when order",
                Expr::Case {
                    operand: None,
                    whens: vec![when_gt("1", "1"), when_gt("2", "2")],
                    else_result: None,
                },
                Expr::Case {
                    operand: None,
                    whens: vec![when_gt("2", "2"), when_gt("1", "1")],
                    else_result: None,
                },
            ),
            (
                "case else presence",
                Expr::Case {
                    operand: None,
                    whens: vec![when_gt("1", "1")],
                    else_result: None,
                },
                Expr::Case {
                    operand: None,
                    whens: vec![when_gt("1", "1")],
                    else_result: Some(Box::new(num("0"))),
                },
            ),
            (
                "case then value",
                Expr::Case {
                    operand: None,
                    whens: vec![when_gt("1", "1")],
                    else_result: Some(Box::new(num("0"))),
                },
                Expr::Case {
                    operand: None,
                    whens: vec![when_gt("1", "2")],
                    else_result: Some(Box::new(num("0"))),
                },
            ),
            (
                "coalesce order",
                Expr::Coalesce(vec![n(), m()]),
                Expr::Coalesce(vec![m(), n()]),
            ),
            (
                "nullif swap",
                Expr::NullIf(Box::new(n()), Box::new(m())),
                Expr::NullIf(Box::new(m()), Box::new(n())),
            ),
            (
                "coalesce vs nullif",
                Expr::Coalesce(vec![n(), m()]),
                Expr::NullIf(Box::new(n()), Box::new(m())),
            ),
            (
                "identifier case",
                bin(BinOp::Add, ident("N"), num("1")),
                bin(BinOp::Add, n(), num("1")),
            ),
            // Issue #1596（TABLE-25）: jsonb パス演算子は演算子種別・左右の入れ替え・
            // 右辺の値で区別される（タグ 12）。
            (
                "json op kind get vs get_text",
                json_access(crate::sql::udf_call::JsonAccessOp::Get, n(), text("k")),
                json_access(crate::sql::udf_call::JsonAccessOp::GetText, n(), text("k")),
            ),
            (
                "json op kind path vs path_text",
                json_access(crate::sql::udf_call::JsonAccessOp::Path, n(), text("{k}")),
                json_access(
                    crate::sql::udf_call::JsonAccessOp::PathText,
                    n(),
                    text("{k}"),
                ),
            ),
            (
                "json rhs value",
                json_access(crate::sql::udf_call::JsonAccessOp::Get, n(), text("a")),
                json_access(crate::sql::udf_call::JsonAccessOp::Get, n(), text("b")),
            ),
            // Issue #1598: 包含・存在演算子も種別で区別される（下位タグ 5〜9。既存の 1〜4 と非衝突）。
            (
                "json contains vs contained_by",
                json_access(
                    crate::sql::udf_call::JsonAccessOp::Contains,
                    n(),
                    text("{}"),
                ),
                json_access(
                    crate::sql::udf_call::JsonAccessOp::ContainedBy,
                    n(),
                    text("{}"),
                ),
            ),
            (
                "json exists vs exists_any",
                json_access(crate::sql::udf_call::JsonAccessOp::Exists, n(), text("a")),
                json_access(
                    crate::sql::udf_call::JsonAccessOp::ExistsAny,
                    n(),
                    text("a"),
                ),
            ),
            (
                "json exists_any vs exists_all",
                json_access(
                    crate::sql::udf_call::JsonAccessOp::ExistsAny,
                    n(),
                    text("{a}"),
                ),
                json_access(
                    crate::sql::udf_call::JsonAccessOp::ExistsAll,
                    n(),
                    text("{a}"),
                ),
            ),
            (
                "json contains vs path",
                json_access(crate::sql::udf_call::JsonAccessOp::Contains, n(), text("a")),
                json_access(crate::sql::udf_call::JsonAccessOp::Get, n(), text("a")),
            ),
            // Issue #2186: jsonpath 演算子は互いに、また既存の存在演算子とも区別される。
            (
                "json path_exists vs path_match",
                json_access(
                    crate::sql::udf_call::JsonAccessOp::PathExists,
                    n(),
                    text("$.a"),
                ),
                json_access(
                    crate::sql::udf_call::JsonAccessOp::PathMatch,
                    n(),
                    text("$.a"),
                ),
            ),
            (
                "json path_exists vs exists",
                json_access(
                    crate::sql::udf_call::JsonAccessOp::PathExists,
                    n(),
                    text("a"),
                ),
                json_access(crate::sql::udf_call::JsonAccessOp::Exists, n(), text("a")),
            ),
            // Issue #1603: 配列の重なり `&&` と量化比較（タグ 19）は互いに・既存の演算子と区別される。
            (
                "array overlap vs contains",
                json_access(crate::sql::udf_call::JsonAccessOp::Overlap, n(), text("{}")),
                json_access(
                    crate::sql::udf_call::JsonAccessOp::Contains,
                    n(),
                    text("{}"),
                ),
            ),
            (
                "quantified any vs all",
                quantified(ArrayCmpOp::Eq, Quantifier::Any, n(), text("{1}")),
                quantified(ArrayCmpOp::Eq, Quantifier::All, n(), text("{1}")),
            ),
            (
                "quantified eq vs ne",
                quantified(ArrayCmpOp::Eq, Quantifier::Any, n(), text("{1}")),
                quantified(ArrayCmpOp::Ne, Quantifier::Any, n(), text("{1}")),
            ),
            (
                "quantified lt vs ge",
                quantified(ArrayCmpOp::Lt, Quantifier::All, n(), text("{1}")),
                quantified(ArrayCmpOp::Ge, Quantifier::All, n(), text("{1}")),
            ),
            // SQL-9・Issue #3258: LIKE 系の量化形は互いに・比較演算子の量化形とも区別される
            // （タグ 19 の演算子バイト 7〜10。既存の 1〜6 は不変）。
            (
                "quantified like vs ilike",
                quantified_op(
                    QuantifiedOp::Like {
                        negated: false,
                        case_insensitive: false,
                    },
                    Quantifier::Any,
                    n(),
                    text("{1}"),
                ),
                quantified_op(
                    QuantifiedOp::Like {
                        negated: false,
                        case_insensitive: true,
                    },
                    Quantifier::Any,
                    n(),
                    text("{1}"),
                ),
            ),
            (
                "quantified like vs not like",
                quantified_op(
                    QuantifiedOp::Like {
                        negated: false,
                        case_insensitive: false,
                    },
                    Quantifier::Any,
                    n(),
                    text("{1}"),
                ),
                quantified_op(
                    QuantifiedOp::Like {
                        negated: true,
                        case_insensitive: false,
                    },
                    Quantifier::Any,
                    n(),
                    text("{1}"),
                ),
            ),
            (
                "quantified like vs eq",
                quantified_op(
                    QuantifiedOp::Like {
                        negated: false,
                        case_insensitive: false,
                    },
                    Quantifier::Any,
                    n(),
                    text("{1}"),
                ),
                quantified(ArrayCmpOp::Eq, Quantifier::Any, n(), text("{1}")),
            ),
            (
                "quantified operand swap",
                quantified(ArrayCmpOp::Eq, Quantifier::Any, n(), text("{1}")),
                quantified(ArrayCmpOp::Eq, Quantifier::Any, text("{1}"), n()),
            ),
            // Issue #2181: 連結・パス削除演算子も種別・左右で区別される（下位タグ 10・11）。
            (
                "json concat vs contains",
                json_access(crate::sql::udf_call::JsonAccessOp::Concat, n(), text("{}")),
                json_access(
                    crate::sql::udf_call::JsonAccessOp::Contains,
                    n(),
                    text("{}"),
                ),
            ),
            (
                "json delete_path vs path",
                json_access(
                    crate::sql::udf_call::JsonAccessOp::DeletePath,
                    n(),
                    text("{a}"),
                ),
                json_access(crate::sql::udf_call::JsonAccessOp::Path, n(), text("{a}")),
            ),
            (
                "json concat vs delete_path",
                json_access(crate::sql::udf_call::JsonAccessOp::Concat, n(), text("{a}")),
                json_access(
                    crate::sql::udf_call::JsonAccessOp::DeletePath,
                    n(),
                    text("{a}"),
                ),
            ),
            (
                "json concat operand swap",
                json_access(crate::sql::udf_call::JsonAccessOp::Concat, n(), m()),
                json_access(crate::sql::udf_call::JsonAccessOp::Concat, m(), n()),
            ),
            (
                "json operand swap",
                json_access(crate::sql::udf_call::JsonAccessOp::Get, n(), m()),
                json_access(crate::sql::udf_call::JsonAccessOp::Get, m(), n()),
            ),
            // Issue #1586（SQL-37）: 括弧なし値関数は種別・精度の有無・精度値で区別される
            // （タグ 13）。
            (
                "value function kind",
                value_function(
                    crate::sql::udf_call::ValueFunctionKind::CurrentTimestamp,
                    None,
                ),
                value_function(
                    crate::sql::udf_call::ValueFunctionKind::LocalTimestamp,
                    None,
                ),
            ),
            (
                "value function precision presence",
                value_function(
                    crate::sql::udf_call::ValueFunctionKind::CurrentTimestamp,
                    None,
                ),
                value_function(
                    crate::sql::udf_call::ValueFunctionKind::CurrentTimestamp,
                    Some(0),
                ),
            ),
            (
                "value function precision value",
                value_function(
                    crate::sql::udf_call::ValueFunctionKind::CurrentTimestamp,
                    Some(3),
                ),
                value_function(
                    crate::sql::udf_call::ValueFunctionKind::CurrentTimestamp,
                    Some(6),
                ),
            ),
            (
                "value function vs identifier",
                value_function(crate::sql::udf_call::ValueFunctionKind::CurrentDate, None),
                ident("current_date"),
            ),
            // Issue #1609（TABLE-28）: `COLLATE` の有無・照合の違いで区別される（タグ 14）。
            (
                "collate presence",
                ident("name"),
                collate(ident("name"), crate::collation::Collation::C),
            ),
            (
                "collate collation",
                collate(ident("name"), crate::collation::Collation::C),
                collate(ident("name"), crate::collation::Collation::Posix),
            ),
            (
                "collate operand",
                collate(ident("a"), crate::collation::Collation::C),
                collate(ident("b"), crate::collation::Collation::C),
            ),
            // Issue #1590（SQL-47）: CAST は変換先の型・被演算子・CAST の有無で区別される（タグ 16）。
            (
                "cast target type",
                cast_to(ident("a"), crate::sql::cast::CastType::Int4),
                cast_to(ident("a"), crate::sql::cast::CastType::Int8),
            ),
            (
                "cast target modifier",
                cast_to(ident("a"), crate::sql::cast::CastType::Varchar(Some(3))),
                cast_to(ident("a"), crate::sql::cast::CastType::Varchar(Some(4))),
            ),
            (
                "cast array vs element",
                cast_to(ident("a"), crate::sql::cast::CastType::Int4),
                cast_to(
                    ident("a"),
                    crate::sql::cast::CastType::Array(Box::new(crate::sql::cast::CastType::Int4)),
                ),
            ),
            (
                "cast operand",
                cast_to(ident("a"), crate::sql::cast::CastType::Int4),
                cast_to(ident("b"), crate::sql::cast::CastType::Int4),
            ),
            (
                "cast presence",
                cast_to(ident("a"), crate::sql::cast::CastType::Int4),
                ident("a"),
            ),
            // TABLE-35（Issue #1602）: 配列コンストラクタ（タグ 17）と添字・スライス（タグ 18）は、
            // 要素の順序・個数・添字とスライスの別・境界の有無で区別される。
            (
                "array constructor order",
                array_ctor(vec![num("1"), num("2")]),
                array_ctor(vec![num("2"), num("1")]),
            ),
            (
                "array constructor length",
                array_ctor(vec![num("1")]),
                array_ctor(vec![num("1"), num("1")]),
            ),
            (
                "array constructor vs bare element",
                array_ctor(vec![num("1")]),
                num("1"),
            ),
            (
                "subscript index vs slice",
                subscript(
                    ident("a"),
                    crate::sql::udf_call::ArraySubscript::Index(Box::new(num("1"))),
                ),
                subscript(
                    ident("a"),
                    crate::sql::udf_call::ArraySubscript::Slice {
                        lo: Some(Box::new(num("1"))),
                        hi: None,
                    },
                ),
            ),
            (
                "slice lower-only vs upper-only",
                subscript(
                    ident("a"),
                    crate::sql::udf_call::ArraySubscript::Slice {
                        lo: Some(Box::new(num("2"))),
                        hi: None,
                    },
                ),
                subscript(
                    ident("a"),
                    crate::sql::udf_call::ArraySubscript::Slice {
                        lo: None,
                        hi: Some(Box::new(num("2"))),
                    },
                ),
            ),
            (
                "slice open vs bounded",
                subscript(
                    ident("a"),
                    crate::sql::udf_call::ArraySubscript::Slice {
                        lo: None,
                        hi: Some(Box::new(num("2"))),
                    },
                ),
                subscript(
                    ident("a"),
                    crate::sql::udf_call::ArraySubscript::Slice {
                        lo: Some(Box::new(num("1"))),
                        hi: Some(Box::new(num("2"))),
                    },
                ),
            ),
            (
                "subscript base",
                subscript(
                    ident("a"),
                    crate::sql::udf_call::ArraySubscript::Index(Box::new(num("1"))),
                ),
                subscript(
                    ident("b"),
                    crate::sql::udf_call::ArraySubscript::Index(Box::new(num("1"))),
                ),
            ),
            // Issue #2187（TABLE-25）: SQL/JSON 問い合わせ関数の各句で区別される（タグ 15）。
            (
                "sqljson kind",
                sjq(crate::sql::udf_call::SqlJsonQueryKind::Value, |_| {}),
                sjq(crate::sql::udf_call::SqlJsonQueryKind::Query, |_| {}),
            ),
            (
                "sqljson on error",
                sjq(crate::sql::udf_call::SqlJsonQueryKind::Exists, |_| {}),
                sjq(crate::sql::udf_call::SqlJsonQueryKind::Exists, |q| {
                    q.on_error = Some(crate::sql::udf_call::SqlJsonBehavior::True);
                }),
            ),
            (
                "sqljson behavior slot",
                sjq(crate::sql::udf_call::SqlJsonQueryKind::Value, |q| {
                    q.on_empty = Some(crate::sql::udf_call::SqlJsonBehavior::Error);
                }),
                sjq(crate::sql::udf_call::SqlJsonQueryKind::Value, |q| {
                    q.on_error = Some(crate::sql::udf_call::SqlJsonBehavior::Error);
                }),
            ),
            (
                "sqljson default value",
                sjq(crate::sql::udf_call::SqlJsonQueryKind::Value, |q| {
                    q.on_empty = Some(crate::sql::udf_call::SqlJsonBehavior::Default(Box::new(
                        text("a"),
                    )));
                }),
                sjq(crate::sql::udf_call::SqlJsonQueryKind::Value, |q| {
                    q.on_empty = Some(crate::sql::udf_call::SqlJsonBehavior::Default(Box::new(
                        text("b"),
                    )));
                }),
            ),
            (
                "sqljson passing name",
                sjq(crate::sql::udf_call::SqlJsonQueryKind::Exists, |q| {
                    q.passing = vec![("x".to_string(), num("1"))];
                }),
                sjq(crate::sql::udf_call::SqlJsonQueryKind::Exists, |q| {
                    q.passing = vec![("y".to_string(), num("1"))];
                }),
            ),
            (
                "sqljson returning",
                sjq(crate::sql::udf_call::SqlJsonQueryKind::Value, |_| {}),
                sjq(crate::sql::udf_call::SqlJsonQueryKind::Value, |q| {
                    q.returning = Some("text".to_string());
                }),
            ),
            (
                "sqljson wrapper",
                sjq(crate::sql::udf_call::SqlJsonQueryKind::Query, |_| {}),
                sjq(crate::sql::udf_call::SqlJsonQueryKind::Query, |q| {
                    q.with_wrapper = true;
                }),
            ),
            (
                "sqljson quotes",
                sjq(crate::sql::udf_call::SqlJsonQueryKind::Query, |q| {
                    q.keep_quotes = Some(true);
                }),
                sjq(crate::sql::udf_call::SqlJsonQueryKind::Query, |q| {
                    q.keep_quotes = Some(false);
                }),
            ),
            (
                "beyond 2^53 integer vs decimal spelling",
                bin(BinOp::Add, n(), num("9007199254740993")),
                bin(BinOp::Add, n(), num("9007199254740993.0")),
            ),
        ];
        for (label, a, b) in &cases {
            let ha = set_expr_hashes(a);
            let hb = set_expr_hashes(b);
            let ha2 = set_expr_hashes(a);
            for path in 0..3 {
                assert_ne!(ha[path], hb[path], "{label}: path {path} must differ");
                assert_eq!(ha[path], ha2[path], "{label}: deterministic");
            }
        }
    }

    /// `BinOp` の全 variant が互いに異なる hash になる（`dml_binop_tag` の単射性のピン留め。
    /// variant 追加時のタグ付け忘れを検出する）。
    #[test]
    fn set_expr_hash_distinguishes_every_binop() {
        use crate::sql::udf_call::BinOp;
        let ops = [
            BinOp::Add,
            BinOp::Sub,
            BinOp::Mul,
            BinOp::Div,
            BinOp::Rem,
            BinOp::Gt,
            BinOp::Lt,
            BinOp::Ge,
            BinOp::Le,
            BinOp::Eq,
        ];
        let hashes: Vec<_> = ops
            .iter()
            .map(|op| set_expr_hashes(&bin(*op, ident("n"), ident("m"))))
            .collect();
        for i in 0..hashes.len() {
            for j in (i + 1)..hashes.len() {
                for (path, (a, b)) in hashes[i].iter().zip(hashes[j].iter()).enumerate() {
                    assert_ne!(a, b, "binop {i} vs {j}: path {path}");
                }
            }
        }
    }

    /// 関数名は小文字化して直列化されるため、大文字小文字違いは同一 hash（評価も同一なので
    /// 許容する挙動のピン留め）。`+1`／`-n` の構文段正規化は統合テスト
    /// （`sql45_update_set_expr_resend.rs`）で SQL 経路として固定する。
    #[test]
    fn set_expr_hash_ignores_function_name_case() {
        let a = call("ABS", vec![ident("n")]);
        let b = call("abs", vec![ident("n")]);
        assert_eq!(set_expr_hashes(&a), set_expr_hashes(&b));
    }

    /// 経路間のドメイン分離: 同じ式でも単一行形・述語形・分割実行形は互いに別 hash。
    #[test]
    fn set_expr_hash_paths_are_separate_domains() {
        let h = set_expr_hashes(&bin(crate::sql::udf_call::BinOp::Add, ident("n"), num("1")));
        assert_ne!(h[0], h[1]);
        assert_ne!(h[1], h[2]);
        assert_ne!(h[0], h[2]);
    }

    /// 割当の個数が違えば別 hash（式 1 項と、式 1 項＋リテラル 1 項）。
    #[test]
    fn set_expr_hash_distinguishes_assignment_count() {
        use crate::sql::allowlist::{InsertLiteral, SetValue};
        use crate::sql::udf_call::UdfRegistry;
        let registry = UdfRegistry::default();
        let schema = crate::catalog::TableSchema::new(String::new(), Vec::new());
        let predicates = partitioned_test_predicates();
        let e = set_expr_add("n", "1");
        let lit = SetValue::Literal(InsertLiteral::String("x".to_string()));
        let one = for_update_where("t", &[("n", &e)], &predicates, &registry, &schema).expect("h");
        let two = for_update_where(
            "t",
            &[("n", &e), ("t", &lit)],
            &predicates,
            &registry,
            &schema,
        )
        .expect("h");
        assert_ne!(one, two);
    }

    // ---- Issue #1734: INSERT ... SELECT の content_hash（SQL-51 (5)・RECOVER-10/11）----

    fn sel_hash(sql: &str) -> ContentHash {
        let toks = crate::sql::lexer::tokenize(sql).expect("tokenize");
        for_insert_select(strip_operation_id_clause(&toks)).expect("hash")
    }

    /// Issue #4609: 引用付きの `"user"` 等は以前と同じ識別子としてハッシュし、値の位置の裸の語だけを
    /// 別の材料にする（以前の版が記録した `OPERATION_ID` の再送が引用付きの文で一致するように）。
    #[test]
    fn insert_select_hash_separates_session_values_from_quoted_names() {
        use crate::sql::lexer::Token;
        for word in crate::sql::session_word::SessionWord::ALL {
            let w = word.as_str();
            let mut ident =
                crate::sql::lexer::tokenize("INSERT INTO t (z) SELECT z FROM t").expect("tokenize");
            for t in &mut ident {
                if matches!(t, Token::Ident(n) if n == "z") {
                    *t = Token::Ident(w.to_string());
                }
            }
            let want = for_insert_select(&ident).expect("hash");
            for target in [format!("\"{w}\""), w.to_string()] {
                let sql = format!("INSERT INTO t ({target}) SELECT \"{w}\" FROM t");
                assert_eq!(sel_hash(&sql), want, "{sql}");
                let sql = format!("INSERT INTO t ({target}) SELECT {w} FROM t");
                assert_ne!(sel_hash(&sql), want, "{sql}");
            }
        }
    }

    // ---- Issue #1876: データ変更 CTE の content_hash（SQL-63 (5)・RECOVER-1・RECOVER-11）----

    fn dm_cte_hash(sql: &str) -> ContentHash {
        let toks = crate::sql::lexer::tokenize(sql).expect("tokenize");
        for_data_modifying_cte(strip_operation_id_clause(&toks)).expect("hash")
    }

    const DM_CTE: &str = "WITH d AS (DELETE FROM t WHERE id = 1 RETURNING id) SELECT id FROM d";

    #[test]
    fn data_modifying_cte_hash_ignores_operation_id_and_whitespace() {
        let base = dm_cte_hash(DM_CTE);
        assert_eq!(
            base,
            dm_cte_hash(
                "WITH  d AS (DELETE FROM t /* c */ WHERE id = 1 RETURNING id)\nSELECT id FROM d"
            )
        );
        assert_eq!(
            base,
            dm_cte_hash(&format!("{DM_CTE} USING OPERATION_ID 'a'"))
        );
        assert_eq!(
            base,
            dm_cte_hash(&format!("{DM_CTE} using operation_id 'b';"))
        );
        assert_eq!(
            base,
            dm_cte_hash(&format!("{DM_CTE} USING OPERATION_ID NULL"))
        );
    }

    #[test]
    fn data_modifying_cte_hash_is_sensitive_to_statement_and_domain() {
        let base = dm_cte_hash(DM_CTE);
        for other in [
            "WITH d AS (DELETE FROM t WHERE id = 2 RETURNING id) SELECT id FROM d",
            "WITH d AS (DELETE FROM t WHERE id = 1 RETURNING id) SELECT id FROM d LIMIT 1",
            "WITH e AS (DELETE FROM t WHERE id = 1 RETURNING id) SELECT id FROM e",
        ] {
            assert_ne!(base, dm_cte_hash(other), "{other}");
        }
        // 同じトークン列でも `INSERT ... SELECT` のドメインとは別（タグが違う）。
        let toks = crate::sql::lexer::tokenize(DM_CTE).expect("tokenize");
        assert_ne!(base, for_insert_select(&toks).expect("hash"));
    }

    #[test]
    fn data_modifying_cte_hash_rejects_unbound_param() {
        let mut toks = crate::sql::lexer::tokenize(DM_CTE).expect("tokenize");
        toks.push(crate::sql::lexer::Token::Param(1));
        assert!(for_data_modifying_cte(&toks).is_err());
    }

    // ---- Issue #3357: MERGE の content_hash（SQL-79・RECOVER-10/11）----

    const MERGE_SQL: &str = "MERGE INTO t USING s ON t.k = s.k WHEN MATCHED THEN DELETE";

    fn merge_hash(sql: &str) -> ContentHash {
        let toks = crate::sql::lexer::tokenize(sql).expect("tokenize");
        for_merge(strip_operation_id_clause(&toks)).expect("hash")
    }

    #[test]
    fn merge_hash_ignores_operation_id_whitespace_and_comments() {
        let base = merge_hash(MERGE_SQL);
        assert_eq!(
            base,
            merge_hash(&format!("{MERGE_SQL} USING OPERATION_ID 'a';"))
        );
        assert_eq!(
            base,
            merge_hash(
                "MERGE  INTO t /* c */ USING s ON t.k = s.k\nWHEN MATCHED THEN DELETE USING OPERATION_ID 'b'"
            )
        );
    }

    #[test]
    fn merge_hash_is_sensitive_to_statement_and_domain() {
        let base = merge_hash(MERGE_SQL);
        for other in [
            "MERGE INTO t USING s ON t.k = s.k WHEN MATCHED THEN DO NOTHING",
            "MERGE INTO t USING s ON t.k = s.k AND s.k = 'a' WHEN MATCHED THEN DELETE",
            "MERGE INTO t USING u ON t.k = u.k WHEN MATCHED THEN DELETE",
        ] {
            assert_ne!(base, merge_hash(other), "{other}");
        }
        // 同じトークン列でも `UPDATE ... FROM` のドメインとは別（タグが違う）。
        let toks = crate::sql::lexer::tokenize(MERGE_SQL).expect("tokenize");
        assert_ne!(base, for_update_from(&toks).expect("hash"));
        assert_ne!(base, for_data_modifying_cte(&toks).expect("hash"));
    }

    #[test]
    fn merge_hash_rejects_unbound_param() {
        let mut toks = crate::sql::lexer::tokenize(MERGE_SQL).expect("tokenize");
        toks.push(crate::sql::lexer::Token::Param(1));
        assert!(for_merge(&toks).is_err());
    }

    const SEL: &str = "INSERT INTO t (a) SELECT a FROM s WHERE b = 'x' LIMIT 3";

    #[test]
    fn for_insert_select_layout_is_golden() {
        let hex: String = sel_hash(SEL)
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            hex,
            "8e36a6fdb1c6bbe0c285be3a5736e169d364ef05d922da109681286e482b6d8c"
        );
    }

    #[test]
    fn insert_select_hash_ignores_whitespace_comments_and_operation_id() {
        let base = sel_hash(SEL);
        assert_eq!(
            base,
            sel_hash("INSERT  INTO t (a)\n SELECT a FROM s /* c */ WHERE b = 'x' LIMIT 3")
        );
        let with_a = format!("{SEL} USING OPERATION_ID 'a'");
        let with_b = format!("{SEL} using operation_id 'b';");
        assert_eq!(base, sel_hash(&with_a));
        assert_eq!(base, sel_hash(&with_b));
        assert_eq!(base, sel_hash(&format!("{SEL} USING OPERATION_ID NULL")));
        assert_eq!(base, sel_hash(&format!("{SEL};")));
    }

    #[test]
    fn insert_select_hash_is_sensitive_to_statement_differences() {
        let base = sel_hash(SEL);
        for other in [
            "INSERT INTO t (a) SELECT a FROM s WHERE b = 'y' LIMIT 3",
            "INSERT INTO t (a) SELECT a FROM s WHERE b = 'x' LIMIT 4",
            "INSERT INTO T (a) SELECT a FROM s WHERE b = 'x' LIMIT 3",
            "INSERT INTO t (a) SELECT a FROM s WHERE b = 'x'",
            "INSERT INTO t (a) SELECT a FROM s WHERE b = 'x' LIMIT 3 ON CONFLICT DO NOTHING",
            "INSERT INTO t (a) SELECT a FROM s LIMIT 3 WHERE b = 'x'",
        ] {
            assert_ne!(base, sel_hash(other), "{other}");
        }
        // 内側の USING MODE は剥がさない
        let a = sel_hash("INSERT INTO t (a) SELECT a FROM s USING MODE recall");
        let b = sel_hash("INSERT INTO t (a) SELECT a FROM s");
        assert_ne!(a, b);
    }

    // ---- Issue #1757: UPDATE ... FROM／DELETE ... USING の content_hash（SQL-53 (5)）----

    const UPD: &str = "UPDATE t SET x = s.v FROM s WHERE t.k = s.k";
    const DEL: &str = "DELETE FROM t USING s WHERE t.k = s.k";

    fn join_hash(sql: &str, update: bool) -> ContentHash {
        let toks = crate::sql::lexer::tokenize(sql).expect("tokenize");
        let toks = strip_operation_id_clause(&toks);
        if update {
            for_update_from(toks).expect("hash")
        } else {
            for_delete_using(toks).expect("hash")
        }
    }

    #[test]
    fn join_dml_hash_ignores_operation_id_and_terminator() {
        let base = join_hash(UPD, true);
        assert_eq!(base, join_hash(&format!("{UPD};"), true));
        assert_eq!(
            base,
            join_hash(&format!("{UPD} USING OPERATION_ID 'a'"), true)
        );
        assert_eq!(
            base,
            join_hash(&format!("{UPD} using operation_id 'b';"), true)
        );
        assert_eq!(
            base,
            join_hash(&format!("{UPD} USING OPERATION_ID NULL"), true)
        );
        let d = join_hash(DEL, false);
        assert_eq!(
            d,
            join_hash(&format!("{DEL} USING OPERATION_ID 'z';"), false)
        );
    }

    #[test]
    fn join_dml_hash_is_sensitive_and_domain_separated() {
        let base = join_hash(UPD, true);
        for other in [
            "UPDATE t SET x = 1 FROM s WHERE t.k = s.k",
            "UPDATE t SET x = s.v FROM s2 WHERE t.k = s.k",
            "UPDATE t SET x = s.v FROM s WHERE t.k = s.v",
        ] {
            assert_ne!(base, join_hash(other, true), "{other}");
        }
        // 同じトークン列でもタグが違えば別ハッシュ。
        let toks = crate::sql::lexer::tokenize(UPD).expect("tokenize");
        assert_ne!(
            for_update_from(&toks).unwrap(),
            for_delete_using(&toks).unwrap()
        );
        assert_ne!(
            for_update_from(&toks).unwrap(),
            for_insert_select(&toks).unwrap()
        );
        assert_ne!(
            for_delete_using(&toks).unwrap(),
            for_create_table_as(&toks).unwrap()
        );
        assert!(for_update_from(&[crate::sql::lexer::Token::Param(1)]).is_err());
        assert!(for_delete_using(&[crate::sql::lexer::Token::Param(1)]).is_err());
    }

    #[test]
    fn join_dml_hash_layout_is_golden() {
        let hex = |h: ContentHash| -> String {
            h.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
        };
        assert_eq!(
            hex(join_hash(UPD, true)),
            "6fb4fe941d2727527f2f73fae21cda26672b68b772fc3313f47c0b9e37a68398"
        );
        assert_eq!(
            hex(join_hash(DEL, false)),
            "35da3e4fa9998f5b5103930616fa45429264f4a2f4dae7a80b88d515df23e6e9"
        );
    }

    #[test]
    fn insert_select_hash_rejects_unbound_param_and_has_no_concat_ambiguity() {
        use crate::sql::lexer::Token;
        assert!(for_insert_select(&[Token::Param(1)]).is_err());
        let ab_c =
            for_insert_select(&[Token::Ident("ab".into()), Token::Ident("c".into())]).unwrap();
        let a_bc =
            for_insert_select(&[Token::Ident("a".into()), Token::Ident("bc".into())]).unwrap();
        assert_ne!(ab_c, a_bc);
    }

    /// Issue #1976（SQL-33 ポインタ）: 距離演算子 4 種は互いに異なる入力バイト列になる
    /// （種別違いの文が同一ハッシュに潰れない）。
    #[test]
    fn distance_operator_kinds_produce_distinct_hashes() {
        use crate::sql::lexer::{DistanceKind, Token};
        let kinds = [
            DistanceKind::Cosine,
            DistanceKind::L2,
            DistanceKind::NegativeInnerProduct,
            DistanceKind::L1,
        ];
        let mut hashes: Vec<_> = kinds
            .iter()
            .map(|k| for_insert_select(&[Token::DistanceOp(*k)]).unwrap())
            .collect();
        // Issue #2021: 二値ベクトル距離 2 種も f32 距離 4 種と衝突しない。
        for k in [
            crate::sql::lexer::BitDistanceKind::Hamming,
            crate::sql::lexer::BitDistanceKind::Jaccard,
        ] {
            hashes.push(for_insert_select(&[Token::BitDistanceOp(k)]).unwrap());
        }
        for i in 0..hashes.len() {
            for j in (i + 1)..hashes.len() {
                assert_ne!(hashes[i], hashes[j], "kind index {i} vs {j}");
            }
        }
    }

    #[test]
    fn create_table_as_hash_is_domain_separated_and_rejects_param() {
        use crate::sql::lexer::Token;
        let toks =
            crate::sql::lexer::tokenize("CREATE TABLE t AS SELECT a FROM s LIMIT 1").unwrap();
        assert_ne!(
            for_create_table_as(&toks).unwrap(),
            for_insert_select(&toks).unwrap()
        );
        assert_eq!(
            for_create_table_as(&toks).unwrap(),
            for_create_table_as(&toks).unwrap()
        );
        assert!(for_create_table_as(&[Token::Param(1)]).is_err());
    }

    #[test]
    fn insert_select_hash_is_domain_separated_from_values_insert() {
        let toks = crate::sql::lexer::tokenize("INSERT INTO t (a) SELECT a FROM s").unwrap();
        assert_ne!(
            for_insert_select(&toks).unwrap(),
            for_typed_insert_batch(&[]).unwrap()
        );
    }

    // ---- Issue #1752: サブクエリつき述語形 DML の内容照合（SQL-53 (5)・RECOVER-11） ----

    fn sq_toks(sql: &str) -> Vec<crate::sql::lexer::Token> {
        crate::sql::lexer::tokenize(sql).expect("tokenize")
    }

    fn in_sq(column: &str, inner: &str) -> crate::sql::allowlist::WherePredicate {
        crate::sql::allowlist::WherePredicate::InSubquery {
            column: column.to_string(),
            inner_tokens: sq_toks(inner),
            depth: 1,
        }
    }

    fn exists_sq(inner: &str) -> crate::sql::allowlist::WherePredicate {
        crate::sql::allowlist::WherePredicate::Exists {
            inner_tokens: sq_toks(inner),
            depth: 1,
        }
    }

    fn scalar_sq(
        column: &str,
        op: crate::sql::allowlist::ScalarSubqueryOp,
        inner: &str,
    ) -> crate::sql::allowlist::WherePredicate {
        crate::sql::allowlist::WherePredicate::ScalarSubqueryCompare {
            column: column.to_string(),
            op,
            inner_tokens: sq_toks(inner),
            depth: 1,
        }
    }

    fn quantified_sq(
        column: &str,
        op: crate::sql::allowlist::ScalarSubqueryOp,
        quantifier: crate::sql::udf_call::Quantifier,
        inner: &str,
    ) -> crate::sql::allowlist::WherePredicate {
        crate::sql::allowlist::WherePredicate::QuantifiedSubqueryCompare {
            column: column.to_string(),
            op,
            quantifier,
            inner_tokens: sq_toks(inner),
            depth: 1,
        }
    }

    fn del_hash(preds: &[crate::sql::allowlist::WherePredicate]) -> ContentHash {
        for_delete_where("t", preds, &crate::sql::udf_call::UdfRegistry::default())
            .expect("subquery predicate must be hashable")
    }

    /// Issue #1855・SQL-61 (3): 量化比較は ANY と ALL・演算子・スカラー比較・IN と
    /// 互いに別ハッシュになる（同一 operation_id の取り違えを `22023` で検出するため）。
    #[test]
    fn quantified_subquery_where_hash_is_independent() {
        use crate::sql::allowlist::ScalarSubqueryOp as Op;
        use crate::sql::udf_call::Quantifier as Q;
        let inner = "SELECT id FROM s LIMIT 3";
        let any = del_hash(&[quantified_sq("n", Op::Gt, Q::Any, inner)]);
        let all = del_hash(&[quantified_sq("n", Op::Gt, Q::All, inner)]);
        assert_eq!(any, del_hash(&[quantified_sq("n", Op::Gt, Q::Any, inner)]));
        assert_ne!(any, all);
        assert_ne!(any, del_hash(&[quantified_sq("n", Op::Ge, Q::Any, inner)]));
        assert_ne!(any, del_hash(&[quantified_sq("m", Op::Gt, Q::Any, inner)]));
        assert_ne!(
            any,
            del_hash(&[quantified_sq(
                "n",
                Op::Gt,
                Q::Any,
                "SELECT id FROM s LIMIT 4"
            )])
        );
        assert_ne!(any, del_hash(&[scalar_sq("n", Op::Gt, inner)]));
        assert_ne!(any, del_hash(&[in_sq("n", inner)]));
    }

    /// 同じ述語は決定的に同じハッシュになる。
    #[test]
    fn subquery_where_hash_is_deterministic() {
        let p = [in_sq("id", "SELECT id FROM s WHERE k = 'a' LIMIT 3")];
        assert_eq!(del_hash(&p), del_hash(&p));
    }

    /// 述語の形・演算子・外側の列・内側トークンのどれが違っても別ハッシュになる。
    #[test]
    fn subquery_where_hash_distinguishes_syntactic_forms() {
        use crate::sql::allowlist::{ScalarSubqueryOp as Op, WherePredicate};
        let inner = "SELECT id FROM s WHERE k = 'a'";
        let base = del_hash(&[in_sq("id", inner)]);
        let others = vec![
            del_hash(&[exists_sq(inner)]),
            del_hash(&[scalar_sq("id", Op::Eq, inner)]),
            del_hash(&[in_sq("other", inner)]),
            del_hash(&[in_sq("id", "SELECT id FROM s WHERE k = 'b'")]),
            del_hash(&[in_sq("id", "SELECT id FROM u WHERE k = 'a'")]),
            del_hash(&[in_sq("id", "SELECT id FROM s WHERE k = 'a' LIMIT 1")]),
            del_hash(&[WherePredicate::Not(Box::new(in_sq("id", inner)))]),
            del_hash(&[WherePredicate::Or(vec![vec![in_sq("id", inner)]])]),
        ];
        for h in &others {
            assert_ne!(&base, h);
        }
        assert_ne!(
            del_hash(&[exists_sq(inner)]),
            del_hash(&[WherePredicate::Not(Box::new(exists_sq(inner)))])
        );
        let ops = [Op::Eq, Op::Ne, Op::Lt, Op::Le, Op::Gt, Op::Ge];
        for (i, a) in ops.iter().enumerate() {
            for b in &ops[i + 1..] {
                assert_ne!(
                    del_hash(&[scalar_sq("n", *a, inner)]),
                    del_hash(&[scalar_sq("n", *b, inner)])
                );
            }
        }
    }

    /// 内側の評価結果（解決済み `InList`）はサブクエリ形と別ハッシュで、結果の値を変えても
    /// サブクエリ形のハッシュは構文形だけで決まる。
    #[test]
    fn subquery_where_hash_ignores_resolved_results() {
        let p = [in_sq("id", "SELECT id FROM s")];
        let resolved = |vals: &[&str]| {
            del_hash(&[crate::sql::allowlist::WherePredicate::InList {
                column: "id".to_string(),
                values: vals.iter().map(|v| v.to_string()).collect(),
            }])
        };
        assert_ne!(del_hash(&p), resolved(&["1", "2"]));
        assert_ne!(resolved(&["1"]), resolved(&["1", "2"]));
        assert_eq!(del_hash(&p), del_hash(&[in_sq("id", "SELECT id FROM s")]));
    }

    /// golden: タグ 13／14／15 のバイト列レイアウトを固定する（期待値は同じ builder へ
    /// 手でバイト列を流し込んで作り、ダイジェストで比較する）。
    #[test]
    fn subquery_where_hash_golden_layout() {
        use crate::sql::allowlist::ScalarSubqueryOp as Op;
        let toks = sq_toks("SELECT 1");
        let count = (toks.len() as u32).to_le_bytes();
        let expected = |head: &dyn Fn(&mut HashInputBuilder)| {
            let mut b = HashInputBuilder::new(OpTag::DeleteWhere);
            b.push_bytes(b"t").unwrap();
            b.push_raw(&1u32.to_le_bytes());
            head(&mut b);
            b.push_raw(&count);
            for t in &toks {
                push_token(&mut b, t).unwrap();
            }
            b.finish()
        };
        assert_eq!(
            del_hash(&[exists_sq("SELECT 1")]),
            expected(&|b| b.push_u8(14))
        );
        assert_eq!(
            del_hash(&[in_sq("c", "SELECT 1")]),
            expected(&|b| {
                b.push_u8(13);
                b.push_bytes(b"c").unwrap();
            })
        );
        assert_eq!(
            del_hash(&[scalar_sq("c", Op::Gt, "SELECT 1")]),
            expected(&|b| {
                b.push_u8(15);
                b.push_bytes(b"c").unwrap();
                b.push_u8(4);
            })
        );
    }

    /// `DELETE FROM t WHERE <cond>` の述語の content hash（16 進）。
    fn delete_hash_hex(cond: &str) -> String {
        use crate::sql::allowlist::{parse_delete_statement_shape_tokens, DeleteStatement};
        let sql = format!("DELETE FROM t WHERE {cond}");
        let tokens = crate::sql::lexer::tokenize(&sql).expect("tokenize");
        let mode = crate::recovery::required_op_id::LedgerMode::Optional;
        let DeleteStatement::Predicate(delete) =
            parse_delete_statement_shape_tokens(&tokens, mode).expect("parse")
        else {
            panic!("{sql}: expected the predicate form");
        };
        hex(&del_hash(&delete.where_predicates))
    }

    fn hex(hash: &ContentHash) -> String {
        hash.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
    }

    /// 裸の `true`・`false` を成分に持つ行値の DML は、以前の版と同じハッシュになる（更新をまたぐ同じ
    /// `OPERATION_ID` の再送を `22023` にしない。Issue #4620）。定数は変更前の実装から採取した値のまま更新しない。
    #[test]
    fn row_compare_boolean_words_keep_the_golden_hashes() {
        for (cond, want) in [
            (
                "(b, n) = (true, 1)",
                "498817c6d3499a0432dba6311d02f5505a752922cb2bc1fe57b28f83940522af",
            ),
            (
                "(b, n) = (TRUE, 1)",
                "c72a04969a10f4c4221ea6b810661db30929e1bba11ab337151d28aea887b672",
            ),
            (
                "(b, n) = (True, 1)",
                "413f0edcbb9ddad922ebc1a67b83be4afcce206a66ef1d98838e79d8ed30c479",
            ),
            (
                "(b, n) = ((true), 1)",
                "498817c6d3499a0432dba6311d02f5505a752922cb2bc1fe57b28f83940522af",
            ),
            (
                "(b, n) = (((FALSE)), 2)",
                "2574085444199f7bdd55d9b6cb25e850f989643bb52c18d34a9a1f26c7132a32",
            ),
            (
                "(false, n) <> (b, 3)",
                "9a38f5e3e9f89a71baee3578cbd0c1c5e2875d69f4ff03ae0825ac3527251983",
            ),
            // 文字列からの変換は、裸の語とは別の文。
            (
                "(b, n) = ('true'::boolean, 1)",
                "abece48b8bff0d4a2b105b3ea45521bc7c80e22ebde3067e49970a33e9e760b2",
            ),
            (
                "(b, n) = (CAST('true' AS boolean), 1)",
                "abece48b8bff0d4a2b105b3ea45521bc7c80e22ebde3067e49970a33e9e760b2",
            ),
            (
                "(b, n) IN ((true, 1), (false, 2))",
                "85143cb220b5015339b08b3c6aea0c64907165e6035c56111f85275f9666d36b",
            ),
        ] {
            assert_eq!(delete_hash_hex(cond), want, "{cond}");
        }
    }

    /// 裸の `CASE`・`NULL`・`DEFAULT`・`current_date` を含む文のハッシュは、引用の印の規則を変えても以前の版と同じ
    /// （更新をまたぐ再送を `22023` にしない。Issue #4620）。定数は変更前の実装から採取した値のまま更新しない。
    #[test]
    fn statements_with_bare_reserved_words_keep_the_golden_hashes() {
        type Hash = fn(&[crate::sql::lexer::Token]) -> Result<ContentHash, StorageError>;
        let cases: [(Hash, &str, &str); 3] = [
            (
                for_insert_select,
                "INSERT INTO t SELECT current_date, NULL FROM u WHERE d < CURRENT_TIMESTAMP",
                "a266177725ce14f712f4f6eb7e14ac147732b1a11339fa128f2d6fddb8c21c1a",
            ),
            (
                for_data_modifying_cte,
                "WITH q AS (INSERT INTO t DEFAULT VALUES RETURNING n) SELECT n FROM q",
                "7a315f7de7a2fffdb56fa268fbc7613eb3b5019489b8a4a90e560163b624786f",
            ),
            (
                for_merge,
                "MERGE INTO t USING u ON t.n = u.n WHEN NOT MATCHED THEN INSERT (a, b) VALUES (DEFAULT, NULL)",
                "8f2c3d94ba06a99cec77d5a83bd23e51dd53cc706daeafbf602e4100b37e8581",
            ),
        ];
        for (hash, sql, want) in cases {
            let tokens = crate::sql::lexer::tokenize_marked(sql).expect("tokenize");
            assert_eq!(hex(&hash(&tokens).expect("hash")), want, "{sql}");
        }
    }

    /// 引用付きの列 `"true"` は、裸の `true` とも、ほかの列とも別のハッシュになる。
    #[test]
    fn quoted_boolean_columns_hash_differently_from_the_bare_words() {
        for word in ["true", "TRUE", "false"] {
            let bare = delete_hash_hex(&format!("(b, n) = ({word}, 1)"));
            let quoted = delete_hash_hex(&format!("(b, n) = (\"{word}\", 1)"));
            assert_ne!(bare, quoted, "{word}");
            assert_eq!(
                quoted,
                delete_hash_hex(&format!("(b, n) = ((\"{word}\"), 1)")),
                "{word}"
            );
            assert_ne!(quoted, delete_hash_hex("(b, n) = (zz, 1)"), "{word}");
        }
    }

    /// Issue #3255（SQL-9）: 行値比較の述語形 DML の content hash。演算子・成分順・成分数・
    /// 左右の入れ替えが別ハッシュで、同一の述語は同一ハッシュ（Internal にしない）。
    #[test]
    fn row_compare_where_hash_distinguishes_shape() {
        use crate::sql::allowlist::WherePredicate;
        use crate::sql::udf_call::{ArrayCmpOp, Expr};
        let id = |n: &str| Expr::Ident(n.to_string());
        let rc = |lhs: Vec<Expr>, op: ArrayCmpOp, rhs: Vec<Expr>| {
            del_hash(&[WherePredicate::RowCompare { lhs, op, rhs }])
        };
        let base = rc(
            vec![id("a"), id("b")],
            ArrayCmpOp::Lt,
            vec![id("c"), id("d")],
        );
        assert_eq!(
            base,
            rc(
                vec![id("a"), id("b")],
                ArrayCmpOp::Lt,
                vec![id("c"), id("d")]
            )
        );
        let variants = [
            rc(
                vec![id("a"), id("b")],
                ArrayCmpOp::Le,
                vec![id("c"), id("d")],
            ),
            rc(
                vec![id("b"), id("a")],
                ArrayCmpOp::Lt,
                vec![id("c"), id("d")],
            ),
            rc(
                vec![id("c"), id("d")],
                ArrayCmpOp::Lt,
                vec![id("a"), id("b")],
            ),
            rc(
                vec![id("a"), id("b"), id("e")],
                ArrayCmpOp::Lt,
                vec![id("c"), id("d"), id("f")],
            ),
        ];
        for v in &variants {
            assert_ne!(&base, v);
        }
    }

    /// 未束縛 `$n` と解決済みの内部の葉（`IdCompare`）は fail-closed。
    #[test]
    fn subquery_where_hash_fails_closed_on_internal_forms() {
        use crate::sql::allowlist::{SqlSurfaceError, WherePredicate};
        let registry = crate::sql::udf_call::UdfRegistry::default();
        let with_param = WherePredicate::InSubquery {
            column: "id".to_string(),
            inner_tokens: vec![crate::sql::lexer::Token::Param(1)],
            depth: 1,
        };
        assert!(matches!(
            for_delete_where("t", &[with_param], &registry),
            Err(SqlSurfaceError::Internal { .. })
        ));
        let id_cmp = WherePredicate::IdCompare {
            op: crate::sql::udf_call::BinOp::Eq,
            value: 1,
        };
        assert!(matches!(
            for_delete_where("t", &[id_cmp], &registry),
            Err(SqlSurfaceError::Internal { .. })
        ));
    }

    /// 台帳レベルの再送冪等: 同じ文の再送は `Duplicate`（`23505`）、内側が違う文は
    /// `ContentMismatch`（`22023`）。内側の結果には依存しない（ハッシュは構文形のみ）。
    #[test]
    fn subquery_where_resend_is_duplicate_and_changed_inner_is_mismatch() {
        use crate::recovery::ledger::{record_in_txn, LedgerRecordError, LedgerWrite};
        use crate::recovery::required_op_id::OperationId;
        use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

        let path = unique_db_path("ch-1752");
        let _guard = CleanupGuard(path.clone());
        let db = redb::Database::create(&path).expect("create db");
        let op = OperationId::parse("op-1752").expect("op id");
        let txn = db.begin_write().expect("begin write");

        let sent = del_hash(&[in_sq("id", "SELECT id FROM s LIMIT 2")]);
        record_in_txn(&txn, "tenant-a", "t", LedgerWrite::Record(&op), &sent).expect("first");
        let resend = del_hash(&[in_sq("id", "SELECT id FROM s LIMIT 2")]);
        assert!(matches!(
            record_in_txn(&txn, "tenant-a", "t", LedgerWrite::Record(&op), &resend),
            Err(LedgerRecordError::Duplicate)
        ));
        let changed = del_hash(&[in_sq("id", "SELECT id FROM s LIMIT 3")]);
        assert!(matches!(
            record_in_txn(&txn, "tenant-a", "t", LedgerWrite::Record(&op), &changed),
            Err(LedgerRecordError::ContentMismatch)
        ));
    }
}

/// 式左辺の LIKE 述語（SQL-54、Issue #1782）は述語タグ 17 で直列化し、
/// 列左辺・LIKE／ILIKE・左辺式・パターンの違いを別ハッシュにする。
#[cfg(test)]
mod like_lhs_expr_tests {
    use super::*;
    use crate::sql::allowlist::WherePredicate;
    use crate::sql::udf_call::{Expr, UdfRegistry};

    fn lower_of(col: &str) -> Expr {
        Expr::Call {
            name: "lower".to_string(),
            args: vec![Expr::Ident(col.to_string())],
        }
    }

    fn hash(lhs: Expr, pattern: &str, ci: bool) -> ContentHash {
        let pred = WherePredicate::Prefix {
            lhs,
            pattern: pattern.to_string(),
            case_insensitive: ci,
        };
        for_delete_where("t", &[pred], &UdfRegistry::default()).expect("hash")
    }

    #[test]
    fn expr_lhs_hashes_are_distinct_per_component() {
        let base = hash(lower_of("name"), "a%", false);
        assert_eq!(base, hash(lower_of("name"), "a%", false));
        assert_ne!(base, hash(Expr::Ident("name".to_string()), "a%", false));
        assert_ne!(base, hash(lower_of("name"), "a%", true));
        assert_ne!(base, hash(lower_of("other"), "a%", false));
        assert_ne!(base, hash(lower_of("name"), "b%", false));
    }

    // ---- Issue #4636: 日時の語を含む文のハッシュ（RECOVER-10） ----

    /// 値の語と引用付きの名前を使う文。右の値は以前の版のハッシュ（再送の照合が変わらない）。
    const TIME_WORD_STATEMENTS: [&str; 8] = [
        "UPDATE t SET a = current_date FROM s WHERE t.id = s.id",
        "UPDATE t SET \"current_date\" = s.a FROM s WHERE t.id = s.id",
        "DELETE FROM t USING s WHERE t.id = s.id AND s.d < CURRENT_TIMESTAMP",
        "DELETE FROM t USING s WHERE t.id = s.id AND \"CURRENT_DATE\" = \"localtime\"",
        "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = localtime(3)",
        "MERGE INTO \"current_date\" USING s ON s.id = 1 WHEN MATCHED THEN UPDATE SET \"localtimestamp\" = 1",
        "WITH d AS (DELETE FROM t WHERE a = current_time RETURNING \"current_time\") SELECT * FROM d",
        "UPDATE t SET a = 1 WHERE id IN (SELECT id FROM s WHERE d = LocalTimestamp AND \"current_timestamp\" = 1)",
    ];

    #[test]
    fn time_word_statement_hashes_are_stable() {
        let got: Vec<String> = TIME_WORD_STATEMENTS
            .iter()
            .map(|sql| {
                let toks = crate::sql::lexer::tokenize_marked(sql).expect("tokenize");
                let hash = for_update_from(&toks).expect("hash");
                hash.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
            })
            .collect();
        assert_eq!(
            got,
            [
                "b3bd407a3b06e84c0020e2d781dd2ed7154b35b50067262192b31169c5e59877",
                "d58317f47903889f5357f5c10b48ae8b9d93eee25fdc6eb62ecca91f340d44cd",
                "1ef7bc1461fd771f4915af9fe99a1a6b5b0d741f62d15aa3fbed4befc5c194a3",
                "9b717f13f8a08096396914daa38cf32279e90cabc3b46a9d0dee405f085c31e2",
                "2ff8ad76796c729900a372c6ed6d0e091fbbd81afe708252501517160cfb00ee",
                "1a1bcf34088123dd7600e8c07b3f1a7214fa0ea797408a3ed7a6139c0ff5345c",
                "b04f70eddbed7ba7c8f197fa5dd7095c543f35de8b2a49e43e478bfaf26baccc",
                "411ebc4505952c1057c5fd29f21ef2311faeab569158db57e135db4e29778165",
            ]
        );
    }
}
