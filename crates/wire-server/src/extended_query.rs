//! 拡張クエリプロトコルの Bind（'B'）・Execute（'E'）・Sync（'S'）・Close（'C'）・Flush（'H'）、および
//! Parse（'P'）・Describe（'D'。statement・portal 両対象）を受理する（TASK-71・WIRE-11）。
//!
//! `handshake::post_auth_loop` から、engine が接続済み（`Some`）の場合にのみ呼ばれる（`engine: None` の
//! 場合は `protocol_dispatch::reject_and_close` へ流す。末尾参照）。接続単位の [`ExtendedQueryState`]
//! （接続ループが `SessionState` と並べて所有し、接続終了で破棄。接続間・テナント間で共有しない）が
//! Parse 済みの [`engine::core::ParsedSql`]（[`PreparedStatementStore`]）と portal（[`PortalStore`]）を保持する。
//!
//! # エラー後の同期回復（ignore-till-sync）
//!
//! 処理中に、**`read_length_prefixed_body` 自体が成功した後**（＝メッセージの境界が確定した後）に判明した
//! エラー（body の構造不正・SQL 検証エラー・実行エラー・保持上限超過・未定義の statement／portal 等）は
//! すべて回復可能として扱う。[`respond_error_and_await_sync`] が ErrorResponse を送出して
//! [`ExtendedQueryState::ignore_till_sync`] を立て、接続は維持したまま `handshake::post_auth_loop` が
//! 次の Sync（'S'）まで後続メッセージを読み捨てる（'X' は通常どおり終了、FunctionCall・未知の型バイトは
//! fail-closed に切断、COPY 失敗後の CopyData／CopyDone／CopyFail は有界予算つきで読み捨てる。WIRE-21 (3)。
//! 詳細は `post_auth_loop`）。Sync 到達でフラグを解除し、`ReadyForQuery` を返して同期を回復する。
//! portal は `Idle`／`Failed` ではすべて破棄し、明示トランザクション（`InTransaction`）中は同じトランザクション
//! 世代で Bind した名前付き portal のみ Sync を越えて保持する（WIRE-11。PostgreSQL の「名前付き portal は
//! トランザクション終了まで生存」に対応）。無名 portal は常に破棄し、名前付き prepared statement は保持する。
//! 一方 `read_length_prefixed_body` 自体が失敗した場合（境界を確定できない・宣言長が上限超過）は
//! [`respond_error_and_close`] が ErrorResponse 送出後に有界 lingering close で接続を終了する
//! （回復不能。WIRE-4・WIRE-10）。
//!
//! # portal のライフサイクル
//!
//! Bind が portal を構築し（`ParsedSql` の Bind 時点のスナップショットを保持。後から statement が再 Parse
//! されても実行対象は変わらない）、Execute が実行・行送出（`max_rows` による分割送出。[`PortalState::Suspended`]）・
//! 完了（[`PortalState::Done`]。副作用は再実行しない）を管理する。Sync を越えた名前付き portal は
//! `COMMIT`／`ROLLBACK`／abort／期限切れでトランザクションが終わった時点（次メッセージ処理の先頭。
//! [`ExtendedQueryState::purge_expired_portals`]）で失効する。`Idle` 中に Bind し同一サイクルで `BEGIN` した
//! portal は保守側に倒して破棄する（PostgreSQL の暗黙ブロック昇格とは異なる）。Close(Statement) は
//! その statement から作られた portal もまとめて閉じる。
//!
//! カーソル `FETCH`（WIRE-15・TASK-218）から作った portal は、Bind で記録した [`CursorBinding`]
//! （トランザクション世代・カーソル個体識別子）を最初の Execute と中断保持分の再開前に突き合わせる。
//! `COMMIT`／`ROLLBACK`（世代不一致）や `CLOSE`・同名での再 `DECLARE`（個体識別子の不一致）を挟んだ場合は
//! 蓄積済みフレームを送出しない（`docs/design/sql-cursor.md`「wire-server 拡張クエリの portal 束縛」節。
//! `Fetch` 以外の文から作った portal は対象外）。`Idle` で持ち越した `WITH HOLD` の個体にも束縛でき（世代は
//! `None`）、Describe(Portal)・最初の Execute・再開のたびに個体・ロール・D4 の再検査の順で照合する（#4405）。
//!
//! 中断中の全 portal が保持するバイト数の合計（[`crate::limits::MAX_SUSPENDED_PORTAL_BYTES_PER_SESSION`]）は
//! 接続（セッション）全体の上限として運用する（[`PortalStore::total_suspended_bytes_excluding`]。名前付き portal は
//! 最大 [`MAX_PORTALS_PER_SESSION`] 個まで同時に中断されうるため、portal 単体への上限では接続全体で約その倍まで
//! 保持できてしまう）。判定は `max_rows` で送出予定（`take`）に入らない行だけを対象に、送出を始める前に完了させる
//! （超過が判明した時点で 1 バイトも送らずに拒否し、1 回の Execute は「丸ごと成功」か「丸ごと失敗」のいずれか）。
//! 送出予定分は結果セット全体を先にメモリへエンコードせず、1 行ずつエンコード→送出バッファへ積んで即座に送る
//! （`max_rows<=0`／非常に大きい `max_rows` を指定されても、送出予定分のメモリ使用量が結果セット規模に応じて
//! 膨らまない）。
//!
//! # SQLSTATE 写像（専用コードが無い箇所は既存の閉じた 16 分類 [`engine::error_format::ErrorClass`] へ倒す）
//!
//! - `08P01`（`ProtocolViolation`）: 未定義ステートメント名／portal 名への参照・名前付きステートメント／portal の
//!   重複作成・Bind のパラメータ数不一致・format code の個数不正・値不正（0/1 以外）・パラメータ binary 値の
//!   長さ不正（WIRE-14）・結果 format code の個数不正・値不正（[`result_encoder::BinaryFormatError`]）・
//!   body の構造不正（NUL 終端欠落・余剰バイト・負の件数・非 UTF-8・種別バイト不正）・プレースホルダ数超過（WIRE-12）
//!   （失敗した Tx の中の Describe(Portal)・Execute は、portal が無くても `25P02`。Describe は statement・portal の
//!   どちらも、結果列を持てば `25P02`、持たなければ `NoData`。ただし `Parameterized` の文（`$n` を持つ文と、
//!   Parse 時にセッション TimeZone を読んだ文）の Describe(Statement) は、Parse の時点で Describe できなかった
//!   主体には `25P02`。空文の Bind は `25P02`）
//! - `0A000`（`FeatureNotSupported`。「未対応機能」区分を fail-closed なガードとして流用）: Bind の binary
//!   パラメータで対象スロットが復号非対応（int4/int8/float4/float8/bool/bytea/uuid・numeric〔`NUMERIC` 列・`id`
//!   スロット〕・time/timestamptz・text 系以外。WIRE-12）・結果 format code が非対応型の列を binary 指定
//!   （WIRE-14・[`result_encoder::column_binary_support`]）・Describe(Portal) 対象の受理不能・実行結果列の不整合・
//!   Parse で宣言された型 OID が本 DB の持たない型（`WireType::ALL` に無い。負値・配列型を含む。判定は宣言 OID だけで
//!   決まりカタログに依存しない。WIRE-24 (1)）。ErrorResponse 後は ignore-till-sync で同期回復し接続は維持する
//! - `54000`（`PayloadTooLarge`）: 件数・名前長・保持バイト上限超過（[`crate::limits`] の各定数）・
//!   パラメータ型宣言の件数が上限（`MAX_PARAMS`）超過
//! - `42P02`（`UndefinedParameter`）: `COPY` に `$n` を置いた Parse。`COPY` 文の Parse／Bind／Describe は受理し、
//!   Execute は [`handle_execute`] が横取りして `copy.rs` の CopyIn／CopyOut へ委譲する（WIRE-21 (1)(2)）
//! - SQL 検証失敗・実行時エラー: `engine::sql::allowlist::SqlSurfaceError::error_class()`（簡易クエリと同一の分類）
//!
//! # `engine: None` の経路
//!
//! `handle_connection_bounded` 経由（後方互換パス）では、'P'／'D'／'B'／'E'／'S'／'C'／'H' のいずれも
//! `protocol_dispatch::reject_and_close`（`0A000` + 切断）へ流す（WIRE-8 の契約）。

use std::borrow::Cow;
use std::io;

use engine::core::{EngineCore, ParsedSql, PreparedSql};
use engine::error_format::{ClassifiedError, ErrorClass};
use engine::recovery::commit_boundary::ResponseBoundaryGuard;
use engine::sql::exec::ColumnMeta;
use engine::sql::mode::SessionState;
use engine::sql::params::{DeclaredParamType, PreparedParamType, MAX_PARAMS};

use crate::binary_param::{self, BinaryParam};
use crate::error_response;
use crate::framing::{self, FrameError};
use crate::limits::{
    MAX_BOUND_PARAM_BYTES_PER_SESSION, MAX_PORTALS_PER_SESSION, MAX_PREPARED_SQL_BYTES_PER_SESSION,
    MAX_RESPONSE_BUFFER_BYTES, MAX_STATEMENT_NAME_LEN, MAX_SUSPENDED_PORTAL_BYTES_PER_SESSION,
};
use crate::result_encoder;
use crate::wire_stream::WireStream;

/// Parse 本文の最小長（空文字列ステートメント名 cstr・空クエリ cstr・
/// パラメータ件数 i16 の合計）。
const MIN_PARSE_BODY_LEN: usize = 4;
/// Describe 本文の最小長（種別 1 バイト・空文字列名 cstr）。
const MIN_DESCRIBE_BODY_LEN: usize = 2;
/// Bind 本文の最小長（空 portal 名 cstr・空 statement 名 cstr・format code 数
/// i16・パラメータ数 i16・結果 format code 数 i16 の合計）。
const MIN_BIND_BODY_LEN: usize = 8;
/// Execute 本文の最小長（空 portal 名 cstr・max_rows i32 の合計）。
const MIN_EXECUTE_BODY_LEN: usize = 5;
/// Close 本文の最小長（種別 1 バイト・空文字列名 cstr）。
const MIN_CLOSE_BODY_LEN: usize = 2;

/// `post_auth_loop` へ返す、ループを継続するか（応答送出済み。エラー後の
/// 同期回復モードへ入った場合を含む）接続を閉じたか（フレーム違反による
/// ErrorResponse＋lingering close 済み）の合図。
pub(crate) enum LoopSignal {
    Continue,
    Closed,
}

/// body 復号の構造不正。`untrusted` な生バイト列から `get()`/`try_into()` の
/// みで復号する（`unwrap`/`expect`/添字アクセス禁止。`.claude/rules/
/// coding-rust.md` P0）。Parse／Describe／Bind／Execute／Close いずれの body
/// 復号も共有する。
#[derive(Debug)]
pub(crate) enum BodyError {
    /// NUL 終端の cstring を最後まで走査したが終端が見つからなかった。
    MissingNulTerminator,
    /// cstring が UTF-8 として不正。
    InvalidUtf8,
    /// 件数フィールド（パラメータ・format code 等）が負値。
    NegativeCount,
    /// 宣言済みの構造を読み終えた後に余剰バイトが残っている、または宣言から
    /// 期待されるバイト数に満たない。
    TrailingOrTruncatedBytes,
    /// Describe／Close の種別バイトが `'S'`/`'P'` のいずれでもない。
    InvalidTargetKind,
}

impl BodyError {
    fn message(&self) -> &'static str {
        match self {
            BodyError::MissingNulTerminator => {
                "malformed extended query message: missing NUL terminator"
            }
            BodyError::InvalidUtf8 => "malformed extended query message: invalid UTF-8",
            BodyError::NegativeCount => "malformed extended query message: negative count field",
            BodyError::TrailingOrTruncatedBytes => {
                "malformed extended query message: trailing or truncated bytes"
            }
            BodyError::InvalidTargetKind => "malformed extended query message: invalid target kind",
        }
    }
}

/// body の先頭から NUL 終端 cstring を 1 個読む（`pos` を終端の次バイトへ進める）。
fn read_cstring(body: &[u8], pos: &mut usize) -> Result<String, BodyError> {
    let rest = body.get(*pos..).ok_or(BodyError::MissingNulTerminator)?;
    let nul_offset = rest
        .iter()
        .position(|&b| b == 0)
        .ok_or(BodyError::MissingNulTerminator)?;
    let bytes = rest
        .get(..nul_offset)
        .ok_or(BodyError::MissingNulTerminator)?;
    let s = std::str::from_utf8(bytes)
        .map_err(|_| BodyError::InvalidUtf8)?
        .to_string();
    *pos = pos
        .checked_add(nul_offset)
        .and_then(|p| p.checked_add(1))
        .ok_or(BodyError::TrailingOrTruncatedBytes)?;
    Ok(s)
}

/// body から `i16`（ビッグエンディアン）を 1 個読む（`pos` を 2 バイト進める）。
fn read_i16(body: &[u8], pos: &mut usize) -> Result<i16, BodyError> {
    let end = pos
        .checked_add(2)
        .ok_or(BodyError::TrailingOrTruncatedBytes)?;
    let bytes = body
        .get(*pos..end)
        .ok_or(BodyError::TrailingOrTruncatedBytes)?;
    let arr: [u8; 2] = bytes
        .try_into()
        .map_err(|_| BodyError::TrailingOrTruncatedBytes)?;
    *pos = end;
    Ok(i16::from_be_bytes(arr))
}

/// body から `i32`（ビッグエンディアン）を 1 個読む（`pos` を 4 バイト進める）。
fn read_i32(body: &[u8], pos: &mut usize) -> Result<i32, BodyError> {
    let end = pos
        .checked_add(4)
        .ok_or(BodyError::TrailingOrTruncatedBytes)?;
    let bytes = body
        .get(*pos..end)
        .ok_or(BodyError::TrailingOrTruncatedBytes)?;
    let arr: [u8; 4] = bytes
        .try_into()
        .map_err(|_| BodyError::TrailingOrTruncatedBytes)?;
    *pos = end;
    Ok(i32::from_be_bytes(arr))
}

/// 復号済みの Parse メッセージ。
struct ParseMessage {
    name: String,
    query: String,
    num_param_types: usize,
    /// 宣言型 OID 列の生バイト（`num_param_types * 4` バイト。フレーム上限で
    /// 有界）。件数上限（[`MAX_PARAMS`]）の判定を通過した後にだけ
    /// [`decode_declared_oids`] で復号する（上限検証前にアロケーションしない）。
    param_oid_bytes: Vec<u8>,
}

/// 宣言型 OID 列を復号する（呼び出し元が件数 <= [`MAX_PARAMS`] を確認済みで
/// あること）。`as_chunks::<4>` で 4 バイト単位に分割するため添字アクセスを使わない（余りは無視）。
fn decode_declared_oids(bytes: &[u8]) -> Vec<i32> {
    let (chunks, _rest) = bytes.as_chunks::<4>();
    chunks.iter().map(|c| i32::from_be_bytes(*c)).collect()
}

/// Parse（'P'）の body（PostgreSQL wire v3: 文字列名 cstr・クエリ文字列 cstr・
/// パラメータ型 OID 件数 i16・OID 列 i32×件数）を復号する。OID 列は件数分の
/// 存在（長さ整合）のみ検証して生バイトのまま保持し、復号は呼び出し元が件数上限を
/// 確認した後に行う（WIRE-12）。
fn parse_parse_body(body: &[u8]) -> Result<ParseMessage, BodyError> {
    let mut pos = 0usize;
    let name = read_cstring(body, &mut pos)?;
    let query = read_cstring(body, &mut pos)?;
    let count = read_i16(body, &mut pos)?;
    if count < 0 {
        return Err(BodyError::NegativeCount);
    }
    let num_param_types = count as usize;
    let expected_oid_bytes = num_param_types
        .checked_mul(4)
        .ok_or(BodyError::TrailingOrTruncatedBytes)?;
    let remaining = body.get(pos..).ok_or(BodyError::TrailingOrTruncatedBytes)?;
    if remaining.len() != expected_oid_bytes {
        return Err(BodyError::TrailingOrTruncatedBytes);
    }
    Ok(ParseMessage {
        name,
        query,
        num_param_types,
        param_oid_bytes: remaining.to_vec(),
    })
}

/// Describe（'D'）・Close（'C'）が対象とする種別（body 先頭 1 バイトで共通）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetKind {
    Statement,
    Portal,
}

fn read_target_kind(body: &[u8], pos: &mut usize) -> Result<TargetKind, BodyError> {
    let kind = *body.get(*pos).ok_or(BodyError::TrailingOrTruncatedBytes)?;
    *pos = pos
        .checked_add(1)
        .ok_or(BodyError::TrailingOrTruncatedBytes)?;
    match kind {
        b'S' => Ok(TargetKind::Statement),
        b'P' => Ok(TargetKind::Portal),
        _ => Err(BodyError::InvalidTargetKind),
    }
}

struct DescribeMessage {
    target: TargetKind,
    name: String,
}

/// Describe（'D'）の body（種別バイト 'S'/'P'・対象名 cstr）を復号する。
fn parse_describe_body(body: &[u8]) -> Result<DescribeMessage, BodyError> {
    let mut pos = 0usize;
    let target = read_target_kind(body, &mut pos)?;
    let name = read_cstring(body, &mut pos)?;
    if pos != body.len() {
        return Err(BodyError::TrailingOrTruncatedBytes);
    }
    Ok(DescribeMessage { target, name })
}

struct CloseMessage {
    target: TargetKind,
    name: String,
}

/// Close（'C'）の body（種別バイト 'S'/'P'・対象名 cstr）を復号する
/// （[`parse_describe_body`] と同型のレイアウト）。
fn parse_close_body(body: &[u8]) -> Result<CloseMessage, BodyError> {
    let mut pos = 0usize;
    let target = read_target_kind(body, &mut pos)?;
    let name = read_cstring(body, &mut pos)?;
    if pos != body.len() {
        return Err(BodyError::TrailingOrTruncatedBytes);
    }
    Ok(CloseMessage { target, name })
}

/// 復号済みの Bind メッセージ。`param_values` は `$1` から順の生バイト列
/// （`None` は NULL）。総量は body（フレーム上限）で有界。
struct BindMessage {
    portal_name: String,
    statement_name: String,
    param_format_codes: Vec<i16>,
    param_values: Vec<Option<Vec<u8>>>,
    result_format_codes: Vec<i16>,
}

/// Bind（'B'）の body（portal 名 cstr・statement 名 cstr・パラメータ format
/// code 件数 i16＋列・パラメータ件数 i16＋各値（i32 長。-1 は NULL）・結果
/// format code 件数 i16＋列）を復号する。
fn parse_bind_body(body: &[u8]) -> Result<BindMessage, BodyError> {
    let mut pos = 0usize;
    let portal_name = read_cstring(body, &mut pos)?;
    let statement_name = read_cstring(body, &mut pos)?;

    let format_code_count = read_i16(body, &mut pos)?;
    if format_code_count < 0 {
        return Err(BodyError::NegativeCount);
    }
    let mut param_format_codes = Vec::new();
    for _ in 0..format_code_count {
        param_format_codes.push(read_i16(body, &mut pos)?);
    }

    let num_params_declared = read_i16(body, &mut pos)?;
    if num_params_declared < 0 {
        return Err(BodyError::NegativeCount);
    }
    let num_params = num_params_declared as usize;
    // 各値は最低 4 バイト（長さ）を要するため、件数は body 長で有界。
    let mut param_values: Vec<Option<Vec<u8>>> = Vec::new();
    for _ in 0..num_params {
        let len = read_i32(body, &mut pos)?;
        if len == -1 {
            // NULL: 値本体を持たない。
            param_values.push(None);
        } else if len < 0 {
            return Err(BodyError::NegativeCount);
        } else {
            let len = len as usize;
            let end = pos
                .checked_add(len)
                .ok_or(BodyError::TrailingOrTruncatedBytes)?;
            let value = body
                .get(pos..end)
                .ok_or(BodyError::TrailingOrTruncatedBytes)?;
            param_values.push(Some(value.to_vec()));
            pos = end;
        }
    }

    let result_format_count = read_i16(body, &mut pos)?;
    if result_format_count < 0 {
        return Err(BodyError::NegativeCount);
    }
    let mut result_format_codes = Vec::new();
    for _ in 0..result_format_count {
        result_format_codes.push(read_i16(body, &mut pos)?);
    }

    if pos != body.len() {
        return Err(BodyError::TrailingOrTruncatedBytes);
    }

    Ok(BindMessage {
        portal_name,
        statement_name,
        param_format_codes,
        param_values,
        result_format_codes,
    })
}

/// 復号済みの Execute メッセージ。
struct ExecuteMessage {
    portal_name: String,
    max_rows: i32,
}

/// Execute（'E'）の body（portal 名 cstr・max_rows i32）を復号する。
///
/// `max_rows` は untrusted なワイヤ入力であり、PostgreSQL プロトコルでは `0` のみが「無制限取得」を意味する。
/// 負値は `take = (max_rows as usize).min(total)` へそのまま渡すと `as usize` のキャストで巨大値化し
/// 「全行送出」と等価になってしまうため、`0` 専用の意味を負値が僭称しないよう、ここで fail-closed に
/// 拒否して `08P01` へ写像する。
fn parse_execute_body(body: &[u8]) -> Result<ExecuteMessage, BodyError> {
    let mut pos = 0usize;
    let portal_name = read_cstring(body, &mut pos)?;
    let max_rows = read_i32(body, &mut pos)?;
    if max_rows < 0 {
        return Err(BodyError::NegativeCount);
    }
    if pos != body.len() {
        return Err(BodyError::TrailingOrTruncatedBytes);
    }
    Ok(ExecuteMessage {
        portal_name,
        max_rows,
    })
}

/// 文が保持する準備済み文の共有参照（`Empty` は `None`）。保持量の会計で portal との共有を判定する。
fn prepared_arc(stmt: &PreparedStatement) -> Option<&std::sync::Arc<PreparedSql>> {
    match stmt {
        PreparedStatement::Empty => None,
        PreparedStatement::Parsed { prepared, .. }
        | PreparedStatement::Parameterized { prepared, .. } => Some(prepared),
    }
}

/// 接続単位で Parse 済みステートメントを保持する（`sql_bytes` は
/// [`MAX_PREPARED_SQL_BYTES_PER_SESSION`] の累計判定用。`Empty` は空文字列の
/// クエリテキスト——PostgreSQL は空文の Parse を構文エラーにせず受理する）。
pub(crate) enum PreparedStatement {
    Empty,
    /// `$n` を含まない文。Parse 時点の構文形 `parsed` に加え、一時表（TABLE-44・Issue #1684）を持つ
    /// セッションで Bind のたびにセッション対応の経路で検証し直せるよう、元の [`PreparedSql`] も
    /// 保持する（一時表を持たないセッションでは `parsed` をそのまま使い、従来と挙動が同一）。
    Parsed {
        parsed: Box<ParsedSql>,
        prepared: std::sync::Arc<PreparedSql>,
    },
    /// `$n` を含む文（WIRE-12）と、Parse 時の畳み込みがセッション TimeZone を読んだ文。engine の [`PreparedSql`] テンプレートと、
    /// `$n` ごとの公告 OID・バイナリ可否（[`ParamSlot`]）を保持する。Bind が
    /// `engine.bind_prepared` で値を束縛して [`ParsedSql`] を得る。
    Parameterized {
        prepared: std::sync::Arc<PreparedSql>,
        slots: Vec<ParamSlot>,
        /// Parse の時点で Describe(Statement) が成功した主体（現在ロール ID）。失敗した Tx は照会せず、
        /// この主体にだけ公告 OID を返す。`None` は返さない。行を返す文は常に `None`。
        described_for: Option<Option<u64>>,
    },
}

/// `$n` 1 個分の公告情報（Parse が確定し、Describe(S) の
/// `ParameterDescription` と Bind のバイナリ受理判定が参照する）。
/// 宣言 OID は値の検証にも用いる（engine が `parse_sql_prepared_with_declared` で受けた
/// 宣言型として Bind 時に検証する。Issue #2436・WIRE-24 ポインタ）。受理範囲は
/// 互換表（[`binary_param_kind`]）と engine の既存経路で決まり、宣言 OID で広げない。
/// 値は常に engine のリテラル置換経路を通る。
pub(crate) struct ParamSlot {
    /// `ParameterDescription` で公告する型 OID（宣言 OID が 0 以外ならその
    /// echo、それ以外は推論 OID）。
    oid: i32,
    /// バイナリ形式の値の復号種別（Issue #1345）。`Unsupported` は binary 指定を
    /// `0A000` で拒否する。復号結果は正規テキストとして engine へ渡す。
    binary: BinaryParam,
}

/// 型 OID 0 と並んで「宣言なし」として扱う unknown（705）。PostgreSQL も unknown 宣言を
/// 文脈から推論するため、推論・公告は OID 0 と同じにする（Issue #2436）。
const UNKNOWN_OID: i32 = 705;

/// 本 DB が持たない型の OID（`WireType::ALL` に無いもの）を宣言した印
/// （Issue #2438・WIRE-24 ポインタ）。[`HandlerError::UnsupportedParamType`] へ写す。
#[derive(Debug, PartialEq, Eq)]
struct UnsupportedOid;

/// 宣言 OID を engine の宣言型へ写す（Issue #2436・#2438・WIRE-24 ポインタ）。
/// 0・unknown（705）は `Ok(None)`（宣言なしとして推論）、持つ型は `Ok(Some(宣言型))`、
/// それ以外（未知・負・配列型の OID）は `Err(UnsupportedOid)`（fail-closed）。
/// 「持つ型」の判定元は `WireType::ALL`（`from_oid`）のみで、第 2 の表は作らない。
fn declared_param_type_for_oid(oid: i32) -> Result<Option<DeclaredParamType>, UnsupportedOid> {
    if oid == 0 || oid == UNKNOWN_OID {
        return Ok(None);
    }
    result_encoder::WireType::from_oid(oid)
        .and_then(|ty| ty.declared_param_type())
        .map(Some)
        .ok_or(UnsupportedOid)
}

/// 宣言 OID のうち、text 系スロットへバイナリ（UTF-8 バイト恒等）を許す型。
/// 0（未指定）・25（text）・1043（varchar）。
const TEXT_LIKE_DECLARED_OIDS: [i32; 3] = [0, 25, 1043];

/// `CHAR(n)`（bpchar）スロットが受理する宣言 OID。上記に加えて 1042（bpchar）。
/// text／varchar スロットでは 1042 を受理しない: PostgreSQL では bpchar→text キャストで
/// 末尾空白が落ちるため、UTF-8 恒等で受けると値の意味が変わる（fail-closed。Issue #1565）。
const BPCHAR_SLOT_DECLARED_OIDS: [i32; 4] = [0, 25, 1043, 1042];

/// 推論スロット型と実効 OID（宣言 OID が 0 以外ならそれ、0 なら推論 OID）から
/// バイナリ復号種別を決める（Issue #1345）。推論型との互換表に載らない組み合わせは
/// すべて `Unsupported`（fail-closed）。PostgreSQL の暗黙キャスト（float4→float8 等）より意図的に厳しい: 値の意味が暗黙キャストと変わりうる
/// 組み合わせを受理しない。宣言型と文脈型の変換可否は #2437 が engine の Parse 段で先に判定する
/// ため、ここは変換可否を担わず、バイナリ形式の受理範囲を fail-closed のまま据え置く。宣言型をスロット型とする
/// `Declared` だけは宣言型そのものの受信形式を受理する。
#[deny(clippy::wildcard_enum_match_arm)]
fn binary_param_kind(ty: &PreparedParamType, declared_oid: i32, effective_oid: i32) -> BinaryParam {
    use engine::catalog::ColumnType;
    let text_like = || {
        if TEXT_LIKE_DECLARED_OIDS.contains(&declared_oid) {
            BinaryParam::Utf8Identity
        } else {
            BinaryParam::Unsupported
        }
    };
    let only = |oid: i32, kind: BinaryParam| {
        if effective_oid == oid {
            kind
        } else {
            BinaryParam::Unsupported
        }
    };
    match ty {
        PreparedParamType::Text => text_like(),
        PreparedParamType::VectorText => BinaryParam::Unsupported,
        // 宣言型がスロット型（推論不能位置・未参照番号）。実効 OID は宣言 OID そのもの。
        // Numeric・日時・JSON のバイナリは未対応のまま（WIRE-14。Numeric は別 Issue）。
        PreparedParamType::Declared(d) => match d {
            DeclaredParamType::Int2 => BinaryParam::Int2,
            DeclaredParamType::Int4 => BinaryParam::Int4,
            DeclaredParamType::Int8 => BinaryParam::Int8,
            DeclaredParamType::Float4 => BinaryParam::Float4,
            DeclaredParamType::Float8 => BinaryParam::Float8,
            DeclaredParamType::Bool => BinaryParam::Bool,
            DeclaredParamType::Bytea => BinaryParam::Bytea,
            DeclaredParamType::Uuid => BinaryParam::Uuid,
            DeclaredParamType::Time => BinaryParam::Time,
            // 列スロットと同じ復号器（timestamptz=1184・interval=1186。TABLE-33・TABLE-34）。
            DeclaredParamType::TimestampTz => BinaryParam::TimestampTz,
            DeclaredParamType::Interval => BinaryParam::Interval,
            DeclaredParamType::Text | DeclaredParamType::Varchar | DeclaredParamType::Bpchar => {
                BinaryParam::Utf8Identity
            }
            DeclaredParamType::Numeric
            | DeclaredParamType::Date
            | DeclaredParamType::Timestamp
            | DeclaredParamType::Json
            | DeclaredParamType::Jsonb => BinaryParam::Unsupported,
        },
        PreparedParamType::Column(meta) => match meta {
            // `id` は実効 1700（NUMERIC。宣言 0 または 1700）を numeric バイナリで受理し、
            // 値の可否は engine の id 束縛規則（小数・負値の拒否）に任せる（Issue #2443）。
            ColumnMeta::Id => match effective_oid {
                1700 => BinaryParam::Numeric,
                other => int_kind(other),
            },
            ColumnMeta::Computed { .. }
            | ColumnMeta::AliasedId { .. }
            | ColumnMeta::Record { .. } => BinaryParam::Unsupported,
            ColumnMeta::Scalar { ty, .. } => match ty {
                ColumnType::Text | ColumnType::Varchar(_) => text_like(),
                ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt => {
                    int_kind(effective_oid)
                }
                ColumnType::Real => only(700, BinaryParam::Float4),
                ColumnType::Double => only(701, BinaryParam::Float8),
                ColumnType::Boolean => only(16, BinaryParam::Bool),
                ColumnType::Bytea => only(17, BinaryParam::Bytea),
                ColumnType::Uuid => only(2950, BinaryParam::Uuid),
                // TIME スロットは time（OID 1083）のみバイナリ受理（TABLE-32・Issue #1571）。
                ColumnType::Time => only(1083, BinaryParam::Time),
                // TIMESTAMPTZ スロットは timestamptz（OID 1184）のみバイナリ受理（TABLE-33・
                // Issue #1577）。宣言 1114／25 のバイナリは意味が変わるため `0A000`。
                ColumnType::TimestampTz => only(1184, BinaryParam::TimestampTz),
                // INTERVAL スロットは interval（OID 1186）のみバイナリ受理（TABLE-34・Issue #1583）。
                // 宣言 25 等のバイナリは意味が変わるため `0A000`（fail-closed）。
                ColumnType::Interval => only(1186, BinaryParam::Interval),
                // CHAR(n) スロット（bpchar＝OID 1042）。値は engine のリテラル置換経路を通り、
                // 非 NULL 書き込みの可否は engine 側の契約に従う（Issue #1565）。
                ColumnType::Bpchar(_) => {
                    if BPCHAR_SLOT_DECLARED_OIDS.contains(&declared_oid) {
                        BinaryParam::Utf8Identity
                    } else {
                        BinaryParam::Unsupported
                    }
                }
                // NUMERIC スロットは numeric（OID 1700）のみバイナリ受理（WIRE-26・Issue #2443）。
                // 宣言 20／23／25／701 等は値の意味が変わりうるため `0A000`（fail-closed）。
                ColumnType::Numeric { .. } => only(1700, BinaryParam::Numeric),
                ColumnType::Vector(_)
                | ColumnType::Date
                | ColumnType::Timestamp
                | ColumnType::Json
                | ColumnType::Jsonb
                | ColumnType::Array(_)
                | ColumnType::Enum(_)
                // `bit` のバイナリ形式は対象外（Issue #2021）。text 形式のみ受理する。
                | ColumnType::Bit(_)
                | ColumnType::Oid | ColumnType::Reg(_)
                // `halfvec` のバイナリ形式（`halfvec_recv`）も対象外（Issue #2014）。
                | ColumnType::HalfVec(_)
                // `int8vec` のバイナリ形式も対象外（Issue #2018）。
                | ColumnType::Int8Vec(_)
                // `sparsevec` のバイナリ形式も対象外（Issue #2025）。
                | ColumnType::SparseVec(_) => BinaryParam::Unsupported,
            },
        },
    }
}

/// 整数スロットの実効 OID から復号種別を選ぶ（int2=21・int4=23・int8=20 のみ）。
/// 範囲外の値（SMALLINT スロットへの広い整数等）は engine の束縛段が `22003` で拒否する。
fn int_kind(effective_oid: i32) -> BinaryParam {
    match effective_oid {
        21 => BinaryParam::Int2,
        23 => BinaryParam::Int4,
        20 => BinaryParam::Int8,
        _ => BinaryParam::Unsupported,
    }
}

/// 接続単位（`handshake` の接続ループが `SessionState` と並べて所有し、接続終了
/// で破棄）の名前付き／無名ステートメント保持。無名（`""`）は
/// 件数上限にカウントせず黙って置換する（PostgreSQL の既定挙動）。
pub(crate) struct PreparedStatementStore {
    statements: std::collections::HashMap<String, (PreparedStatement, usize)>,
    total_sql_bytes: usize,
    /// ストアからは外れたが、portal が準備済み文（`prepared_snapshot`）を保持し続けている文の
    /// 弱参照とバイト数。最後の参照が消えるまで [`MAX_PREPARED_SQL_BYTES_PER_SESSION`] に算入する
    /// （無名 statement の再 Parse や Close で台帳から外しても、旧文が portal 経由で生存するため）。
    /// 要素数は生存 portal 数（[`MAX_PORTALS_PER_SESSION`] + 無名）以下に抑えられ、挿入のたびに掃除する。
    orphans: Vec<(std::sync::Weak<PreparedSql>, usize)>,
    /// 名前付きステートメント件数の上限。既定は
    /// [`crate::limits::MAX_PREPARED_STATEMENTS_PER_SESSION`]、`--max-prepared-statements`
    /// （Issue #2454・WIRE-25 ポインタ）で起動時に上書きされる。
    max_named: usize,
}

/// 保持上限超過・構造違反。
#[derive(Debug)]
enum StoreError {
    NameTooLong,
    DuplicateName,
    TooManyStatements,
    TotalBytesExceeded,
}

impl PreparedStatementStore {
    /// 既定上限での構築（本番経路は `with_*` を使うためテスト専用）。
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_max_named(crate::limits::MAX_PREPARED_STATEMENTS_PER_SESSION)
    }

    /// 名前付きステートメント件数の上限を指定して構築する（Issue #2454）。
    pub(crate) fn with_max_named(max_named: usize) -> Self {
        PreparedStatementStore {
            statements: std::collections::HashMap::new(),
            total_sql_bytes: 0,
            orphans: Vec::new(),
            max_named,
        }
    }

    /// `name`・`sql_bytes`（Parse 対象の生クエリテキストのバイト長。保持バイト
    /// 上限の判定基準）・`statement` を保持する。上限判定はアロケーション
    /// （`HashMap::insert`）より前に行う。
    fn insert(
        &mut self,
        name: String,
        sql_bytes: usize,
        statement: PreparedStatement,
    ) -> Result<(), StoreError> {
        let is_anonymous = name.is_empty();
        if !is_anonymous {
            if name.len() > MAX_STATEMENT_NAME_LEN {
                return Err(StoreError::NameTooLong);
            }
            if self.statements.contains_key(&name) {
                return Err(StoreError::DuplicateName);
            }
            // 無名（""）エントリは件数上限にカウントしない契約（構造体コメント
            // 参照）。`statements.len()` には無名分も含まれるため、名前付き
            // （非空キー）のみを数え上げて判定する。
            let named_count = self.statements.keys().filter(|k| !k.is_empty()).count();
            if named_count >= self.max_named {
                return Err(StoreError::TooManyStatements);
            }
        }

        // 既存の同名エントリ（無名の再 Parse による黙った置換）が保持していた
        // バイト数を先に差し引いてから累計判定する。
        // 置換される文を portal が保持している場合は、バイト数を差し引かず孤児として算入し続ける。
        self.sweep_orphans();
        let existing = self
            .statements
            .get(&name)
            .map(|(stmt, bytes)| (*bytes, prepared_arc(stmt).map(std::sync::Arc::downgrade)));
        let held_by_portal = existing
            .as_ref()
            .and_then(|(_, weak)| weak.as_ref())
            .is_some_and(|w| w.strong_count() > 1);
        let credit = match existing {
            Some((bytes, _)) if !held_by_portal => bytes,
            _ => 0,
        };
        let new_total = self
            .total_sql_bytes
            .saturating_sub(credit)
            .checked_add(self.orphan_bytes())
            .and_then(|t| t.checked_add(sql_bytes))
            .ok_or(StoreError::TotalBytesExceeded)?;
        if new_total > MAX_PREPARED_SQL_BYTES_PER_SESSION {
            return Err(StoreError::TotalBytesExceeded);
        }

        let old_bytes = existing.as_ref().map_or(0, |(b, _)| *b);
        if held_by_portal {
            if let Some((bytes, Some(weak))) = existing {
                self.orphans.push((weak, bytes));
            }
        }
        self.total_sql_bytes = self
            .total_sql_bytes
            .saturating_sub(old_bytes)
            .saturating_add(sql_bytes);
        self.statements.insert(name, (statement, sql_bytes));
        Ok(())
    }

    fn get(&self, name: &str) -> Option<&PreparedStatement> {
        self.statements.get(name).map(|(stmt, _)| stmt)
    }

    /// Close（'C'。statement 対象。Issue #934）が呼ぶ。存在しない名前を渡しても
    /// 何もせず成功する（PostgreSQL と同じ挙動）。累計バイト数も併せて減算する。
    fn remove(&mut self, name: &str) {
        if let Some((stmt, bytes)) = self.statements.remove(name) {
            self.total_sql_bytes = self.total_sql_bytes.saturating_sub(bytes);
            if let Some(arc) = prepared_arc(&stmt) {
                if std::sync::Arc::strong_count(arc) > 1 {
                    self.orphans.push((std::sync::Arc::downgrade(arc), bytes));
                }
            }
        }
    }

    /// 名前付きの準備済み文をすべて外す（無名は残す。`DISCARD ALL`。Issue #3545）。portal が保持中の文は
    /// [`Self::remove`] と同じく孤児として算入し続ける。
    fn remove_all_named(&mut self) {
        let names: Vec<String> = self
            .statements
            .keys()
            .filter(|k| !k.is_empty())
            .cloned()
            .collect();
        for name in names {
            self.remove(&name);
        }
    }

    /// 最後の参照が消えた孤児を台帳から外す。
    fn sweep_orphans(&mut self) {
        self.orphans.retain(|(w, _)| w.strong_count() > 0);
    }

    /// 生存している孤児のバイト数合計（飽和加算）。
    fn orphan_bytes(&self) -> usize {
        self.orphans
            .iter()
            .filter(|(w, _)| w.strong_count() > 0)
            .fold(0usize, |acc, (_, b)| acc.saturating_add(*b))
    }
}

/// Bind（Issue #934）が構築する portal の実行対象本体。`PreparedStatement` の
/// `Empty`／`Parsed` と同型（`ParsedSql: Clone` のため Bind 時点の値を複製して
/// portal 側に保持し、後から statement が再 Parse されても portal の実行対象は
/// 変わらない契約——PostgreSQL の「bind snapshots the plan」と同じ動作）。
enum PortalBody {
    Empty,
    /// `ParsedSql` は大きい列挙体のため Box で包み、`Empty` との大きさの差を抑える
    /// （clippy `large_enum_variant`）。
    Parsed(Box<ParsedSql>),
}

/// portal が保持する未送出行と、完了時に使う `CommandComplete` タグの組み立て
/// 方（[`crate::simple_query::TagShape`]）。
/// 中断 portal が保持する 1 行の保守的なメモリ見積り（上限会計用）。
/// 保持対象は wire 表現ではなく [`engine::sql::exec::ResultRow`] 自体のため、
/// 行本体・`Cell` 配列・文字列／ベクトル／バイト列のヒープ領域を合算する。NULL や短い値の
/// 多い行では `Cell` 配列が wire 表現を大幅に上回るため、`frame_len` 単独では上限を超えて
/// 保持できてしまう。配列セルも [`retained_array_bytes`] で
/// 要素配列と要素内ヒープの実保持量を合算する（wire 表現では代用しない）。
/// `_frame_len` は呼び出し互換のため受け取るだけで会計には使わない。
fn retained_row_bytes(row: &engine::sql::exec::ResultRow, _frame_len: usize) -> usize {
    use engine::sql::exec::Cell;
    let mut total = std::mem::size_of::<engine::sql::exec::ResultRow>()
        .saturating_add(row.cells.len().saturating_mul(std::mem::size_of::<Cell>()));
    for cell in &row.cells {
        let heap = match cell {
            Cell::Text(s) | Cell::Json(s) => s.len(),
            Cell::Vector(v) => v.len().saturating_mul(std::mem::size_of::<f32>()),
            Cell::Bytes(b) => b.len(),
            Cell::Array(a) => retained_array_bytes(a),
            _ => 0,
        };
        total = total.saturating_add(heap);
    }
    total
}

/// 配列セル 1 個の保持量見積り。要素スロット（`Option<T>`）の配列分に加え、文字列・
/// バイト列要素のヒープ領域（`String`／`Vec` の本体と内容）を合算する。
fn retained_array_bytes(array: &engine::row_codec::ArrayValue) -> usize {
    use engine::row_codec::ArrayValue;
    fn slots<T>(items: &[Option<T>]) -> usize {
        items.len().saturating_mul(std::mem::size_of::<Option<T>>())
    }
    fn strings(items: &[Option<String>]) -> usize {
        items.iter().fold(slots(items), |acc, it| {
            acc.saturating_add(it.as_ref().map_or(0, String::capacity))
        })
    }
    match array {
        // 次元付きは平坦な要素列の保持量に次元長の分を足す（Issue #1605）。
        ArrayValue::Multi(m) => retained_array_bytes(m.inner())
            .saturating_add(m.dims().len().saturating_mul(std::mem::size_of::<u32>())),
        ArrayValue::Text(v) | ArrayValue::Json(v) | ArrayValue::Jsonb(v) | ArrayValue::Enum(v) => {
            strings(v)
        }
        ArrayValue::Bool(v) => slots(v),
        ArrayValue::SmallInt(v) => slots(v),
        ArrayValue::Integer(v) | ArrayValue::Date(v) => slots(v),
        ArrayValue::BigInt(v)
        | ArrayValue::Timestamp(v)
        | ArrayValue::Time(v)
        | ArrayValue::TimestampTz(v) => slots(v),
        ArrayValue::Real(v) => slots(v),
        ArrayValue::Double(v) => slots(v),
        ArrayValue::Uuid(v) => slots(v),
        ArrayValue::Interval(v) => slots(v),
        ArrayValue::Numeric(v) => slots(v),
        ArrayValue::Bytea(v) => v.iter().fold(slots(v), |acc, it| {
            acc.saturating_add(it.as_ref().map_or(0, Vec::capacity))
        }),
        // `BIT(n)[]`（Issue #3235）: スロット + 各要素のバイト列の長さ。
        ArrayValue::Bit(v) => v.iter().fold(slots(v), |acc, it| {
            acc.saturating_add(it.as_ref().map_or(0, |b| b.as_bytes().len()))
        }),
    }
}

/// 中断 portal が保持する列メタの保守的なメモリ見積り（上限会計用）。
fn retained_columns_bytes(columns: &[ColumnMeta]) -> usize {
    let mut total = columns
        .len()
        .saturating_mul(std::mem::size_of::<ColumnMeta>());
    for c in columns {
        let name_len = match c {
            ColumnMeta::Id => 0,
            ColumnMeta::AliasedId { name }
            | ColumnMeta::Scalar { name, .. }
            | ColumnMeta::Computed { name, .. }
            | ColumnMeta::Record { name, .. } => name.len(),
        };
        total = total.saturating_add(name_len);
    }
    total
}

struct PortalRows {
    /// 未送出の行（値）と、中断時点のエンコード済みバイト数（保持上限の会計用）。
    /// `max_rows` ごとに任意の境界で分割送出するため行単位で保持し、`DataRow` への
    /// 整形は送出時の現在のセッション TimeZone で行う（中断中の `SET TIME ZONE` を
    /// 再開後の送出へ反映する。TABLE-33・Issue #1575）。
    frames: std::collections::VecDeque<(engine::sql::exec::ResultRow, usize)>,
    /// 保持行の列メタ（送出時の整形に使う）。
    columns: Vec<ColumnMeta>,
    /// `columns` の保守的なヒープ見積り（[`retained_columns_bytes`]）。保持上限の会計に
    /// 行の見積りと合算する（中断 portal 数に比例して列メタが無計上で残らないようにする）。
    columns_bytes: usize,
    shape: crate::simple_query::TagShape,
    /// この portal の実行が書き込み系文（`INSERT`/`UPDATE`/`DELETE`/`TRUNCATE` 等の `RETURNING` 込み）を
    /// commit 済みかどうか。`true` の場合、この中断保持分の続きを送出する際のエンコード・IO 失敗は
    /// 「commit は既に成功している後処理の失敗」であり、[`HandlerError::PostCommit`] として
    /// `state=may_be_committed` detail 付きの ErrorResponse へ写像する（`RECOVER-5` (3)・ERR-5 の
    /// detail 契約を、panic 経由の緊急応答だけでなく通常の Err 経路にも適用する）。
    committed: bool,
}

/// portal の実行状態。
enum PortalState {
    /// 未実行（初回 Execute 待ち）。
    Ready,
    /// `max_rows` 制限により行送出の途中（`PortalSuspended` 済み）。
    Suspended(PortalRows),
    /// 完了済み（副作用は再実行しない。再 Execute には保持済みの `tag`
    /// （実装既定値として件数 0 のタグ）を返す契約）。
    Done { tag: String },
    /// この portal への Execute 実行を試みたが失敗した終端状態。
    /// `engine::execute_parsed_in_txn` を呼ぶ**前**に立て、成功した
    /// 場合のみ末尾で `Done`／`Suspended` へ上書きする（`execute_portal`
    /// 参照）。こうすることで、実行本体の呼び出し自体が失敗した場合・
    /// 呼び出し成功後の後処理（結果列整合検査・行エンコード・中断バイト
    /// 上限判定・応答フレーム送出）が失敗した場合のいずれも、以降の
    /// 再 Execute で `engine::execute_parsed_in_txn` を再実行して副作用を
    /// 重複させることを防ぐ（再 Execute は `HandlerError::PortalFailed` で拒否し、実行し直すには
    /// 新しい Bind で portal を作り直す必要がある）。
    Failed,
    /// Tx の終了で保持行を捨てた `FETCH` の portal の終端状態（[`PortalStore::expire_unsent_rows_of_ended_txn`]）。
    /// 保持フレームは持たない。再 Execute は `34000` で拒否し、`Failed` へ移す。
    Expired,
}

/// カーソル `FETCH`（[`engine::sql::cursor::CursorStatement::Fetch`]）の portal が、Bind で列を求めた時点で
/// 記録したトランザクション世代・カーソル個体識別子（終了したカーソルの FETCH portal から行を送出させない
/// ための束縛）。最初の Execute と中断保持分（[`PortalState::Suspended`]）の再送出の前に
/// [`engine::sql::transaction::SessionTransaction::active_generation`]／`cursor_id` と突き合わせ、
/// `COMMIT`／`ROLLBACK`（→ 世代不一致）や、`CLOSE`・同名での再 `DECLARE`（`CLOSE` は世代を変えないため、
/// いずれも識別子不一致）を挟んでいないかを検証する。`Fetch` 以外の文から作られた portal は
/// 常に `None`（この検証の対象外）。
#[derive(Debug, Clone)]
struct CursorBinding {
    /// 束縛先のカーソル名（`FETCH ... FROM <name>`）。再送出前の検証で
    /// `SessionTransaction::cursor_id` を引くために使う（`portal.body` から
    /// 都度再解体しない）。
    cursor_name: String,
    /// Bind 時の明示 Tx 世代（`Idle` で束縛した held の個体は `None`）。
    txn_generation: Option<u64>,
    cursor_id: u64,
    /// Bind 時に `WITH HOLD` の個体へ束縛したか（Describe(Portal) の個体照合・D4 再検査の対象）。
    hold: bool,
}

impl CursorBinding {
    /// 行 5 の照合に渡す期待値（世代は wire だけが知る）。
    fn bound(
        &self,
        txn: &engine::sql::transaction::SessionTransaction,
    ) -> engine::core::cursor_precedence::BoundCursor {
        engine::core::cursor_precedence::BoundCursor {
            id: self.cursor_id,
            generation_ok: txn.active_generation() == self.txn_generation,
        }
    }

    /// Bind 時に記録した世代・カーソル個体が現在も有効かを返す。初回 Execute と
    /// 中断保持分の再送出の双方が共有する照合条件（束縛なしの扱いと失敗時の状態遷移は
    /// 各呼び出し元が決める）。
    fn is_still_valid(&self, txn: &engine::sql::transaction::SessionTransaction) -> bool {
        txn.active_generation() == self.txn_generation
            && txn.cursor_id(&self.cursor_name) == Some(self.cursor_id)
    }
}

struct Portal {
    /// この portal を作った statement 名（Close(Statement) が派生 portal も
    /// 連動して閉じるために使う）。
    source_statement: String,
    /// 登録時の [`PortalStore::deallocate_epoch`]（[`PortalStore::insert`] が入れる）。
    deallocate_epoch: u64,
    body: PortalBody,
    /// Bind 時点で `describe_parsed_in_session`（`PortalBody::Parsed`）から
    /// 求めた結果列（`PortalBody::Empty` は常に `None`）。Describe(Portal) の
    /// 応答と、Execute の結果列整合ガードの両方に使う。
    columns: Option<Vec<ColumnMeta>>,
    /// Bind の結果 format code を `columns` の列数へ解決した値（WIRE-14・
    /// `result_encoder::ResultFormats::resolve`）。`columns` が `None`
    /// （結果列なしの statement）の場合は常に空。Describe(Portal) の
    /// `RowDescription` と Execute の `DataRow` 双方が同じ値を参照し、
    /// 「Bind 時点で確定した形式を Execute まで一貫させる」契約を保つ
    /// （PostgreSQL の Bind 規則と同じ）。
    result_formats: Vec<result_encoder::FormatCode>,
    state: PortalState,
    /// [`CursorBinding`] 参照。`FETCH` の portal は Bind で列を求めた時点の個体を記録し
    /// （[`fetch_cursor_binding`]）、以降は書き換えない。`FETCH` 以外は常に `None`。
    cursor_binding: Option<CursorBinding>,
    /// Bind 時点の明示トランザクション世代（`SessionTransaction::
    /// active_generation`。`Idle` 等では `None`）。Sync を越えて名前付き portal を
    /// 保持するか（[`PortalStore::retain_named_for_generation`]）と、越えた後に
    /// 所属トランザクションが終了したか（[`PortalStore::discard_retained_outside_generation`]）
    /// の判定に使う（WIRE-11・SQL-31・TASK-221・Issue #1174）。
    bound_txn_generation: Option<u64>,
    /// Sync を実際に越えて保持された portal か。[`PortalStore::discard_retained_outside_generation`]
    /// の削除対象を限定する印（同一サイクルの portal は
    /// [`PortalStore::expire_unsent_rows_of_ended_txn`] が保持行だけを捨てる）。
    survived_sync: bool,
    /// Bind が束縛した値のバイト合計（`$n` を含まない文は 0）。束縛済み
    /// `ParsedSql` が値を保持するため、接続全体の合計を
    /// [`MAX_BOUND_PARAM_BYTES_PER_SESSION`] で制限する（[`PortalStore::insert`]）。
    /// portal ごとの値から都度合算するため、除去経路での減算漏れが起きない。
    bound_bytes: usize,
    /// Bind 時点の準備済み文（権限再検査用のスナップショット。`PreparedStatement::Empty` は `None`）。
    /// Execute の読み取り権限再検査は、現在の statement を名前で引き直さず必ずこの値を使う
    /// （無名 statement の置換・破棄後も、実行する文と検査する文を同一にそろえる。Issue #1967）。
    /// 不変の準備済み文は `Arc` で statement と共有する（Bind ごとに深く複製しないため、多数の portal を
    /// 開いても保持量は増えず、[`MAX_PREPARED_SQL_BYTES_PER_SESSION`] の算入外の複製が生じない）。
    prepared_snapshot: Option<std::sync::Arc<PreparedSql>>,
    /// Bind 時点で文が直接参照した relation の同一性。Execute の権限再検査の前に、同じ定義のままかを
    /// 照合する（DROP・置換・再作成された relation の古い展開結果を実行しない。Issue #1967）。
    relation_identity: engine::core::PreparedRelationIdentity,
}

/// 中断 portal が束縛した `WITH HOLD` の個体への要求の受け口（ADR `sql-cursor-with-hold.md` D6）。
/// portal の保持行を手放す全経路が [`set_state`]・[`release_portal`]・[`abandon_resumed_portal`] 経由で呼ぶ。
/// 閉鎖は id 指定。Tx が `Failed`（`ROLLBACK TO` で続く場合を含む）のときは hold を問わず閉じ、
/// それ以外は `WITH HOLD` だけを閉じる（`Active` でクライアントが自分で捨てる経路は従来どおり）。
trait RetainedCursorSink {
    fn close_abandoned(&mut self, id: u64);
    fn set_pending(&mut self, id: u64, pending: bool);
}

impl RetainedCursorSink for engine::sql::transaction::SessionTransaction<'_> {
    fn close_abandoned(&mut self, id: u64) {
        // `FailedRecoverable` は `ROLLBACK TO` で Tx が続く。未送信のまま捨てた `WITHOUT HOLD` の個体を
        // 残すと位置だけが進んだまま再利用されるため、hold を問わず閉じる。
        if self.status() == engine::sql::transaction::TransactionStatus::Failed {
            let _ = self.close_cursor_by_id(id);
        } else {
            let _ = self.close_abandoned_cursor(id);
        }
    }
    fn set_pending(&mut self, id: u64, pending: bool) {
        self.set_cursor_rows_pending(id, pending);
    }
}

/// 接続が engine 未接続の経路（Tx が無く、カーソルも無い）では何もしない。
impl RetainedCursorSink for Option<&mut engine::sql::transaction::SessionTransaction<'_>> {
    fn close_abandoned(&mut self, id: u64) {
        if let Some(t) = self.as_mut() {
            RetainedCursorSink::close_abandoned(&mut **t, id);
        }
    }
    fn set_pending(&mut self, id: u64, pending: bool) {
        if let Some(t) = self.as_mut() {
            RetainedCursorSink::set_pending(&mut **t, id, pending);
        }
    }
}

/// 応答を届けられなかった取得が動かした個体を、hold を問わず id で閉じる
/// （`moved` は実行直後の `take_cursor_motion`。位置だけが進んだ個体を `ROLLBACK TO` の後に残さない）。
/// 簡易クエリ（`simple_query`）と共有する。
pub(crate) fn close_moved(
    txn: &mut engine::sql::transaction::SessionTransaction<'_>,
    moved: Option<u64>,
) {
    if let Some(id) = moved {
        let _ = txn.close_cursor_by_id(id);
    }
}

/// 未送信の行（空でない `Suspended` の保持フレーム）を持つか。
fn holds_unsent_rows(portal: &Portal) -> bool {
    matches!(&portal.state, PortalState::Suspended(r) if !r.frames.is_empty())
}

/// portal の状態遷移の唯一の入口。保持行を持つ状態から `Failed`／`Ready`／`Expired` へ倒すときは束縛した個体を閉じ、
/// `Suspended`・`Done` へ移るときは未送信行の印を付け外しする。
fn set_state(portal: &mut Portal, next: PortalState, sink: &mut dyn RetainedCursorSink) {
    let was = holds_unsent_rows(portal);
    portal.state = next;
    let Some(binding) = &portal.cursor_binding else {
        return;
    };
    match &portal.state {
        PortalState::Failed | PortalState::Ready | PortalState::Expired => {
            if was {
                sink.close_abandoned(binding.cursor_id);
            }
        }
        // 印は個体単位で共有されるため、自分が未送信行を持っていたときだけ外す（別 portal の印を消さない）。
        PortalState::Done { .. } => {
            if was {
                sink.set_pending(binding.cursor_id, false);
            }
        }
        PortalState::Suspended(r) => {
            let now = !r.frames.is_empty();
            if now || was {
                sink.set_pending(binding.cursor_id, now);
            }
        }
    }
}

/// portal を捨てる（削除・置換・失効）経路の入口。保持行があれば束縛した個体を閉じる。
fn release_portal(portal: &Portal, sink: &mut dyn RetainedCursorSink) {
    if holds_unsent_rows(portal) {
        if let Some(binding) = &portal.cursor_binding {
            sink.close_abandoned(binding.cursor_id);
        }
    }
}

/// 再開が失敗した portal を `Failed` へ倒す。次の Execute は `PortalFailed` になり、欠けた行から再開しない。
/// `FETCH` の portal は束縛した個体も hold を問わず閉じる（取り出し済みの失敗は `set_state` から未送信が見えない）。
fn abandon_resumed_portal(
    portal: &mut Portal,
    txn: &mut engine::sql::transaction::SessionTransaction<'_>,
) {
    if let Some(binding) = &portal.cursor_binding {
        let _ = txn.close_cursor_by_id(binding.cursor_id);
    }
    set_state(portal, PortalState::Failed, txn);
}

/// 接続単位で portal を保持する（[`PreparedStatementStore`] と同型の設計）。
pub(crate) struct PortalStore {
    portals: std::collections::HashMap<String, Portal>,
    /// `DEALLOCATE ALL` の回数（Issue #4575）。これより前に登録した portal は、名前付きの文の名前と
    /// 結び付けない（[`Self::remove_all_for_statement`]）。
    deallocate_epoch: u64,
}

#[derive(Debug)]
enum PortalStoreError {
    NameTooLong,
    DuplicateName,
    TooManyPortals,
    BoundBytesExceeded,
}

impl PortalStore {
    fn new() -> Self {
        PortalStore {
            portals: std::collections::HashMap::new(),
            deallocate_epoch: 0,
        }
    }

    fn insert(
        &mut self,
        name: String,
        mut portal: Portal,
        sink: &mut dyn RetainedCursorSink,
    ) -> Result<(), PortalStoreError> {
        let is_anonymous = name.is_empty();
        if !is_anonymous {
            if name.len() > MAX_STATEMENT_NAME_LEN {
                return Err(PortalStoreError::NameTooLong);
            }
            if self.portals.contains_key(&name) {
                return Err(PortalStoreError::DuplicateName);
            }
            let named_count = self.portals.keys().filter(|k| !k.is_empty()).count();
            if named_count >= MAX_PORTALS_PER_SESSION {
                return Err(PortalStoreError::TooManyPortals);
            }
        }
        // 束縛値バイトの接続全体上限（同名 portal の置換分は差し引く）。
        let others = self
            .portals
            .iter()
            .filter(|(n, _)| n.as_str() != name)
            .fold(0usize, |acc, (_, p)| acc.saturating_add(p.bound_bytes));
        match others.checked_add(portal.bound_bytes) {
            Some(total) if total <= MAX_BOUND_PARAM_BYTES_PER_SESSION => {}
            _ => return Err(PortalStoreError::BoundBytesExceeded),
        }
        portal.deallocate_epoch = self.deallocate_epoch;
        if let Some(replaced) = self.portals.insert(name, portal) {
            release_portal(&replaced, sink);
        }
        Ok(())
    }

    fn get(&self, name: &str) -> Option<&Portal> {
        self.portals.get(name)
    }

    fn get_mut(&mut self, name: &str) -> Option<&mut Portal> {
        self.portals.get_mut(name)
    }

    /// Close（'C'。portal 対象）が呼ぶ。存在しない名前を渡しても何もせず成功
    /// する（PostgreSQL と同じ挙動）。
    fn remove(&mut self, name: &str, sink: &mut dyn RetainedCursorSink) {
        if let Some(removed) = self.portals.remove(name) {
            release_portal(&removed, sink);
        }
    }

    /// 簡易クエリ（`'Q'`）処理の直前に無名 portal のみを破棄する
    /// （[`ExtendedQueryState::discard_unnamed_for_simple_query`] が呼ぶ。
    /// PostgreSQL が simple Query の暗黙 Bind と同一視する契約）。
    fn remove_anonymous(&mut self, sink: &mut dyn RetainedCursorSink) {
        self.remove("", sink);
    }

    /// 全 portal を破棄する（[`handle_sync`] が `Idle`／`Failed`・世代不明の
    /// ときに呼ぶ fail-closed 側の経路。明示トランザクション中の Sync は
    /// [`PortalStore::retain_named_for_generation`] が担当。WIRE-11・SQL-31・
    /// TASK-221・Issue #1174）。名前付き prepared statement
    /// （[`PreparedStatementStore`]）はこの対象外——Close(Statement) または
    /// 接続終了まで保持される。
    fn clear_all(&mut self, sink: &mut dyn RetainedCursorSink) {
        for (_, portal) in self.portals.drain() {
            release_portal(&portal, sink);
        }
    }

    /// 明示トランザクション中の Sync（[`handle_sync`] が `InTransaction` かつ
    /// 世代 `generation` 確定時に呼ぶ）。無名 portal と、Bind 時点の世代が
    /// `generation` と一致しない名前付き portal を破棄し、一致する名前付き
    /// portal だけを Sync 越しに保持する（`survived_sync` を立てる。WIRE-11・
    /// SQL-31・TASK-221・Issue #1174）。無名 portal は保持しない（fail-closed）。
    fn retain_named_for_generation(&mut self, generation: u64, sink: &mut dyn RetainedCursorSink) {
        self.portals.retain(|name, p| {
            let keep = !name.is_empty() && p.bound_txn_generation == Some(generation);
            if keep {
                p.survived_sync = true;
            } else {
                release_portal(p, sink);
            }
            keep
        });
    }

    /// Sync を越えて保持された portal のうち、所属トランザクション（Bind 時世代）
    /// が `current`（現在の `active_generation`）と異なるものを破棄する
    /// （`COMMIT`／`ROLLBACK`／abort／期限切れ後の失効。`handshake::post_auth_loop`
    /// が各メッセージ処理の先頭で呼ぶ）。`survived_sync == false` の portal は対象外。
    fn discard_retained_outside_generation(
        &mut self,
        current: Option<u64>,
        sink: &mut dyn RetainedCursorSink,
    ) {
        self.portals.retain(|_, p| {
            let expired = p.survived_sync && p.bound_txn_generation != current;
            if expired {
                release_portal(p, sink);
            }
            !expired
        });
    }

    /// Tx が終わった（`in_txn` が束縛時の世代と異なる）のに未送信の行を残す `WITH HOLD` 束縛の
    /// `FETCH` portal を、同じ Sync サイクルのものに限り `Expired` へ移して保持行を捨てる
    /// （束縛した個体は [`set_state`] が閉じる）。`in_txn` は `in_transaction_generation`
    /// （失敗状態でも世代を返す）を渡す。`Sync` を越えた portal は
    /// [`Self::discard_retained_outside_generation`] の担当で、`Idle` で束縛した portal は対象外。
    fn expire_unsent_rows_of_ended_txn(
        &mut self,
        in_txn: Option<u64>,
        sink: &mut dyn RetainedCursorSink,
    ) {
        for p in self.portals.values_mut() {
            let ended = matches!(p.bound_txn_generation, Some(g) if Some(g) != in_txn);
            let holds = p.cursor_binding.as_ref().is_some_and(|b| b.hold);
            if !p.survived_sync && ended && holds && holds_unsent_rows(p) {
                set_state(p, PortalState::Expired, sink);
            }
        }
    }

    /// `DEALLOCATE ALL` を記録する。portal は書き換えず、残す。
    fn note_deallocate_all(&mut self) {
        self.deallocate_epoch = self.deallocate_epoch.saturating_add(1);
    }

    /// Close(Statement) が対象 statement から作った portal をまとめて閉じる。
    /// プロトコル文書の記述に従う。PostgreSQL 17 の実装は閉じない（`docs/design/discard-all.md`「PG17 との差」）。
    fn remove_all_for_statement(
        &mut self,
        statement_name: &str,
        sink: &mut dyn RetainedCursorSink,
    ) {
        let epoch = self.deallocate_epoch;
        self.portals.retain(|_, p| {
            // 無名の文は `DEALLOCATE ALL` で消えないため、名前だけで照合する。
            let drop_it = p.source_statement == statement_name
                && (statement_name.is_empty() || p.deallocate_epoch == epoch);
            if drop_it {
                release_portal(p, sink);
            }
            !drop_it
        });
    }

    /// `exclude` 以外の全 portal が `Suspended` 状態で保持している未送出
    /// `DataRow` フレームの合計バイト数を求める（`Ready`／`Done`／`Failed`
    /// の portal は 0 として扱う）。名前付き portal は最大
    /// [`MAX_PORTALS_PER_SESSION`] 個まで同時に中断されうるため、
    /// [`crate::limits::MAX_SUSPENDED_PORTAL_BYTES_PER_SESSION`]
    /// をセッション全体（接続全体）で守るには 1 portal 単体の保持量ではなく
    /// この合計値に対して上限を適用する必要がある（portal 単体判定のままだと最大 64 個の portal を
    /// 上限直下まで中断させ、接続全体では上限の約 64 倍相当を保持できてしまう）。
    /// `exclude` は呼び出し元（今まさに実行結果をエンコードしている portal）
    /// を除くためで、その portal 自身の新規分は呼び出し元が別途加算する。
    fn total_suspended_bytes_excluding(&self, exclude: &str) -> usize {
        self.portals
            .iter()
            .filter(|(name, _)| name.as_str() != exclude)
            .map(|(_, portal)| match &portal.state {
                PortalState::Suspended(rows) => rows
                    .frames
                    .iter()
                    .map(|(_, len)| *len)
                    .fold(rows.columns_bytes, |acc, len| acc.saturating_add(len)),
                PortalState::Ready
                | PortalState::Done { .. }
                | PortalState::Failed
                | PortalState::Expired => 0,
            })
            .fold(0usize, |acc, n| acc.saturating_add(n))
    }
}

/// Tx 未開始の区間から、割り込んだ簡易クエリ 1 通へ引き継ぐ内容（Issue #4540）。
pub(crate) struct CarriedSection {
    /// `ROLLBACK` で戻すセッションの写し。
    pub(crate) session_snapshot: SessionState,
    /// 取り消せない効果があるか。真なら `ROLLBACK` を `25P01` で拒否する。
    pub(crate) autocommitted_effect: bool,
}

/// Idle 中の Sync 区間の状態（Issue #4321・WIRE-11）。区間の最初の Execute で作り、Sync・昇格・
/// 区間内の `COMMIT`／`ROLLBACK`（区間 Tx が未開始でも。Issue #4540）・`DISCARD ALL`・失敗の巻き戻しで
/// 破棄する。
pub(crate) struct SyncSection {
    /// 区間の最初の Execute 時点の `SessionState`。失敗時に設定を戻す先と、Tx を開始していない区間の
    /// `ROLLBACK` の戻り先。
    start: SessionState,
    /// 区間 Tx（暗黙 Tx）の開始直前の `SessionState`。`Some` は開始済みを表し、Tx が無ければ報告なしに
    /// 失われたとみなす（生存印）。
    tx_start: Option<SessionState>,
    /// 区間 Tx に載せずに実行した文が `ROLLBACK` で取り消せない効果を持ちうるか。真なら Tx の外の
    /// `ROLLBACK` を `25P01` で拒否する（破棄できたように見せない）。
    autocommitted_effect: bool,
}

impl SyncSection {
    /// 失敗した区間のセッションを戻す。区間 Tx があれば開始直前の全体へ戻したうえで、設定だけを
    /// 区間の開始時点へ戻す（Tx の開始前に自動コミットされた DDL・一時表は残る。Issue #4554）。
    fn restore_after_failure(self, session: &mut SessionState) {
        if let Some(tx_start) = self.tx_start {
            *session = tx_start;
        }
        session.restore_settings_from(&self.start);
    }
}

/// 接続単位の拡張クエリプロトコル状態（`handshake` の接続ループが
/// `SessionState` と並べて所有し、接続終了で破棄——接続間・テナント間で
/// 共有しない）。
pub(crate) struct ExtendedQueryState {
    pub(crate) statements: PreparedStatementStore,
    portals: PortalStore,
    /// エラー後の同期回復モード（モジュールドキュメント参照）。`true` の間、
    /// `handshake::post_auth_loop` は Sync（'S'）・Terminate（'X'）以外の
    /// メッセージを読み捨てる。
    pub(crate) ignore_till_sync: bool,
    /// `ignore_till_sync` を立てたエラーが内部エラー（`XX000`）だったか。真なら
    /// `handshake::post_auth_loop` は明示 Tx を `ROLLBACK TO` で復帰できない `Failed` へ倒し
    /// writer を即時解放する（エラー契約。Issue #1947）。Sync で `false` へ戻す。
    pub(crate) ignore_till_sync_internal: bool,
    /// 同期回復中に読み捨てた COPY 系メッセージ（'d'/'c'/'f'）のバイト数・件数
    /// （Issue #1761）。`handshake::post_auth_loop` が加算し、Sync で 0 へ戻す。
    pub(crate) ignored_copy_bytes: usize,
    pub(crate) ignored_copy_messages: usize,
    /// Idle 中の Sync 区間（無ければ `None`）。
    pub(crate) section: Option<SyncSection>,
    /// 現在の Sync サイクルで Execute を受け付けたか。区間の寿命（`COMMIT` 等で消える）とは独立に Sync まで保持する。
    executed_in_cycle: bool,
}

impl ExtendedQueryState {
    /// 既定上限での構築（本番経路は `with_*` を使うためテスト専用）。
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_session_limits(crate::limits::SessionLimits::default())
    }

    /// 起動時 CLI で解決済みの接続単位上限（Issue #2454）を適用して構築する。
    /// `handshake::run_authenticated_session` が接続ごとに 1 回だけ呼ぶ。
    pub(crate) fn with_session_limits(limits: crate::limits::SessionLimits) -> Self {
        ExtendedQueryState {
            statements: PreparedStatementStore::with_max_named(limits.max_prepared_statements),
            portals: PortalStore::new(),
            ignore_till_sync: false,
            ignore_till_sync_internal: false,
            ignored_copy_bytes: 0,
            ignored_copy_messages: 0,
            section: None,
            executed_in_cycle: false,
        }
    }

    /// 区間を破棄し、区間 Tx の残骸を abort して、設定を区間の開始時点へ戻す
    /// （[`SyncSection::restore_after_failure`]）。失敗（`ignore_till_sync`）・簡易クエリの割り込み・
    /// 生存印の違反で呼ぶ。失敗した場合以外では呼ばない。冪等。
    pub(crate) fn rollback_section(
        &mut self,
        session: &mut SessionState,
        txn: &mut engine::sql::transaction::SessionTransaction<'_>,
    ) {
        if let Some(section) = self.section.take() {
            if section.tx_start.is_some() {
                txn.abort_implicit();
            }
            section.restore_after_failure(session);
        }
    }

    /// Sync の前に届いた簡易クエリのために区間を手放す（Issue #4540）。Tx 未開始の区間の写しと効果の記録を
    /// 返し、直後の簡易クエリの `ROLLBACK` が拡張クエリと同じ判定をできるようにする。区間は残さない。
    pub(crate) fn hand_over_section_to_simple_query(&mut self) -> Option<CarriedSection> {
        self.section
            .take()
            .filter(|s| s.tx_start.is_none())
            .map(|s| CarriedSection {
                session_snapshot: s.start,
                autocommitted_effect: s.autocommitted_effect,
            })
    }

    /// 区間内の文が成功した直後の区間の更新（[`SyncSection`] の寿命表）。
    fn finish_section_statement(
        &mut self,
        session: &mut SessionState,
        txn: &engine::sql::transaction::SessionTransaction<'_>,
        parsed: &ParsedSql,
    ) -> Result<(), engine::sql::allowlist::SqlSurfaceError> {
        // `DISCARD ALL` は PG17 と同じく即時に確定するため区間を終える。以後の Execute は初期化後の状態を
        // 写した新しい区間を作り、失敗しても前のロール・設定へ戻さない（Issue #3545・#4575）。
        if matches!(parsed.peel_session_route(), ParsedSql::DiscardAll) {
            self.section = None;
            return Ok(());
        }
        let Some(section) = self.section.as_mut() else {
            return Ok(());
        };
        use engine::sql::transaction::{TransactionStatus, TxnControl};
        if txn.status() == TransactionStatus::InTransaction && !txn.is_implicit_active() {
            self.section = None;
            return Ok(());
        }
        let ends_with = match parsed.peel_session_route() {
            ParsedSql::Transaction(engine::sql::transaction::ValidatedTxnControl {
                control: control @ (TxnControl::Commit | TxnControl::Rollback),
                ..
            }) => Some(*control),
            _ => None,
        };
        if section.tx_start.is_none() {
            // Tx を開始していない区間の `COMMIT`／`ROLLBACK`。区間を終え、`ROLLBACK` はセッションを
            // 区間の写しへ戻す（永続側の効果が無いことは実行前に確かめている）。
            if let Some(control) = ends_with {
                if let Some(section) = self.section.take() {
                    if control == TxnControl::Rollback {
                        *session = section.start;
                    }
                }
            }
        } else if !txn.is_sync_section_active() {
            if ends_with.is_some() {
                self.section = None;
                return Ok(());
            }
            return Err(engine::sql::allowlist::SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            });
        }
        Ok(())
    }

    /// 生存印の検査。区間 Tx を開始済みなのに暗黙 Tx が無ければ（期限切れなど報告なしの abort）、
    /// 区間を巻き戻したうえで ErrorResponse を返すべき内容（期限切れは `54000`、他は `XX000`）を返す。
    /// 区間が健全、または未開始なら `None`。
    fn check_section_alive(
        &mut self,
        session: &mut SessionState,
        txn: &mut engine::sql::transaction::SessionTransaction<'_>,
    ) -> Option<HandlerError> {
        let lost = self
            .section
            .as_ref()
            .is_some_and(|s| s.tx_start.is_some() && !txn.is_sync_section_active());
        if !lost {
            return None;
        }
        let expired = txn.take_implicit_expired();
        self.rollback_section(session, txn);
        Some(if expired {
            HandlerError::Sql(engine::sql::transaction::transaction_limit_exceeded_error())
        } else {
            internal_error("implicit transaction section was lost")
        })
    }

    /// 要求の受信直後の生存印の検査（`handshake::post_auth_loop` が `release_if_expired` の直後に呼ぶ）。
    /// 失われていれば区間を巻き戻し、要求の種類で応答を分ける。
    ///
    /// - `'X'`: 巻き戻しのみ行い、ErrorResponse は送らず通常の終了へ進む（`false`）。
    /// - `'Q'`: ErrorResponse だけを送り、`true` を返す。呼び出し側は本文を読み捨てて
    ///   `ReadyForQuery` を返す（同期回復へは入らない。入ると Sync が来ずクライアントが待ち続ける）。
    /// - それ以外: ErrorResponse を送り同期回復（`ignore_till_sync`）へ入る（`false`）。
    pub(crate) fn report_lost_section<S: WireStream>(
        &mut self,
        stream: &mut S,
        session: &mut SessionState,
        txn: &mut engine::sql::transaction::SessionTransaction<'_>,
        type_byte: u8,
    ) -> io::Result<bool> {
        if self.ignore_till_sync {
            return Ok(false);
        }
        let Some(err) = self.check_section_alive(session, txn) else {
            return Ok(false);
        };
        match type_byte {
            b'X' => Ok(false),
            b'Q' => {
                let body = build_error_response_body(&err).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "failed to encode ErrorResponse")
                })?;
                stream.write_all(&body)?;
                Ok(true)
            }
            _ => respond_error_and_await_sync(stream, &err, self).map(|()| false),
        }
    }

    /// 簡易クエリ（`'Q'`）処理の直前に呼ぶ。PostgreSQL は simple Query の実行を無名 statement／無名 portal への
    /// 暗黙の Parse／Bind／Execute と同一視し、その処理時に無名 statement・無名 portal を破棄する。
    /// これを怠ると、拡張クエリプロトコルで確立した無名 portal を挟んで simple Query を発行した直後に
    /// `Execute("")` を送るクライアントが、本来 `34000`（`HandlerError::UnknownPortal`）になるべき再実行を、
    /// simple Query 実行前の古い portal スナップショットに対して再開・再実行してしまう（commit 済み書き込みの
    /// 二重実行や既に消費済みの中断行の誤配信につながる）。名前付き statement／portal は PostgreSQL 同様に維持する。
    pub(crate) fn discard_unnamed_for_simple_query(
        &mut self,
        mut txn: Option<&mut engine::sql::transaction::SessionTransaction<'_>>,
    ) {
        self.statements.remove("");
        self.portals.remove_anonymous(&mut txn);
    }

    /// `DISCARD ALL` の成功後に接続の準備済み文・portal を初期化する（Issue #3545。`handshake::post_auth_loop` が
    /// 次の要求の処理の前に、[`engine::sql::transaction::SessionTransaction::take_discard_all`] が真のときだけ呼ぶ）。
    ///
    /// 名前付きの準備済み文と全 portal（名前付き・無名）を破棄し、無名の準備済み文は残す。Sync 区間は
    /// 実行の直後に終えている（[`Self::finish_section_statement`]）。
    pub(crate) fn discard_all(
        &mut self,
        txn: &mut engine::sql::transaction::SessionTransaction<'_>,
    ) {
        self.statements.remove_all_named();
        self.portals.clear_all(txn);
    }

    /// `DEALLOCATE ALL` の成功後に名前付きの準備済み文を外す（Issue #4575）。無名の文と portal は PG17 と同じく
    /// 残す。残した portal が同じ名前への後の `Close(S)` で閉じないよう、portal 側の世代も進める（`handshake::post_auth_loop` が [`engine::sql::transaction::SessionTransaction::take_deallocate_all`]
    /// が真のときだけ呼ぶ）。
    pub(crate) fn deallocate_all(&mut self) {
        self.statements.remove_all_named();
        self.portals.note_deallocate_all();
    }

    /// Sync を越えて保持した名前付き portal のうち、所属トランザクションが
    /// 終了したものを破棄する（`handshake::post_auth_loop` がループ先頭で
    /// `release_if_expired`／`fail` の直後に呼ぶ。Bind・Describe・Execute・
    /// 中断保持バイト集計のすべてに先行させるための単一入口）。
    pub(crate) fn purge_expired_portals(
        &mut self,
        txn: &mut engine::sql::transaction::SessionTransaction<'_>,
    ) {
        let generation = txn.active_generation();
        self.portals
            .discard_retained_outside_generation(generation, txn);
        self.portals
            .expire_unsent_rows_of_ended_txn(txn.in_transaction_generation(), txn);
    }
}

/// Parse／Describe／Bind／Execute／Close 共通の分類済みエラー。
enum HandlerError {
    Body(BodyError),
    Frame(FrameError),
    Sql(engine::sql::allowlist::SqlSurfaceError),
    Store(StoreError),
    PortalStore(PortalStoreError),
    /// Parse の宣言型件数が [`MAX_PARAMS`] を超える（`54000`。WIRE-12）。
    TooManyParams,
    /// Parse の宣言型件数が SQL 中のプレースホルダ数を超える（`08P01`。
    /// PostgreSQL は受理するが、本実装は fail-closed に拒否する逸脱）。
    DeclaredParamTypesExceedPlaceholders,
    /// Parse が本 DB の持たない型の OID を宣言した（`0A000`。WIRE-24 (1)・Issue #2438）。
    /// `index` は 1 始まりの `$n` 番号で、OID の値・表名・テナントは含めない。
    UnsupportedParamType {
        index: usize,
    },
    /// Bind のパラメータ format code が 0・1 以外（`08P01`）。
    InvalidParamFormatCode,
    /// 対象が未定義のステートメント名。
    UnknownStatement,
    /// 対象が未定義の portal 名。
    UnknownPortal,
    /// Bind のパラメータ数が対象ステートメントの要求数（`$n` なしは 0、
    /// `Parameterized` は最大の `$n` 番号）と一致しない。
    ParamCountMismatch,
    /// パラメータ format code の個数が 0・1・対象数のいずれでもない
    /// （結果 format code の同種エラーは [`HandlerError::BinaryFormat`] 経由）。
    FormatCodeCountMismatch,
    /// パラメータ format code が binary（1）だが、対象スロットがバイナリ非対応
    /// （text 系以外。WIRE-12・WIRE-14。結果側は [`HandlerError::BinaryFormat`]）。
    BinaryFormatUnsupported,
    /// バイナリ形式のパラメータ値の長さが型の受信形式と合わない（`08P01`。
    /// Issue #1345。`index` は 1 始まりの `$n` 番号で、値は含めない）。
    InvalidBinaryParam {
        index: usize,
    },
    /// バイナリ形式の TIME／TIMESTAMPTZ 値が許容範囲の外（`22008`。Issue #1571・#1577。
    /// `index` は 1 始まりの `$n` 番号、`label` は型ラベルで、値は含めない）。
    BinaryParamOutOfRange {
        index: usize,
        label: &'static str,
    },
    /// バイナリ形式の numeric 値の外部表現が不正（`22P03`。WIRE-26・Issue #2443）。
    InvalidBinaryRepresentation {
        index: usize,
    },
    /// バイナリ形式の numeric 値が engine の絶対上限を超える（`22003`。Issue #2443）。
    BinaryParamNumericOutOfRange {
        index: usize,
    },
    /// 結果 format code の解決・事前検査で生じたエラー（WIRE-14。
    /// `result_encoder::BinaryFormatError` をそのまま分類し直したもの）。
    BinaryFormat(result_encoder::BinaryFormatError),
    /// Execute の実行結果列が Bind 時点で確定した結果列と一致しない
    /// （「cached plan must not change result type」相当の fail-closed ガード）。
    ResultTypeChanged,
    /// 中断保持する未送出行の合計バイト数が上限を超える。
    SuspendedBytesExceeded,
    /// 応答バイト列の組み立て（エンコード）・送出中の内部エラー（`XX000`
    /// 相当）。ストリーム I/O 失敗もここへ写像する（呼び出し元がこの後の
    /// 応答送出も試みるが、壊れたストリームへの追加の書き込み失敗は
    /// `post_auth_loop` まで伝播し、最終的に接続が閉じられるだけで無害）。
    Internal(String),
    /// 書き込み系文（`INSERT`/`UPDATE`/`DELETE`/`TRUNCATE` 等）の commit が
    /// 既に成功した後で発生したエラー（結果列整合検査・`DataRow` エンコード・
    /// 中断バイト上限判定・応答フレーム送出のいずれか）。分類・メッセージは内側の `HandlerError` をそのまま
    /// 使うが、応答には ERR-5・`RECOVER-5` (3) の `state=may_be_committed`
    /// detail（[`crate::error_response::MAY_BE_COMMITTED_DETAIL`]）を追加し、
    /// クライアントに「このエラー応答は書き込みの失敗を意味しない」ことを
    /// 伝える（`respond_error_and_await_sync`／`respond_error_and_close` 参照）。
    PostCommit(Box<HandlerError>),
    /// 直前の Execute 試行が失敗し `PortalState::Failed`（終端状態）へ倒れた portal への再 Execute
    /// （実行を試みたが失敗した portal は Sync を越えても `Ready` へは戻らず、再実行するには新しい Bind で
    /// portal を作り直す必要がある。PostgreSQL の「エラー後はトランザクションを中断し、次の有効な操作まで
    /// 拒否する」契約に相当する portal 単位版）。
    PortalFailed,
}

impl HandlerError {
    fn error_class(&self) -> ErrorClass {
        match self {
            HandlerError::Body(_) => ErrorClass::ProtocolViolation,
            HandlerError::Frame(e) => e.error_class().unwrap_or(ErrorClass::ProtocolViolation),
            HandlerError::Sql(e) => e.error_class(),
            HandlerError::Store(StoreError::DuplicateName) => ErrorClass::ProtocolViolation,
            HandlerError::Store(_) => ErrorClass::PayloadTooLarge,
            HandlerError::PortalStore(PortalStoreError::DuplicateName) => {
                ErrorClass::ProtocolViolation
            }
            HandlerError::PortalStore(_) => ErrorClass::PayloadTooLarge,
            HandlerError::TooManyParams => ErrorClass::PayloadTooLarge,
            HandlerError::DeclaredParamTypesExceedPlaceholders => ErrorClass::ProtocolViolation,
            HandlerError::UnsupportedParamType { .. } => ErrorClass::FeatureNotSupported,
            HandlerError::InvalidParamFormatCode => ErrorClass::ProtocolViolation,
            HandlerError::UnknownStatement => ErrorClass::ProtocolViolation,
            HandlerError::UnknownPortal => ErrorClass::ProtocolViolation,
            HandlerError::ParamCountMismatch => ErrorClass::ProtocolViolation,
            HandlerError::FormatCodeCountMismatch => ErrorClass::ProtocolViolation,
            HandlerError::BinaryFormatUnsupported => ErrorClass::FeatureNotSupported,
            HandlerError::InvalidBinaryParam { .. } => ErrorClass::ProtocolViolation,
            HandlerError::BinaryParamOutOfRange { .. } => ErrorClass::DatetimeFieldOverflow,
            HandlerError::InvalidBinaryRepresentation { .. } => {
                ErrorClass::InvalidBinaryRepresentation
            }
            HandlerError::BinaryParamNumericOutOfRange { .. } => ErrorClass::NumericOutOfRange,
            HandlerError::BinaryFormat(e) => e.error_class(),
            HandlerError::ResultTypeChanged => ErrorClass::FeatureNotSupported,
            HandlerError::SuspendedBytesExceeded => ErrorClass::PayloadTooLarge,
            HandlerError::Internal(_) => ErrorClass::InternalError,
            HandlerError::PostCommit(inner) => inner.error_class(),
            // 未定義 statement／portal 参照と同種の「portal をこの状態で
            // 使うことはできない」というプロトコル使用エラー
            // （`UnknownPortal` と同じ分類を再利用し、新規 SQLSTATE は
            // 追加しない）。
            HandlerError::PortalFailed => ErrorClass::ProtocolViolation,
        }
    }

    fn message(&self) -> String {
        match self {
            HandlerError::Body(e) => e.message().to_string(),
            HandlerError::Frame(e) => e.client_message().to_string(),
            HandlerError::Sql(e) => e.client_message(),
            HandlerError::Store(StoreError::NameTooLong) => {
                "statement name exceeds the maximum length".to_string()
            }
            HandlerError::Store(StoreError::DuplicateName) => {
                "a prepared statement with this name already exists".to_string()
            }
            HandlerError::Store(StoreError::TooManyStatements) => {
                "too many prepared statements on this connection".to_string()
            }
            HandlerError::Store(StoreError::TotalBytesExceeded) => {
                "total prepared statement text exceeds the per-connection limit".to_string()
            }
            HandlerError::PortalStore(PortalStoreError::NameTooLong) => {
                "portal name exceeds the maximum length".to_string()
            }
            HandlerError::PortalStore(PortalStoreError::DuplicateName) => {
                "a portal with this name already exists".to_string()
            }
            HandlerError::PortalStore(PortalStoreError::TooManyPortals) => {
                "too many portals on this connection".to_string()
            }
            HandlerError::PortalStore(PortalStoreError::BoundBytesExceeded) => {
                "bound parameter values exceed the per-connection limit".to_string()
            }
            HandlerError::TooManyParams => {
                "too many parameter types declared in Parse".to_string()
            }
            HandlerError::DeclaredParamTypesExceedPlaceholders => {
                "Parse declares more parameter types than the statement has placeholders"
                    .to_string()
            }
            HandlerError::UnsupportedParamType { index } => {
                format!("parameter ${index} declares a type OID that is not supported")
            }
            HandlerError::InvalidParamFormatCode => {
                "parameter format code must be 0 (text) or 1 (binary)".to_string()
            }
            HandlerError::UnknownStatement => "no such prepared statement".to_string(),
            HandlerError::UnknownPortal => "no such portal".to_string(),
            HandlerError::ParamCountMismatch => {
                "bind message supplies a wrong number of parameters".to_string()
            }
            HandlerError::FormatCodeCountMismatch => {
                "format code count does not match the parameter or result count".to_string()
            }
            HandlerError::BinaryFormatUnsupported => {
                "binary parameter format is not supported for this parameter".to_string()
            }
            HandlerError::InvalidBinaryParam { index } => {
                format!("incorrect binary data format in bind parameter ${index}")
            }
            HandlerError::BinaryParamOutOfRange { index, label } => {
                format!("{label} out of range in bind parameter ${index}")
            }
            HandlerError::InvalidBinaryRepresentation { index } => {
                format!("invalid external \"numeric\" value in bind parameter ${index}")
            }
            HandlerError::BinaryParamNumericOutOfRange { index } => {
                format!("numeric field overflow in bind parameter ${index}")
            }
            HandlerError::BinaryFormat(result_encoder::BinaryFormatError::FormatCountMismatch) => {
                "format code count does not match the parameter or result count".to_string()
            }
            HandlerError::BinaryFormat(result_encoder::BinaryFormatError::InvalidFormatCode) => {
                "format code must be 0 (text) or 1 (binary)".to_string()
            }
            // 列番号のみを含め、テーブル名・値そのものは含めない
            // （`.claude/rules/security.md`。他テナントの存在情報を漏らさない）。
            HandlerError::BinaryFormat(result_encoder::BinaryFormatError::UnsupportedType {
                column_index,
            }) => {
                format!("column {column_index} does not support binary format")
            }
            HandlerError::ResultTypeChanged => {
                "cached plan must not change result type".to_string()
            }
            HandlerError::SuspendedBytesExceeded => {
                "suspended portal row buffer exceeds the per-connection limit".to_string()
            }
            HandlerError::Internal(detail) => detail.clone(),
            HandlerError::PostCommit(inner) => inner.message(),
            HandlerError::PortalFailed => {
                "portal is in a failed state after a prior execution error; re-bind before executing again"
                    .to_string()
            }
        }
    }
}

impl From<BodyError> for HandlerError {
    fn from(e: BodyError) -> Self {
        HandlerError::Body(e)
    }
}

fn internal_error(detail: &str) -> HandlerError {
    HandlerError::Internal(detail.to_string())
}

fn io_to_handler(e: io::Error) -> HandlerError {
    internal_error(&format!("stream I/O error: {e}"))
}

/// `err` から `ErrorResponse`（'E'）フレームを組み立てる。`err` が
/// [`HandlerError::PostCommit`] を再帰的に含む場合、ERR-5・`RECOVER-5` (3)
/// の `state=may_be_committed` detail を付ける（[`error_response::
/// encode_with_detail`]・既存の panic 緊急応答経路が使う定数・関数をそのまま
/// 再利用し、新規 SQLSTATE を追加しない）。それ以外は通常応答
/// （`result_encoder::encode_error_response`。本モジュールの既存経路）。
fn build_error_response_body(err: &HandlerError) -> Result<Vec<u8>, result_encoder::EncodeError> {
    if let HandlerError::PostCommit(inner) = err {
        return error_response::encode_with_detail(
            inner.error_class(),
            &inner.message(),
            error_response::MAY_BE_COMMITTED_DETAIL,
        );
    }
    // `RAISE EXCEPTION`（Issue #2227・SQL-70）は利用者指定の SQLSTATE と D/H/W を付ける。
    if let HandlerError::Sql(e) = err {
        if e.raised().is_some() {
            return error_response::encode_sql_error(e);
        }
    }
    result_encoder::encode_error_response(err.error_class().wire_code(), &err.message())
}

/// ErrorResponse を送出し、フレーム自体が壊れており同期を回復できない
/// （モジュールドキュメント「エラー後の同期回復」節）場合に、有界
/// lingering close で接続を終える。
///
/// 応答を書く前に `txn` を破棄する。
fn respond_error_and_close<S: WireStream>(
    stream: &mut S,
    txn: Option<&mut engine::sql::transaction::SessionTransaction<'_>>,
    err: &HandlerError,
) -> io::Result<()> {
    if let Some(txn) = txn {
        txn.fail_unrecoverable();
    }
    engine::log_stderr!(
        "wire-server: extended query rejecting message ({})",
        err.error_class().wire_code()
    );
    let body = build_error_response_body(err).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "failed to encode ErrorResponse")
    })?;
    stream.write_all(&body)?;
    stream.flush()?;
    crate::protocol_dispatch::drain_and_close(
        stream,
        crate::protocol_dispatch::LINGER_DRAIN_TIMEOUT,
        crate::protocol_dispatch::LINGER_DRAIN_MAX_BYTES,
    );
    Ok(())
}

/// ErrorResponse を送出したうえで [`ExtendedQueryState::ignore_till_sync`] を
/// 立てる（モジュールドキュメント「エラー後の同期回復」節）。接続は維持する。
///
/// 拡張クエリプロトコルのエラー応答（Parse・Bind・Describe・Execute・Close 等）は
/// 本関数を通る（COPY の失敗だけは `copy.rs` が ErrorResponse を書き済みのため
/// `run_copy_portal` が旗だけを立てる。Issue #1761）。`handshake::post_auth_loop` は各メッセージの処理後（と次の
/// メッセージの受信直後）に `ignore_till_sync` を見て、明示トランザクションが
/// `Active` なら `Failed` へ遷移させる（SQL-31・TASK-221）。
/// 各ハンドラは `SessionTransaction` を受け取らないため、この旗が唯一の受け渡し
/// 経路になる。エラー応答を本関数・`run_copy_portal` 以外の方法で返す経路を追加してはならない
/// （切断する経路は `respond_error_and_close`。切断で `SessionTransaction` が
/// drop され、書き込みトランザクションは abort される）。
fn respond_error_and_await_sync<S: WireStream>(
    stream: &mut S,
    err: &HandlerError,
    state: &mut ExtendedQueryState,
) -> io::Result<()> {
    engine::log_stderr!(
        "wire-server: extended query error, awaiting Sync ({})",
        err.error_class().wire_code()
    );
    let body = build_error_response_body(err).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "failed to encode ErrorResponse")
    })?;
    stream.write_all(&body)?;
    stream.flush()?;
    state.ignore_till_sync = true;
    if err.error_class() == ErrorClass::InternalError {
        state.ignore_till_sync_internal = true;
    }
    Ok(())
}

fn io_error_from_frame(e: FrameError) -> io::Error {
    match e {
        FrameError::Io(io_err) => io_err,
        other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Parse（'P'）
// ---------------------------------------------------------------------------

/// Parse（'P'）を処理する（`engine` が接続済みの場合のみ呼ばれる。`handshake::
/// post_auth_loop` 参照）。SQL は簡易クエリと同一の許可リスト
/// （[`EngineCore::parse_sql`]）で検証してから保持する（検証失敗なら保持しない）。
pub(crate) fn handle_parse<S: WireStream>(
    stream: &mut S,
    engine: &EngineCore,
    ctx: &engine::policy::PolicyContext,
    session: &mut SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'_>,
    state: &mut ExtendedQueryState,
) -> io::Result<LoopSignal> {
    let body = match framing::read_length_prefixed_body(
        stream,
        MIN_PARSE_BODY_LEN,
        framing::MAX_MESSAGE_LEN,
    ) {
        Ok(b) => b,
        Err(FrameError::Truncated) => return Ok(LoopSignal::Closed),
        Err(e @ FrameError::Io(_)) => return Err(io_error_from_frame(e)),
        Err(e) => {
            respond_error_and_close(stream, Some(txn), &HandlerError::Frame(e))?;
            return Ok(LoopSignal::Closed);
        }
    };

    // SQL-66・#4351: 関数解決の前に UDF レジストリを Tx 対応で反映する。フレームを読み切った後に
    // 行うので、失敗しても同期回復（Sync まで読み捨て）へ安全に入れる。
    if let Err(e) = engine.refresh_session_udfs_in_txn(ctx, session, txn) {
        respond_error_and_await_sync(stream, &HandlerError::Sql(e), state)?;
        return Ok(LoopSignal::Continue);
    }

    match handle_parse_body(engine, &*session, txn, &mut state.statements, &body) {
        Ok(()) => {
            stream.write_all(&result_encoder::encode_parse_complete())?;
            stream.flush()?;
            Ok(LoopSignal::Continue)
        }
        Err(err) => {
            respond_error_and_await_sync(stream, &err, state)?;
            Ok(LoopSignal::Continue)
        }
    }
}

/// 準備済みの `$n` なし文を、Describe でセッション対応の経路（一時カタログに照らした検証）に
/// 通す必要があるか（TABLE-44・Issue #1684）。一時表を持つセッション、または一時表の経路で
/// 準備した文が対象。カーソル文は列メタデータをトランザクションのカーソル集合から引くため
/// 対象にしない。
fn needs_session_revalidation(session: &SessionState, parsed: &ParsedSql) -> bool {
    !matches!(parsed.peel_session_route(), ParsedSql::Cursor(_))
        && (session.has_temp_tables()
            // TABLE-27・Issue #1715: `public` が見えない `search_path` では、Parse 時の解決結果を
            // そのまま使わず、現在の path に照らして検証し直す。
            || session.search_path_hides_public()
            // SQL-40・Issue #1967: 現在ロールが束縛済みのセッションは、Parse 後の `REVOKE` を反映するため
            // 検証済みの文を使い回さず、現在の権限で検査し直す。
            || session.object_privileges_enforced()
            || matches!(parsed, ParsedSql::SessionRouted(_)))
}

fn handle_parse_body(
    engine: &EngineCore,
    session: &SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'_>,
    store: &mut PreparedStatementStore,
    body: &[u8],
) -> Result<(), HandlerError> {
    // フレーム本体の構造検証（`08P01`）だけを先に行う。
    let msg = parse_parse_body(body)?;
    // 明示トランザクションが `Failed` の間は、`ROLLBACK`・`ROLLBACK TO`（Issue #1947）と空文字列以外を、
    // パラメータ型 OID 指定の未対応（`0A000`）等の機能検証や parse より前に
    // `25P02` で拒否する（SQL-31・TASK-221。簡易クエリの
    // `EngineCore::execute_sql_in_txn` と同じ判定順序）。
    if txn.status() == engine::sql::transaction::TransactionStatus::Failed
        && !engine::sql::lexer::is_effectively_empty(&msg.query)
        && !engine::sql::transaction::is_allowed_while_failed(&msg.query)
    {
        return Err(HandlerError::Sql(txn.take_failed_error()));
    }
    // 宣言型件数の上限検証は OID 列の復号・アロケーションより前に行う。
    if msg.num_param_types > usize::from(MAX_PARAMS) {
        return Err(HandlerError::TooManyParams);
    }

    let statement = if engine::sql::lexer::is_effectively_empty(&msg.query) {
        // 空文（空白・コメントのみを含む。Issue #1346）はプレースホルダ 0 個なので、型宣言が 1 個でもあれば過剰宣言
        // （他の 0 プレースホルダ文と同じ契約・fail-closed）。
        if msg.num_param_types > 0 {
            return Err(HandlerError::DeclaredParamTypesExceedPlaceholders);
        }
        PreparedStatement::Empty
    } else {
        // 宣言 OID は件数上限（`MAX_PARAMS`）検証済みの長さでだけ復号・写像する。
        let declared_oids = decode_declared_oids(&msg.param_oid_bytes);
        // 持たない型の OID は engine の parse より前に `0A000` で拒否する（判定は宣言 OID だけで
        // 決まり、カタログ・テナントに依存しない。Issue #2438）。
        let mut declared_types: Vec<Option<DeclaredParamType>> =
            Vec::with_capacity(declared_oids.len());
        for (i, oid) in declared_oids.iter().enumerate() {
            match declared_param_type_for_oid(*oid) {
                Ok(ty) => declared_types.push(ty),
                Err(UnsupportedOid) => {
                    let index = i.checked_add(1).ok_or_else(|| {
                        HandlerError::Internal("param index overflow".to_string())
                    })?;
                    return Err(HandlerError::UnsupportedParamType { index });
                }
            }
        }
        // Parse 時の定数畳み込み（`AT LOCAL`・ゾーン無し `TIMESTAMPTZ '…'`）も接続の TimeZone で
        // 行い、簡易クエリと挙動を揃える。
        let prepared = {
            let _session_tz_scope =
                engine::datetime::SessionTimeZoneScope::enter(session.time_zone().clone());
            // Issue #3551: DDL を積んだ明示 Tx では、同じ Tx の DDL を含む名前解決（write txn 上のスキーマ）で
            // Parse し、準備済み文に Tx の表・索引の見え方の版を刻む。
            engine
                .parse_sql_prepared_with_declared_in_txn(session, txn, &msg.query, &declared_types)
                .map_err(HandlerError::Sql)?
        };
        match prepared.parsed_if_unparameterized() {
            // `$n` を含まない文は従来どおり Parsed 経路のまま保持する
            // （二重 parse なし・挙動不変）。宣言型があれば過剰宣言。
            Some(parsed) => {
                if msg.num_param_types > 0 {
                    return Err(HandlerError::DeclaredParamTypesExceedPlaceholders);
                }
                PreparedStatement::Parsed {
                    parsed: Box::new(parsed.clone()),
                    prepared: std::sync::Arc::new(prepared),
                }
            }
            None => {
                let slots = build_param_slots(&prepared, &declared_oids)?;
                // 正常時の Describe と同じ判定をここで 1 回だけ掛けて結果を残す（失敗した Tx の Describe は照会できない）。
                // Parse は最新の権限だけを見るが、Describe は明示 Tx の `BEGIN` 時点も見るため、Parse が通っても
                // 失敗しうる。その失敗は Parse のエラーにしない。
                let described_for = (!prepared.returns_rows()
                    && engine
                        .describe_prepared_in_txn(session, txn, &prepared)
                        .is_ok())
                .then(|| session.current_role_id());
                PreparedStatement::Parameterized {
                    prepared: std::sync::Arc::new(prepared),
                    slots,
                    described_for,
                }
            }
        }
    };

    store
        .insert(msg.name, msg.query.len(), statement)
        .map_err(HandlerError::Store)
}

/// `$n` ごとの公告 OID・バイナリ可否を組み立てる（WIRE-12・WIRE-24 ポインタ）。
/// 宣言 OID の値の検証は engine が Bind 時に宣言型として行う（Issue #2436）。ここでは
/// unknown（705）を 0 に正規化したうえで、0 以外はそのまま echo し、0・未宣言は
/// 推論値で補う。バイナリは、推論がバイナリ対応かつ宣言 OID が text 系（0・25・1043）の
/// ときだけ許す（`Declared` スロットは宣言型の受信形式を受理する）。
fn build_param_slots(
    prepared: &PreparedSql,
    declared: &[i32],
) -> Result<Vec<ParamSlot>, HandlerError> {
    let types = prepared.param_types();
    if declared.len() > types.len() {
        return Err(HandlerError::DeclaredParamTypesExceedPlaceholders);
    }
    let mut slots = Vec::with_capacity(types.len());
    for (i, ty) in types.iter().enumerate() {
        {
            let declared_oid = match declared.get(i).copied().unwrap_or(0) {
                UNKNOWN_OID => 0,
                other => other,
            };
            let inferred_oid = match ty {
                PreparedParamType::Text | PreparedParamType::VectorText => {
                    result_encoder::WireType::Text.oid()
                }
                PreparedParamType::Column(meta) => result_encoder::column_wire_type(meta).oid(),
                // 宣言型がスロット型になるのは宣言があるときだけ（`declared_oid != 0`）。
                // 不変条件の破れ（宣言欠落・0）は 0 公告にせず fail-closed で拒否する。
                PreparedParamType::Declared(_) => {
                    if declared_oid == 0 {
                        return Err(internal_error(
                            "declared parameter slot has no declared type oid",
                        ));
                    }
                    declared_oid
                }
            };
            let oid = if declared_oid != 0 {
                declared_oid
            } else {
                inferred_oid
            };
            slots.push(ParamSlot {
                oid,
                binary: binary_param_kind(ty, declared_oid, oid),
            });
        }
    }
    Ok(slots)
}

// ---------------------------------------------------------------------------
// Describe（'D'。statement・portal 両対象）
// ---------------------------------------------------------------------------

enum DescribeResult {
    Statement(Option<Vec<ColumnMeta>>, Vec<i32>),
    /// portal 対象。`Bind` が確定した結果 format code（WIRE-14）を
    /// `RowDescription` の各列の format code フィールドへそのまま反映する
    /// （Execute の `DataRow` と同じ値を参照——Bind 時点で確定した形式を
    /// Execute まで一貫させる契約）。
    Portal(Option<Vec<ColumnMeta>>, Vec<result_encoder::FormatCode>),
}

/// Describe（'D'）を処理する（`engine` が接続済みの場合のみ呼ばれる）。
/// statement 対象は `ParameterDescription`（`$n` の公告 OID。WIRE-12。
/// `$n` なしは 0 件）と `RowDescription`（結果列なしは `NoData`）を返す。portal 対象は
/// `ParameterDescription` を返さず `RowDescription`／`NoData` のみ返す
/// （PostgreSQL の規約）。
pub(crate) fn handle_describe<S: WireStream>(
    stream: &mut S,
    engine: &EngineCore,
    ctx: &engine::policy::PolicyContext,
    session: &SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'_>,
    state: &mut ExtendedQueryState,
) -> io::Result<LoopSignal> {
    let body = match framing::read_length_prefixed_body(
        stream,
        MIN_DESCRIBE_BODY_LEN,
        framing::MAX_MESSAGE_LEN,
    ) {
        Ok(b) => b,
        Err(FrameError::Truncated) => return Ok(LoopSignal::Closed),
        Err(e @ FrameError::Io(_)) => return Err(io_error_from_frame(e)),
        Err(e) => {
            respond_error_and_close(stream, Some(txn), &HandlerError::Frame(e))?;
            return Ok(LoopSignal::Closed);
        }
    };

    match handle_describe_body(engine, ctx, session, txn, state, &body) {
        Ok(DescribeResult::Statement(columns, param_oids)) => {
            write_describe_response(stream, &param_oids, columns)?;
            Ok(LoopSignal::Continue)
        }
        Ok(DescribeResult::Portal(columns, formats)) => {
            write_describe_response_portal(stream, columns, &formats)?;
            Ok(LoopSignal::Continue)
        }
        Err(err) => {
            respond_error_and_await_sync(stream, &err, state)?;
            Ok(LoopSignal::Continue)
        }
    }
}

fn write_describe_response<S: WireStream>(
    stream: &mut S,
    param_oids: &[i32],
    columns: Option<Vec<ColumnMeta>>,
) -> io::Result<()> {
    stream.write_all(
        &result_encoder::encode_parameter_description(param_oids).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "failed to encode ParameterDescription",
            )
        })?,
    )?;
    match columns {
        Some(columns) => {
            let row_description =
                result_encoder::encode_row_description(&columns).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "failed to encode RowDescription",
                    )
                })?;
            stream.write_all(&row_description)?;
        }
        None => {
            stream.write_all(&result_encoder::encode_no_data())?;
        }
    }
    stream.flush()
}

/// Describe(Portal) 応答（WIRE-14）。portal 対象は `ParameterDescription` を
/// 返さず（[`write_describe_response`] と異なり常に `false` 相当）、
/// `RowDescription` の format code は Bind 時点で確定した `formats`
/// （[`Portal::result_formats`]）をそのまま反映する。
fn write_describe_response_portal<S: WireStream>(
    stream: &mut S,
    columns: Option<Vec<ColumnMeta>>,
    formats: &[result_encoder::FormatCode],
) -> io::Result<()> {
    match columns {
        Some(columns) => {
            let row_description = result_encoder::encode_row_description_with_formats(
                &columns, formats,
            )
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "failed to encode RowDescription",
                )
            })?;
            stream.write_all(&row_description)?;
        }
        None => {
            stream.write_all(&result_encoder::encode_no_data())?;
        }
    }
    stream.flush()
}

/// Describe(Statement) の対象が持ち越した個体への `FETCH` なら、行 5 → 6 の判定を行う（失敗済みの Tx・
/// Tx 登録簿の個体・不在は素通し。不在は後段の列の導出が `34000` にする）。
fn recheck_held_fetch_for_describe(
    engine: &EngineCore,
    ctx: &engine::policy::PolicyContext,
    session: &SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'_>,
    parsed: &ParsedSql,
) -> Result<(), HandlerError> {
    // 失敗済みの Tx は呼び出し元が先に応答を決める（多層防御）。
    if txn.status() == engine::sql::transaction::TransactionStatus::Failed {
        return Ok(());
    }
    if let ParsedSql::Cursor(engine::sql::cursor::CursorStatement::Fetch { name, .. }) =
        parsed.peel_session_route()
    {
        if let Some((id, true)) = txn.cursor_identity(name) {
            engine
                .check_cursor_operation_in_txn(
                    ctx,
                    session,
                    txn,
                    engine::core::cursor_precedence::CursorCheck::DescribeStatement,
                    &engine::core::cursor_precedence::CursorTarget {
                        name,
                        bound: Some(engine::core::cursor_precedence::BoundCursor {
                            id,
                            generation_ok: true,
                        }),
                    },
                )
                .map_err(HandlerError::Sql)?;
        }
    }
    Ok(())
}

/// 失敗済みの Tx の Describe(Statement) を `25P02` で拒否する文か（結果列を持つ文。PostgreSQL 17 と同じ）。
/// 構文形だけで決め、カタログ・カーソル登録簿は引かない
/// （`docs/design/sql-cursor-with-hold.md`「決定（Describe(Statement)）」）。
fn describe_statement_rejected_while_failed(statement: &PreparedStatement) -> bool {
    prepared_arc(statement).is_some_and(|prepared| prepared.returns_rows())
}

/// 失敗済みの Tx の Describe(Portal) を `25P02` で拒否する portal か。結果列を持つ portal が対象で、
/// 結果列の無い portal（`ROLLBACK` など）は `NoData` を返す（PostgreSQL 17 と同じ）。
fn describe_portal_rejected_while_failed(portal: &Portal) -> bool {
    portal.columns.is_some()
}

fn handle_describe_body(
    engine: &EngineCore,
    ctx: &engine::policy::PolicyContext,
    session: &SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'_>,
    state: &ExtendedQueryState,
    body: &[u8],
) -> Result<DescribeResult, HandlerError> {
    let msg = parse_describe_body(body)?;
    match msg.target {
        TargetKind::Statement => {
            let statement = state
                .statements
                .get(&msg.name)
                .ok_or(HandlerError::UnknownStatement)?;
            // 失敗済みの Tx は照会も再検査もせず応答を決める（権限は Parse 時点の判定結果だけを使う。
            // relation の有無は応答に出さず、`54000` の未通知は消費しない）。
            if txn.status() == engine::sql::transaction::TransactionStatus::Failed {
                if describe_statement_rejected_while_failed(statement) {
                    return Err(HandlerError::Sql(
                        engine::sql::allowlist::SqlSurfaceError::InFailedSqlTransaction,
                    ));
                }
                let param_oids = match statement {
                    // 公告 OID は表の列型に由来する。正常時の Describe が拒否される主体には返さない
                    // （SQL-40・RLS-12・WIRE-11 ポインタ。fail-closed）。
                    PreparedStatement::Parameterized {
                        slots,
                        described_for,
                        ..
                    } => {
                        if *described_for != Some(session.current_role_id()) {
                            return Err(HandlerError::Sql(
                                engine::sql::allowlist::SqlSurfaceError::InFailedSqlTransaction,
                            ));
                        }
                        slots.iter().map(|s| s.oid).collect()
                    }
                    PreparedStatement::Empty | PreparedStatement::Parsed { .. } => Vec::new(),
                };
                return Ok(DescribeResult::Statement(None, param_oids));
            }
            // 持ち越した個体への `FETCH` は、列を導く前に行 5 → 6（ロール → D4 の再検査）を掛ける。
            if let PreparedStatement::Parsed { parsed, .. } = statement {
                recheck_held_fetch_for_describe(engine, ctx, session, txn, parsed)?;
            }
            let mut param_oids: Vec<i32> = Vec::new();
            let columns = match statement {
                PreparedStatement::Empty => None,
                // WIRE-12: 値未確定のままダミー束縛済みの結果列を返し、
                // `ParameterDescription` には Parse が確定した公告 OID を返す。
                PreparedStatement::Parameterized {
                    prepared, slots, ..
                } => {
                    param_oids = slots.iter().map(|s| s.oid).collect();
                    engine
                        .describe_prepared_in_txn(session, txn, prepared)
                        .map_err(HandlerError::Sql)?
                }
                // 最新のカタログで判定する文（静的な `EXPLAIN`・`USING PLAN`）は、再解決・権限・列の導出を
                // 1 つの最新スナップショットで行う。
                PreparedStatement::Parsed { prepared, .. }
                    if EngineCore::prepared_reads_latest_catalog(prepared) =>
                {
                    engine
                        .describe_prepared_in_txn(session, txn, prepared)
                        .map_err(HandlerError::Sql)?
                }
                // WIRE-15・TASK-218: `describe_parsed_in_txn` へ切り替え、
                // `ParsedSql::Cursor(CursorStatement::Fetch { .. })` に限り
                // `txn` が保持する開いているカーソルの列メタデータを返す
                // （それ以外の `ParsedSql` は `describe_parsed_in_session` と
                // 完全に同一の判定へ委譲する）。
                // 一時表を持つセッション（または一時表の経路で準備した文）では、一時カタログの
                // 変化を検出するためセッション対応の検証を通す（カーソル文は従来の経路）。
                PreparedStatement::Parsed { parsed, prepared } => {
                    // Issue #3197: Parse 後に変わった `search_path`・カタログで解決し直す。解決が変わっていれば
                    // Parse 時の `parsed` を使わず、再 Parse した文から列を導く。
                    let refreshed = engine
                        .refresh_prepared_in_txn(session, txn, prepared)
                        .map_err(HandlerError::Sql)?;
                    // writer 取得前の明示トランザクションは、Parse 時（最新カタログ）に展開済みの `parsed` を
                    // 使わず、Bind と同じ `BEGIN` 時点のカタログで再検証した文から列を導く（Issue #2403）。
                    // カーソル文は開いているカーソルから列を引く従来の経路のまま。
                    if !std::sync::Arc::ptr_eq(&refreshed, prepared) {
                        engine
                            .describe_prepared_in_txn(session, txn, &refreshed)
                            .map_err(HandlerError::Sql)?
                    } else if needs_session_revalidation(session, parsed)
                        || (EngineCore::txn_reads_begin_snapshot(txn)
                            && !matches!(&**parsed, ParsedSql::Cursor(_)))
                    {
                        engine
                            .describe_prepared_in_txn(session, txn, prepared)
                            .map_err(HandlerError::Sql)?
                    } else {
                        // 解決結果を使い回す分岐（束縛ロールではカーソル文が通る）でも、Bind と同じく時点ごとに
                        // 生存 → USAGE → 表の権限を判定してから、カーソルの列を従来の経路で導く
                        // （Parse の後の取り消しを反映する。上の 2 分岐は `describe_prepared_in_txn` が内部で検査する）。
                        engine
                            .recheck_prepared_privileges_for_describe_in_txn(
                                session, txn, prepared, parsed,
                            )
                            .map_err(HandlerError::Sql)?;
                        engine
                            .describe_parsed_in_txn(session, txn, parsed)
                            .map_err(HandlerError::Sql)?
                    }
                }
            };
            Ok(DescribeResult::Statement(columns, param_oids))
        }
        TargetKind::Portal => {
            let failed = txn.status() == engine::sql::transaction::TransactionStatus::Failed;
            // 失敗済みの Tx では、破棄済みの portal と未登録の名前を区別せず `25P02` にする
            // （Execute と同じ。未通知の `54000` は消費しない）。
            let Some(portal) = state.portals.get(&msg.name) else {
                return Err(if failed {
                    HandlerError::Sql(
                        engine::sql::allowlist::SqlSurfaceError::InFailedSqlTransaction,
                    )
                } else {
                    HandlerError::UnknownPortal
                });
            };
            // `WITH HOLD` の個体へ束縛した `FETCH` portal は、列を返す前に個体の照合と D4 の再検査を行う。
            // 失敗済みの Tx は、照会も閉鎖もせず、結果列を持つ portal を `25P02` で拒否する。
            if failed {
                if describe_portal_rejected_while_failed(portal) {
                    return Err(HandlerError::Sql(
                        engine::sql::allowlist::SqlSurfaceError::InFailedSqlTransaction,
                    ));
                }
            } else {
                if let PortalBody::Parsed(parsed) = &portal.body {
                    engine
                        .check_current_role_for_portal_describe(session, txn, parsed)
                        .map_err(HandlerError::Sql)?;
                    if matches!(
                        parsed.peel_session_route(),
                        ParsedSql::Cursor(engine::sql::cursor::CursorStatement::Fetch { .. })
                    ) {
                        match &portal.cursor_binding {
                            Some(b) if b.hold => {
                                let name = b.cursor_name.clone();
                                let bound = b.bound(txn);
                                engine
                                    .check_cursor_operation_in_txn(
                                        ctx,
                                        session,
                                        txn,
                                        engine::core::cursor_precedence::CursorCheck::DescribePortal,
                                        &engine::core::cursor_precedence::CursorTarget {
                                            name: &name,
                                            bound: Some(bound),
                                        },
                                    )
                                    .map_err(HandlerError::Sql)?;
                            }
                            Some(_) => {}
                            None => {
                                return Err(HandlerError::Sql(
                                    engine::sql::allowlist::SqlSurfaceError::invalid_cursor_name(),
                                ))
                            }
                        }
                    }
                }
            }
            Ok(DescribeResult::Portal(
                portal.columns.clone(),
                portal.result_formats.clone(),
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// Bind（'B'）
// ---------------------------------------------------------------------------

/// Bind のパラメータ format code 列を検証する（PostgreSQL の規約: 件数は
/// 0（すべて既定＝text）・1（すべてこの 1 個の値に従う）・対象数と同数の
/// いずれかでなければならない）。各値は 0（text）・1（binary）のみ許可し、
/// それ以外は `08P01`。binary のスロット別受理可否は呼び出し元が
/// [`ParamSlot`] で判定する（結果 format code は WIRE-14・
/// [`result_encoder::ResultFormats::resolve`]／[`result_encoder::
/// validate_binary_formats`] が別途扱う）。
fn validate_format_codes(codes: &[i16], target_count: usize) -> Result<(), HandlerError> {
    if !codes.is_empty() && codes.len() != 1 && codes.len() != target_count {
        return Err(HandlerError::FormatCodeCountMismatch);
    }
    if codes.iter().any(|&c| c != 0 && c != 1) {
        return Err(HandlerError::InvalidParamFormatCode);
    }
    Ok(())
}

/// Bind（'B'）を処理する（`engine` が接続済みの場合のみ呼ばれる）。対象
/// ステートメントを Describe 相当（`describe_parsed_in_session`）して結果列を
/// 確定し、portal として保持する（Bind 時点のスナップショット。モジュール
/// ドキュメント「portal のライフサイクル」節参照）。
pub(crate) fn handle_bind<S: WireStream>(
    stream: &mut S,
    engine: &EngineCore,
    ctx: &engine::policy::PolicyContext,
    session: &SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'_>,
    state: &mut ExtendedQueryState,
) -> io::Result<LoopSignal> {
    let body = match framing::read_length_prefixed_body(
        stream,
        MIN_BIND_BODY_LEN,
        framing::MAX_MESSAGE_LEN,
    ) {
        Ok(b) => b,
        Err(FrameError::Truncated) => return Ok(LoopSignal::Closed),
        Err(e @ FrameError::Io(_)) => return Err(io_error_from_frame(e)),
        Err(e) => {
            respond_error_and_close(stream, Some(txn), &HandlerError::Frame(e))?;
            return Ok(LoopSignal::Closed);
        }
    };

    match handle_bind_body(engine, ctx, session, txn, state, &body) {
        Ok(()) => {
            stream.write_all(&result_encoder::encode_bind_complete())?;
            stream.flush()?;
            Ok(LoopSignal::Continue)
        }
        Err(err) => {
            respond_error_and_await_sync(stream, &err, state)?;
            Ok(LoopSignal::Continue)
        }
    }
}

fn handle_bind_body(
    engine: &EngineCore,
    ctx: &engine::policy::PolicyContext,
    session: &SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'_>,
    state: &mut ExtendedQueryState,
    body: &[u8],
) -> Result<(), HandlerError> {
    // フレーム本体の構造検証（`08P01`）だけを先に行う。
    let msg = parse_bind_body(body)?;

    // 明示トランザクションが `Failed` の間は、`ROLLBACK`・`ROLLBACK TO` 以外の
    // ステートメント（空文を含む）の Bind を `25P02` で拒否する（`Failed` になる前に Parse 済みの
    // ステートメントを含む。SQL-31・TASK-221）。format code の検証や未登録
    // ステートメントの判定より先に行う（機能・対象の検証が先行すると `Failed` 中でも `25P02` 以外が返る）。
    if txn.status() == engine::sql::transaction::TransactionStatus::Failed {
        let is_exit = match state.statements.get(&msg.statement_name) {
            Some(PreparedStatement::Parsed { parsed, .. }) => matches!(
                &**parsed,
                ParsedSql::Transaction(engine::sql::transaction::ValidatedTxnControl {
                    control: engine::sql::transaction::TxnControl::Rollback
                        | engine::sql::transaction::TxnControl::RollbackToSavepoint,
                    ..
                })
            ),
            _ => false,
        };
        if !is_exit {
            return Err(HandlerError::Sql(txn.take_failed_error()));
        }
    }

    let num_params = msg.param_values.len();
    validate_format_codes(&msg.param_format_codes, num_params)?;

    let statement = state
        .statements
        .get(&msg.statement_name)
        .ok_or(HandlerError::UnknownStatement)?;

    // Bind が送ってきた実パラメータ数は、ステートメントが要求する数
    // （`$n` なしは 0、`Parameterized` は最大の `$n` 番号）と一致しなければ
    // ならない（`08P01`）。
    let required = match statement {
        PreparedStatement::Parameterized { slots, .. } => slots.len(),
        PreparedStatement::Empty | PreparedStatement::Parsed { .. } => 0,
    };
    if num_params != required {
        return Err(HandlerError::ParamCountMismatch);
    }

    // SQL-40・Issue #1967: 文が直接参照する relation の同一性を Bind の前後で取り、portal に保持する
    // （Execute 前に照合する）。Bind が展開するビュー本文と権限の判定対象を同じ定義にそろえる。
    // Issue #3197: Parse 後に変わった `search_path`・カタログで準備済み文を解決し直す。同一性・Bind・portal の
    // 保持が、実行される解決と同じ文（解決が変わっていれば再 Parse した文）を見るよう、ここで 1 度だけ行う。
    // Issue #4302: 自動コミットの Bind は、再解決・同一性・権限の判定・列の導出を 1 つの確定済みスナップショットで
    // 行う（portal には保存せず、この関数の終わりで手放す）。終わりの照合だけは新しい最新を読む。
    let point = engine
        .open_autocommit_read_point(session, txn)
        .map_err(HandlerError::Sql)?;
    let refreshed: Option<std::sync::Arc<PreparedSql>> = match prepared_arc(statement) {
        Some(prepared) => Some(
            engine
                .refresh_prepared_in_txn_at(session, txn, prepared, &point)
                .map_err(HandlerError::Sql)?,
        ),
        None => None,
    };
    let relation_identity = match refreshed.as_deref() {
        Some(prepared) => engine
            .prepared_relation_identity_in_txn_at(session, txn, prepared, &point)
            .map_err(HandlerError::Sql)?,
        None => engine::core::PreparedRelationIdentity::default(),
    };
    let mut bound_bytes = 0usize;
    let (portal_body, columns) = match statement {
        PreparedStatement::Empty => (PortalBody::Empty, None),
        PreparedStatement::Parameterized { slots, .. } => {
            let prepared = refreshed.as_ref().ok_or_else(|| {
                HandlerError::Internal("refreshed prepared statement missing".to_string())
            })?;
            // 値ごとの format を解決する（0 件は全 text・1 件は全値へ適用・
            // n 件は個別。件数の整合は `validate_format_codes` が検証済み）。
            // 第 1 パス: binary 指定でスロットが非対応なら、復号は一切行わず
            // `0A000` で拒否する（長さ不正の `08P01` より先に判定）。
            let code_of = |i: usize| match msg.param_format_codes.as_slice() {
                [] => 0,
                [one] => *one,
                many => many.get(i).copied().unwrap_or(0),
            };
            for (i, slot) in slots.iter().enumerate() {
                if code_of(i) == 1 && slot.binary == BinaryParam::Unsupported {
                    return Err(HandlerError::BinaryFormatUnsupported);
                }
            }
            // 第 2 パス: binary 指定の値を正規テキストへ復号する（長さ不正は
            // `08P01`。エラーに値は含めない）。全値 text なら再アロケーションしない。
            let decoded: Cow<'_, [Option<Vec<u8>>]> = if (0..slots.len()).any(|i| code_of(i) == 1) {
                let mut out = Vec::with_capacity(msg.param_values.len());
                for (i, (value, slot)) in msg.param_values.iter().zip(slots).enumerate() {
                    let v = match value {
                        Some(raw) if code_of(i) == 1 => {
                            Some(binary_param::decode_to_text(slot.binary, raw).map_err(
                                |e| match e {
                                    binary_param::BinaryParamError::InvalidLength => {
                                        HandlerError::InvalidBinaryParam { index: i + 1 }
                                    }
                                    binary_param::BinaryParamError::InvalidRepresentation => {
                                        HandlerError::InvalidBinaryRepresentation { index: i + 1 }
                                    }
                                    binary_param::BinaryParamError::NumericOutOfRange => {
                                        HandlerError::BinaryParamNumericOutOfRange { index: i + 1 }
                                    }
                                    binary_param::BinaryParamError::OutOfRange => {
                                        HandlerError::BinaryParamOutOfRange {
                                            index: i + 1,
                                            label: slot.binary.out_of_range_label(),
                                        }
                                    }
                                },
                            )?)
                        }
                        other => other.clone(),
                    };
                    out.push(v);
                }
                Cow::Owned(out)
            } else {
                Cow::Borrowed(msg.param_values.as_slice())
            };
            // 同一 `$n` の出現ごとに値が複製されるため、受信量ではなく変換後・展開後の
            // 実保持量で portal の保持量上限を判定する。
            bound_bytes = prepared.expanded_bound_bytes(&decoded);
            // 定数式の畳み込み（`TIMESTAMPTZ '…'` のゾーン無し入力・`AT LOCAL`）は再 parse の中で
            // 行われるため、セッション TimeZone をその区間へ張る（Issue #1576）。
            let bound = {
                let _session_tz_scope =
                    engine::datetime::SessionTimeZoneScope::enter(session.time_zone().clone());
                engine
                    .bind_refreshed_in_txn_at(session, txn, prepared, &decoded, &point)
                    .map_err(HandlerError::Sql)?
            };
            let columns = engine
                .describe_parsed_in_txn_at(session, txn, &bound, &point)
                .map_err(HandlerError::Sql)?;
            (PortalBody::Parsed(Box::new(bound)), columns)
        }
        PreparedStatement::Parsed { parsed, prepared } => {
            // Issue #3197: 解決が変わった（再 Parse した）文は、Parse 時の `parsed` を使い回さない。
            let re_resolved = refreshed
                .as_ref()
                .is_some_and(|r| !std::sync::Arc::ptr_eq(r, prepared));
            let prepared = refreshed.as_ref().unwrap_or(prepared);
            // 一時表（TABLE-44・Issue #1684）を持つセッション、または一時表の経路で準備した文は、
            // Bind のたびにセッション対応の経路で検証し直す（一時カタログが Parse 時から変わって
            // いれば陳腐化として `0A000`）。一時表を持たないセッションは従来どおり `parsed` を使う。
            // TABLE-27・Issue #1715: `public` が見えない `search_path` のセッションも同じく Bind の
            // たびに検証し直す（Parse 後に `SET search_path` された文を古い解決結果で実行しない）。
            let parsed = if re_resolved
                || session.has_temp_tables()
                || session.search_path_hides_public()
                // SQL-40・Issue #1967: 束縛済みのロールは Bind のたびに権限を再検査する（Parse 後の
                // `REVOKE` を Execute 前に反映する。未束縛のセッションは従来の経路のまま）。
                || session.object_privileges_enforced()
                || matches!(&**parsed, ParsedSql::SessionRouted(_))
                // COPY は Execute で元 SQL を現在のカタログへ再解決するため、一時表を持たない
                // セッションでも世代つきの包みを作る（Bind 後に作られた同名の一時表への化けを
                // Execute 前に `0A000` で拒否する。Issue #1760）。
                || matches!(&**parsed, ParsedSql::Copy(_))
                // writer 取得前の明示トランザクションは、Parse 時（最新カタログ）の解決結果を使い回さず、
                // Bind で `BEGIN` 時点のカタログにより再検証する（Issue #2403）。
                || EngineCore::txn_reads_begin_snapshot(txn)
                // DDL を積んだ Tx は、Parse 時の解決結果を使い回さず Bind で write txn 上のスキーマにより
                // 再検証する（Issue #3551）。
                || EngineCore::txn_has_ddl(txn)
            {
                let _session_tz_scope =
                    engine::datetime::SessionTimeZoneScope::enter(session.time_zone().clone());
                engine
                    .bind_refreshed_in_txn_at(session, txn, prepared, &[], &point)
                    .map_err(HandlerError::Sql)?
            } else {
                // 解決結果を使い回す分岐でも、SCHEMA 修飾の USAGE は Bind 時点の ACL で再検査する
                // （Parse は主体を持たない入口で解決するため、ここを通らないと Parse 後の `REVOKE` や
                // 権限の無い束縛ロールが `$n` 無しの文で USAGE 検査を迂回できる。Issue #2234、K12）。
                // 読み取り元は engine の Bind と同じ選び方（Issue #3561）。
                engine
                    .recheck_prepared_schema_usage_in_txn_at(session, txn, prepared, &point)
                    .map_err(HandlerError::Sql)?;
                (**parsed).clone()
            };
            // WIRE-15・TASK-218: `describe_parsed_in_txn` へ切り替える
            // （`handle_describe_body` と同じ理由。`FETCH` の portal 列メタは
            // Bind 時点で開いているカーソルの列を反映する）。
            // 持ち越した個体は、存在を漏らさないようロールと `ctx` の照合（`34000`。閉じない）を先に行う。
            if let ParsedSql::Cursor(engine::sql::cursor::CursorStatement::Fetch { name, .. }) =
                parsed.peel_session_route()
            {
                engine
                    .check_cursor_operation_in_txn(
                        ctx,
                        session,
                        txn,
                        engine::core::cursor_precedence::CursorCheck::Bind,
                        &engine::core::cursor_precedence::CursorTarget::named(name),
                    )
                    .map_err(HandlerError::Sql)?;
            }
            let columns = engine
                .describe_parsed_in_txn_at(session, txn, &parsed, &point)
                .map_err(HandlerError::Sql)?;
            (PortalBody::Parsed(Box::new(parsed)), columns)
        }
    };

    // 作り直された表の列数・型特性を結果形式の検証で露出させないよう、同一性の照合を先に行う。
    if let Some(prepared) = refreshed.as_deref() {
        engine
            .check_prepared_relation_identity_at_bind(session, txn, prepared, &relation_identity)
            .map_err(HandlerError::Sql)?;
    }

    // 結果 format code の解決・事前検査（WIRE-14）。列ごとの
    // `FormatCode`（`Text`／`Binary`）へ解決したうえで、binary 指定列が
    // すべて対応型（TEXT・数値・真偽値・bytea・uuid。`Computed` は静的型が対応型の場合。Issue #1407）であることを `RowDescription` 送出前に確定する
    // （`result_encoder` モジュールドキュメント参照）。結果列なしの
    // statement（`columns` が `None`。`expected_cols == 0`）では
    // `validate_binary_formats` を呼ばない——列が 0 なので形式指定は常に
    // 無害（PostgreSQL も同様に無視する）。
    let expected_cols = columns.as_ref().map(Vec::len).unwrap_or(0);
    let result_formats = result_encoder::ResultFormats::new(&msg.result_format_codes)
        .resolve(expected_cols)
        .map_err(HandlerError::BinaryFormat)?;
    if let Some(cols) = columns.as_ref() {
        result_encoder::validate_binary_formats(cols, &result_formats)
            .map_err(HandlerError::BinaryFormat)?;
    }

    // `ON CONFLICT (列)` の索引推論の失敗は PG17 と同じく Bind の段で返す（`BindComplete` を出さない）。
    // Execute の判定は残る（Bind 後の DDL に対する多重防御）。
    if let PortalBody::Parsed(parsed) = &portal_body {
        engine
            .check_conflict_inference_at_bind_at(session, txn, parsed, &point)
            .map_err(HandlerError::Sql)?;
    }
    // portal が保持する Bind 時点の準備済み文（Execute の権限・同一性の再検査が、実行する本文と同じ解決を見る）。
    // 再解決で作り直した文はストアの台帳に無いため、保持する SQL のバイト数を portal の保持量へ算入する。
    let refreshed_retained = match (refreshed.as_ref(), prepared_arc(statement)) {
        (Some(r), Some(orig)) if !std::sync::Arc::ptr_eq(r, orig) => r.retained_sql_bytes(),
        _ => 0,
    };
    let prepared_snapshot = refreshed;
    // Issue #3575: `FETCH` の portal は、Bind で結果列を求めた時点のカーソルの個体を記録する
    // （最初の Execute と中断の後の再開の前に照合する）。名前の複製は識別子長の上限内で、
    // portal の本数にも上限があるため `bound_bytes` へは算入しない。
    let cursor_binding = match &portal_body {
        PortalBody::Parsed(parsed) => fetch_cursor_binding(parsed, txn),
        PortalBody::Empty => None,
    };
    let portal = Portal {
        source_statement: msg.statement_name,
        deallocate_epoch: 0,
        body: portal_body,
        columns,
        result_formats,
        state: PortalState::Ready,
        cursor_binding,
        bound_txn_generation: txn.active_generation(),
        survived_sync: false,
        // portal ごとに保持する relation 定義のコピーも、束縛値と同じ接続単位の上限へ算入する。
        bound_bytes: bound_bytes
            .saturating_add(relation_identity.retained_bytes())
            .saturating_add(refreshed_retained),
        prepared_snapshot,
        relation_identity,
    };

    state
        .portals
        .insert(msg.portal_name, portal, &mut *txn)
        .map_err(HandlerError::PortalStore)
}

// ---------------------------------------------------------------------------
// Execute（'E'）
// ---------------------------------------------------------------------------

/// Execute（'E'）を処理する（`engine` が接続済みの場合のみ呼ばれる）。portal
/// の状態（[`PortalState`]）に応じて実行・分割送出・再利用を行う
/// （モジュールドキュメント「portal のライフサイクル」節参照）。`txn` は接続単位の
/// [`engine::sql::transaction::SessionTransaction`]（`handshake::post_auth_loop` が簡易クエリと共有して
/// 保持する同一の値。SQL-31・TASK-221）。`execute_parsed_in_txn` を使い、簡易クエリと同じ状態機械を
/// 共有する（拡張クエリ経由の `BEGIN` も受理する）。
pub(crate) fn handle_execute<'e, S: WireStream>(
    stream: &mut S,
    engine: &'e EngineCore,
    ctx: &engine::policy::PolicyContext,
    session: &mut SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'e>,
    state: &mut ExtendedQueryState,
) -> io::Result<LoopSignal> {
    // commit 成功から本関数が応答を書き終えるまでの区間全体を覆う RAII ガード（RECOVER-5 (3)・
    // `simple_query::execute_and_respond` と同じ保護区間）。Execute は `engine::execute_parsed_in_txn` を通じて
    // 書き込み系文（`INSERT`/`UPDATE`/`DELETE`/`TRUNCATE`/`COMMIT` 等）の commit も実行しうるため、
    // このガードが無いと commit 成功後 panic した際の緊急応答（`recovery::panic_hook`・TASK-97・RECOVER-6）が
    // 発火しない。`must_use` のため名前付き束縛のまま関数末尾まで保持する。
    let _response_boundary = ResponseBoundaryGuard::new();

    let body = match framing::read_length_prefixed_body(
        stream,
        MIN_EXECUTE_BODY_LEN,
        framing::MAX_MESSAGE_LEN,
    ) {
        Ok(b) => b,
        Err(FrameError::Truncated) => return Ok(LoopSignal::Closed),
        Err(e @ FrameError::Io(_)) => return Err(io_error_from_frame(e)),
        Err(e) => {
            respond_error_and_close(stream, Some(txn), &HandlerError::Frame(e))?;
            return Ok(LoopSignal::Closed);
        }
    };

    let msg = match parse_execute_body(&body) {
        Ok(m) => m,
        Err(e) => {
            respond_error_and_await_sync(stream, &HandlerError::Body(e), state)?;
            return Ok(LoopSignal::Continue);
        }
    };

    match execute_portal(
        stream,
        engine,
        ctx,
        session,
        txn,
        state,
        &msg.portal_name,
        msg.max_rows,
    ) {
        Ok(PortalExecution::Responded) => Ok(LoopSignal::Continue),
        Ok(PortalExecution::Copy { sql, in_section }) => {
            let result = run_copy_portal(
                stream,
                engine,
                ctx,
                session,
                txn,
                state,
                &msg.portal_name,
                &sql,
                in_section,
            );
            // 検証済みの宛先は `COPY` 開始が取り出すが、開始まで進まなかった場合に次の文へ残さない。
            session.clear_copy_target_pin();
            result
        }
        Err(err) => {
            respond_error_and_await_sync(stream, &err, state)?;
            Ok(LoopSignal::Continue)
        }
    }
}

/// [`execute_portal`] の結果。応答を書き終えたか、COPY サブプロトコルの実行を
/// 呼び出し元へ求めるか（Issue #1760）を区別する。
enum PortalExecution {
    /// 応答（CommandComplete・DataRow 等）を書き終えた。
    Responded,
    /// COPY の portal。`copy.rs` の CopyIn／CopyOut は `io::Result` で I/O 失敗を扱い、
    /// 自前で ErrorResponse を書くため、`HandlerError` 経路（二重応答になる）に乗せず
    /// [`handle_execute`] が [`run_copy_portal`] で実行する。portal は `Failed` 済み。
    Copy { sql: String, in_section: bool },
}

/// COPY の portal を簡易クエリと同じ入口（`simple_query::run_copy_statement`・
/// `Finish::Continue`）で実行し、結果を portal 状態と接続ループへの合図へ写像する
/// （Issue #1760・WIRE-21 (2)）。`ReadyForQuery` は Sync が送るため `copy.rs` は書かない。
/// Execute の `max_rows` は COPY には無関係で無視する。
///
/// Parse 時の検証結果は信用せず、元 SQL を `begin_copy*` へ渡して現時点のカタログ・
/// セッション・`ctx` で再検証する（TOCTOU 対策。表が DROP 済みなら CopyInResponse 前に拒否）。
#[allow(clippy::too_many_arguments)]
fn run_copy_portal<'e, S: WireStream>(
    stream: &mut S,
    engine: &'e EngineCore,
    ctx: &engine::policy::PolicyContext,
    session: &mut SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'e>,
    state: &mut ExtendedQueryState,
    portal_name: &str,
    sql: &str,
    in_section: bool,
) -> io::Result<LoopSignal> {
    // 区間 Tx の中の COPY は中間の文として実行する（commit は Sync）。
    let role = if in_section {
        crate::simple_query::StatementRole::ImplicitIntermediate
    } else {
        crate::simple_query::StatementRole::Standalone
    };
    let step = crate::simple_query::run_copy_statement_as(
        stream,
        engine,
        ctx,
        session,
        txn,
        sql,
        crate::simple_query::Finish::Continue,
        role,
    )?;
    match step {
        crate::copy::CopyStep::Completed { tag } => {
            if let Some(portal) = state.portals.get_mut(portal_name) {
                set_state(portal, PortalState::Done { tag }, &mut *txn);
            }
            // CommandComplete を Sync 待ちにせず届ける（バッファ付き・TLS の WireStream で、
            // 完了応答を待ってから Sync を送るクライアントのハングを防ぐ）。
            stream.flush()?;
            Ok(LoopSignal::Continue)
        }
        crate::copy::CopyStep::Failed | crate::copy::CopyStep::FailedAfterCommit => {
            // ErrorResponse は `copy.rs` が書き済み。`respond_error_and_await_sync` の
            // 例外経路として、旗だけを立てて Sync で回復する（二重送出しない）。
            engine::log_stderr!("wire-server: extended query COPY failed, awaiting Sync");
            // Sync を待たずに ErrorResponse をクライアントへ届ける（Issue #1761）。
            stream.flush()?;
            state.ignore_till_sync = true;
            Ok(LoopSignal::Continue)
        }
        crate::copy::CopyStep::Closed => Ok(LoopSignal::Closed),
    }
}

fn write_command_complete<S: WireStream>(stream: &mut S, tag: &str) -> Result<(), HandlerError> {
    let msg = result_encoder::encode_command_complete(tag)
        .map_err(|_| internal_error("failed to encode command complete"))?;
    stream.write_all(&msg).map_err(io_to_handler)?;
    stream.flush().map_err(io_to_handler)
}

/// 明示トランザクションが `Failed` の間も Execute を受理する portal か
/// （SQL-31・TASK-221）。空文字列の portal（副作用なし）と、未実行（`Ready`）の
/// `ROLLBACK` の portal だけが対象で、未登録の portal は含まない。
fn portal_is_exempt_while_failed(state: &ExtendedQueryState, portal_name: &str) -> bool {
    match state.portals.get(portal_name) {
        Some(portal) => match &portal.body {
            PortalBody::Empty => true,
            PortalBody::Parsed(parsed) => {
                matches!(
                    **parsed,
                    ParsedSql::Transaction(engine::sql::transaction::ValidatedTxnControl {
                        control: engine::sql::transaction::TxnControl::Rollback
                            | engine::sql::transaction::TxnControl::RollbackToSavepoint,
                        ..
                    })
                ) && matches!(portal.state, PortalState::Ready)
            }
        },
        None => false,
    }
}

/// `parsed` がカーソル `FETCH` なら、`txn` の現時点で名前が指すカーソルの個体と Tx の世代を
/// [`CursorBinding`] として返す（Issue #3575）。Bind から呼ばれ、`describe_parsed_in_txn` が
/// 列を求めた時点と同じ個体を記録する。`FETCH` 以外、またはカーソルが引けないときは `None`。
fn fetch_cursor_binding(
    parsed: &ParsedSql,
    txn: &engine::sql::transaction::SessionTransaction<'_>,
) -> Option<CursorBinding> {
    match parsed.peel_session_route() {
        ParsedSql::Cursor(engine::sql::cursor::CursorStatement::Fetch { name, .. }) => {
            let (cursor_id, hold) = txn.cursor_identity(name)?;
            Some(CursorBinding {
                cursor_name: name.clone(),
                txn_generation: txn.active_generation(),
                cursor_id,
                hold,
            })
        }
        _ => None,
    }
}

/// portal の読み取り権限ゲート（最初の Execute と、中断保持分の再送の前に共通）。
/// - 前提: `session.object_privileges_enforced()` のときだけ判定する（未束縛なら何もしない）
/// - 同一性の照合と権限の再検査は `point`（自動コミットの共有スナップショット。Issue #4302）の 1 つの時点で行う
/// - エラー: 生存・USAGE・表の権限（`42P01`/`42501`）→ 同一性の不一致（`0A000`）の順。
///   準備済み文が無ければ fail-closed で `42501`
fn recheck_portal_read_gate<'e>(
    engine: &'e EngineCore,
    session: &SessionState,
    txn: &engine::sql::transaction::SessionTransaction<'e>,
    portal: &Portal,
    point: &engine::core::AutocommitReadPoint,
) -> Result<(), engine::sql::allowlist::SqlSurfaceError> {
    if !session.object_privileges_enforced() {
        return Ok(());
    }
    // 本文は Bind 時の定義のまま。参照先が DROP・再作成されていれば、権限を満たす場合も失効させる。
    let parsed = match &portal.body {
        PortalBody::Parsed(parsed) => parsed,
        PortalBody::Empty => {
            return Err(engine::sql::allowlist::SqlSurfaceError::InsufficientPrivilege)
        }
    };
    match portal.prepared_snapshot.as_ref() {
        Some(prepared) => engine.check_prepared_before_execute_at(
            session,
            txn,
            prepared,
            parsed,
            &portal.relation_identity,
            point,
        ),
        None => Err(engine::sql::allowlist::SqlSurfaceError::InsufficientPrivilege),
    }
}

/// 中断保持分が commit 済みの書き込み文の結果を運んでいるか。
fn portal_committed(portal: &Portal) -> bool {
    match &portal.state {
        PortalState::Suspended(rows) => rows.committed,
        _ => false,
    }
}

/// Execute 本体（`crate::simple_query::execute_with_emergency_registration` と
/// `map_outcome`/`TagShape` を再利用し、簡易クエリの `run_statement` と同じ
/// 緊急応答登録位置・タグ組み立て規則を共有する。WIRE-11: 第 2 の実行器を
/// 作らない）。`txn` は [`handle_execute`] が受け取った接続単位の
/// `SessionTransaction` をそのまま引き継ぎ、`engine::execute_parsed_in_txn`
/// （SQL-31・TASK-221）へ渡す。
///
/// `txn` 追加で `clippy::too_many_arguments`（閾値 7）を超える
/// （`sql/exec.rs`・`tenant.rs` 等、既存の同種箇所と同じ対応）。
#[allow(clippy::too_many_arguments)]
fn execute_portal<'e, S: WireStream>(
    stream: &mut S,
    engine: &'e EngineCore,
    ctx: &engine::policy::PolicyContext,
    session: &mut SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'e>,
    state: &mut ExtendedQueryState,
    portal_name: &str,
    max_rows: i32,
) -> Result<PortalExecution, HandlerError> {
    // SQL-71・Issue #1954: Execute ごとに文単位のデッドラインを張る（Parse／Bind／Describe は対象外。
    // `max_rows` による portal 再開も Execute ごとに新しい期限）。ガードは関数末尾まで生存させる。
    let _deadline = crate::simple_query::install_statement_deadline(session);
    // 明示トランザクションが `Failed`（エラーによる abort・持続時間上限による解放後）の間は、`ROLLBACK`
    // （未実行の `Ready`）と空文字列の portal 以外への Execute を、portal の存在確認や実行状態に依らず
    // 最初に `25P02`（期限切れの未報告分があれば 1 回だけ `54000`）で拒否する（SQL-31・TASK-221。未登録 portal の
    // 判定や、実行を開始済みの portal〔`Suspended`・`Done`〕の残り行送出・タグ再送が状態検査より先に行われると、
    // abort 後の要求が成功に見え期限切れも報告されない）。PostgreSQL がトランザクション終了時に portal を
    // 破棄するのに合わせ、拒否した portal は終端状態 `Failed` へ倒し、`ROLLBACK` 後も再開させない。
    if txn.status() == engine::sql::transaction::TransactionStatus::Failed
        && !portal_is_exempt_while_failed(state, portal_name)
    {
        if let Some(portal) = state.portals.get_mut(portal_name) {
            set_state(portal, PortalState::Failed, &mut *txn);
        }
        return Err(HandlerError::Sql(txn.take_failed_error()));
    }

    // Empty body（空文字列に対する Bind から作られた portal）は状態遷移を
    // 持たず、常に `EmptyQueryResponse` を返す（副作用が無いため何度
    // Execute しても安全に冪等。PostgreSQL と同じ扱い）。
    let is_empty = matches!(
        state
            .portals
            .get(portal_name)
            .ok_or(HandlerError::UnknownPortal)?
            .body,
        PortalBody::Empty
    );
    if is_empty {
        stream
            .write_all(&result_encoder::encode_empty_query_response())
            .map_err(io_to_handler)?;
        stream.flush().map_err(io_to_handler)?;
        return Ok(PortalExecution::Responded);
    }

    let needs_execution = matches!(
        state
            .portals
            .get(portal_name)
            .ok_or(HandlerError::UnknownPortal)?
            .state,
        PortalState::Ready
    );

    if needs_execution {
        let (parsed, expected_columns, result_formats) = {
            let portal = state
                .portals
                .get(portal_name)
                .ok_or(HandlerError::UnknownPortal)?;
            let parsed = match &portal.body {
                PortalBody::Parsed(parsed) => (**parsed).clone(),
                // 呼び出し元が関数冒頭で `Empty` を判定・早期 return 済みの
                // はずだが、内部状態機械の不変条件が将来の変更で崩れた場合に
                // 備えて panic ではなく fail-closed な内部エラーへ倒す
                // （wire 入力経路で panic を避ける方針。`.claude/rules/
                // coding-rust.md`）。
                PortalBody::Empty => {
                    return Err(internal_error(
                        "portal state machine invariant violated: Empty body reached execution",
                    ))
                }
            };
            (
                parsed,
                portal.columns.clone(),
                portal.result_formats.clone(),
            )
        };

        // Issue #3545: 同じ Sync サイクルに先行する Execute がある `DISCARD ALL` は、PG17 のパイプライン内の
        // 拒否と同じく `25001`（先行文が `COMMIT`・`ROLLBACK` でも拒否）。先行 Execute は Tx 状態によらず記録する
        // （前の Sync から続く明示 Tx を終えた直後でも拒否する）。engine を呼ばず状態は変えない。
        let prior_execute = std::mem::replace(&mut state.executed_in_cycle, true);
        if prior_execute && matches!(parsed.peel_session_route(), ParsedSql::DiscardAll) {
            if let Some(portal) = state.portals.get_mut(portal_name) {
                set_state(portal, PortalState::Failed, &mut *txn);
            }
            return Err(HandlerError::Sql(
                engine::sql::allowlist::SqlSurfaceError::DiscardAllInTransaction,
            ));
        }

        // Idle の Sync 区間（Issue #4321）。区間の最初の Execute でセッションの写しを取り、最初の書き込みで
        // 暗黙 Tx（writer 保持）を始める。権限ゲートの読み取りが Tx の開始後の状態を見るよう、ゲートより前に行う。
        // Tx が無い文（読み取り・自動コミットでしか受理されない文・SKIP LOCKED で取れなかった文）は単独で実行する。
        if txn.status() == engine::sql::transaction::TransactionStatus::Idle {
            // 失われた区間 Tx への `COMMIT`／`ROLLBACK` を成功に見せないため、実行の前に生存を検査する。
            if let Some(err) = state.check_section_alive(session, txn) {
                if let Some(portal) = state.portals.get_mut(portal_name) {
                    set_state(portal, PortalState::Failed, &mut *txn);
                }
                return Err(err);
            }
            let section = state.section.get_or_insert_with(|| {
                // 区間のアクセスモードを記録する（Issue #4627。`handle_sync` が捨てる）。
                txn.enter_autocommit_block(session);
                SyncSection {
                    start: session.clone(),
                    tx_start: None,
                    autocommitted_effect: false,
                }
            });
            if section.autocommitted_effect
                && matches!(
                    parsed.peel_session_route(),
                    ParsedSql::Transaction(engine::sql::transaction::ValidatedTxnControl {
                        control: engine::sql::transaction::TxnControl::Rollback,
                        ..
                    })
                )
            {
                if let Some(portal) = state.portals.get_mut(portal_name) {
                    set_state(portal, PortalState::Failed, &mut *txn);
                }
                return Err(HandlerError::Sql(
                    engine::sql::allowlist::SqlSurfaceError::NoActiveSqlTransaction,
                ));
            }
            if EngineCore::sync_section_starts_with(session, &parsed) {
                // 区間の Tx の開始は書き込みの占有を取る。拒否される portal が占有を取らないよう、下のゲートと同じ
                // 判定を先に行う（Issue #4675。Bind の後の `REVOKE` など。下のゲートは Tx の開始後にもう一度判定する）。
                if session.object_privileges_enforced() {
                    let gate = engine
                        .open_autocommit_read_point(session, txn)
                        .and_then(|point| {
                            let portal = state.portals.get(portal_name).ok_or(
                                engine::sql::allowlist::SqlSurfaceError::InsufficientPrivilege,
                            )?;
                            recheck_portal_read_gate(engine, session, txn, portal, &point)
                        });
                    if let Err(e) = gate {
                        if let Some(portal) = state.portals.get_mut(portal_name) {
                            set_state(portal, PortalState::Failed, &mut *txn);
                        }
                        txn.fail();
                        return Err(HandlerError::Sql(e));
                    }
                }
                // Tx の巻き戻し先は開始の直前の状態にする（開始前に自動コミットされた DDL は残す）。
                let tx_start = session.clone();
                match engine.begin_sync_section_transaction(txn, &tx_start, &parsed) {
                    Ok(started) => section.tx_start = started.then_some(tx_start),
                    Err(e) => {
                        if let Some(portal) = state.portals.get_mut(portal_name) {
                            set_state(portal, PortalState::Failed, &mut *txn);
                        }
                        return Err(HandlerError::Sql(e));
                    }
                }
            }
            // Tx に載らない文は実行の前に効果を記録する（`COPY` の早期 return より前）。判定できなければ
            // 効果ありに倒す。
            if section.tx_start.is_none() {
                let no_effect = state
                    .portals
                    .get(portal_name)
                    .and_then(|portal| portal.prepared_snapshot.as_deref())
                    .is_some_and(EngineCore::rollback_leaves_no_effect);
                section.autocommitted_effect |= !no_effect;
            }
        }

        // SQL-40・Issue #1967: 結果を初めて具体化する前に読み取り権限を現在の主体で再検査する（中断保持分の再送も同じゲート）
        // （Bind 後の `REVOKE` や、別 portal の `SET ROLE` を反映する。fail-closed）。準備済み文が
        // 引けない場合も拒否する。未束縛のセッションでは何もしない。
        // Issue #4302: 自動コミットでは、ゲートが読んだスナップショットを読み取り文の実行まで共有する
        // （portal には保存せず、実行入口へ渡して手放す）。
        let mut point = engine::core::AutocommitReadPoint::empty();
        if session.object_privileges_enforced() {
            let gate = match engine.open_autocommit_read_point(session, txn) {
                Ok(opened) => {
                    let portal = state
                        .portals
                        .get(portal_name)
                        .ok_or(HandlerError::UnknownPortal)?;
                    let gate = recheck_portal_read_gate(engine, session, txn, portal, &opened);
                    point = opened;
                    gate
                }
                Err(e) => Err(e),
            };
            if let Err(e) = gate {
                if let Some(portal) = state.portals.get_mut(portal_name) {
                    set_state(portal, PortalState::Failed, &mut *txn);
                }
                txn.fail();
                return Err(HandlerError::Sql(e));
            }
        }

        // 下の `is_write_statement`（commit 成功境界を越えうる文か）の判定根拠。`ParsedSql::Statement`
        // （`SELECT`／`SET search_mode`／`CREATE FUNCTION`／`EXPLAIN`）はいずれも redb への書き込み commit を
        // 伴わない。`ParsedSql::Transaction`（SQL-31・TASK-221）は `COMMIT` のみが commit を伴う。それ以外
        // （`Insert`/`Truncate`/`Delete`/`Update`）は、明示トランザクションが `Active`（`txn.is_active()`）
        // でない限り `execute_parsed_in_txn` が `Ok` を返した時点で commit 成功が確定している
        // （`RECOVER-5`「commit 成功境界」契約。`Err` は commit 未到達のまま失敗する設計）。`Active` の間は
        // 書き込みが `write_txn` へ溜まるだけで `COMMIT` まで commit されないため false とする。判定は
        // 呼び出し前の `txn.is_active()` を使う（`execute_parsed_in_txn` 自体が `Active`/`Idle` 間で
        // 状態遷移するため、呼び出し後の値では `BEGIN`/`COMMIT` 自身の判定が壊れる）。この判定は
        // Execute 呼び出しをまたいで使う（`PortalRows::committed` 経由で中断保持継続時にも引き継ぐ）ため、
        // ここで一度だけ確定する。
        // COPY の portal は CopyIn／CopyOut サブプロトコルが要る（stream を持たない engine では
        // 実行できない）ため、`execute_parsed_in_txn` へ渡さず呼び出し元へ委譲する
        // （Issue #1760）。先頭の `25P02` 検査・未登録／Empty／Done の処理は通過済みで、
        // gating（`Failed` の `25P02`）は `run_copy_statement` が担う（拡張クエリは暗黙 Tx を持たない）。
        // 実行を試みる portal は終端 `Failed` へ倒し、成功時のみ呼び出し元が `Done` へ上書きする。
        if let ParsedSql::Copy(v) = parsed.peel_session_route() {
            let sql = v.sql().to_owned();
            let portal = state
                .portals
                .get_mut(portal_name)
                .ok_or(HandlerError::UnknownPortal)?;
            set_state(portal, PortalState::Failed, &mut *txn);
            // 包みを外した元 SQL は `begin_copy*` が現在のカタログで再解決するため、Bind 後に
            // 同名の一時表が作られると宛先が化ける。通常経路の粗いゲートと同じ世代検査を先に行い、
            // 陳腐化した portal は `0A000` で拒否する。
            if let Err(e) = parsed.require_session_current(session) {
                // 通常経路（`execute_parsed_in_txn`）と同じく、検査失敗は明示 Tx を中断状態へ倒す
                // （Sync 後 `E`。後続 COMMIT が以前の書き込みを確定しない）。
                txn.fail();
                return Err(HandlerError::Sql(e));
            }
            // Bind 時に解決した宛先が現在の `search_path`・カタログでも同じ関係を指すかを照合する
            // （同じ世代のまま path 前方に同名の関係が作られた場合の化けを拒否。Issue #3197）。
            // DDL 済みの Tx では、portal が Bind 時に解決した準備済み文の版を現在の Tx の版と照合して受理する
            // （簡易クエリと同じ範囲。Issue #3723）。
            let prepared_for_copy = state
                .portals
                .get(portal_name)
                .and_then(|portal| portal.prepared_snapshot.clone());
            if let Err(e) =
                engine.arm_copy_target(session, txn, &parsed, prepared_for_copy.as_deref())
            {
                txn.fail();
                return Err(HandlerError::Sql(e));
            }
            // 区間 Tx が生きていれば COPY はその Tx に積み、commit は Sync が行う。無ければ単独で実行する。
            let in_section = txn.is_sync_section_active();
            return Ok(PortalExecution::Copy { sql, in_section });
        }

        let was_active_before_execution = txn.is_active();
        // 一時カタログに対する振り分けの包みは外した文の種類で判定する（TABLE-44・Issue #1684。
        // 実行は包んだ形のまま `execute_parsed_in_txn` に渡す）。
        let is_write_statement = match parsed.peel_session_route() {
            ParsedSql::Statement(_) => false,
            // Issue #3545: `DISCARD ALL` は永続状態へ書かず commit も伴わない。
            ParsedSql::DiscardAll => false,
            // `lastval()` は読み取りのみ。`setval`・`nextval` は永続状態を書くため下の既定（autocommit なら
            // commit 成功境界を越える）へ落とす（TABLE-24・Issue #1691）。
            ParsedSql::SequenceFunction(f) if !f.writes() => false,
            // Tx の外の `COMMIT` は何も commit しない（Issue #4540）。
            ParsedSql::Transaction(engine::sql::transaction::ValidatedTxnControl {
                control: engine::sql::transaction::TxnControl::Commit,
                ..
            }) => was_active_before_execution,
            ParsedSql::Transaction(_) => false,
            // Issue #1129: `SHOW`・`EXPLAIN ... PARTITIONED` は読み取りのみで commit を伴わない
            // （`CANCEL` と分割実行 DML は書き込みとして下の既定へ落とす）。
            ParsedSql::Partitioned(
                engine::sql::partitioned::PartitionedControl::Show(_)
                | engine::sql::partitioned::PartitionedControl::ExplainDelete(_)
                | engine::sql::partitioned::PartitionedControl::ExplainUpdate(_),
            ) => false,
            // Issue #2051: `EXPLAIN INSERT` は束縛だけで書き込まず commit を伴わない。
            ParsedSql::ExplainInsert(_) => false,
            // Issue #2050: `EXPLAIN UPDATE|DELETE` も読み取りのみで commit を伴わない。
            // Issue #2059: `EXPLAIN (FORMAT JSON)` も中身と同じく読み取りのみ。
            ParsedSql::ExplainDml(_) | ParsedSql::ExplainJson(_) => false,
            // Issue #2054: `EXPLAIN ANALYZE` は SELECT だけを実行し commit を伴わない。
            ParsedSql::ExplainAnalyze(_) => false,
            // Issue #2060: `EXPLAIN (VERBOSE)` も読み取りのみで commit を伴わない。
            ParsedSql::ExplainVerbose(_) => false,
            // Issue #2055: DML の `EXPLAIN ANALYZE` は実際に書き込む（autocommit では commit を伴う）ため
            // 通常の DML と同じく書き込み扱いにする（commit 後の失敗は PostCommit で包む）。
            ParsedSql::ExplainAnalyzeDml(_) => !was_active_before_execution,
            // `COPY` は上で横取り済みでここへは到達しない（書き込み扱いの見直し申し送りへの回答）。
            ParsedSql::Copy(_) => !was_active_before_execution,
            _ => !was_active_before_execution,
        };

        // 実行を試みる時点で portal を `Failed`（終端状態）へ倒しておく（成功時のみ末尾で正しい状態へ
        // 上書きする）。`execute_parsed_in_txn` 自体がエラーを返す経路も含め、実行を試みた portal は
        // Sync を越えても `Ready` に留まらず、再実行するには新しい Bind で portal を作り直す必要がある
        // （PostgreSQL の「エラー後はトランザクションを中断する」契約に相当する portal 単位版）。
        {
            let portal = state
                .portals
                .get_mut(portal_name)
                .ok_or(HandlerError::UnknownPortal)?;
            set_state(portal, PortalState::Failed, &mut *txn);
        }

        // PL/pgSQL の通知（Issue #2227・SQL-70）を実行区間だけ溜め、応答の前に書く。通知の書き出し失敗は
        // 無視する（壊れたストリームなら直後の応答の書き込みが失敗し、そちらが commit 後の失敗として
        // `PostCommit` へ包まれる）。
        let notices = engine::notice::StatementNotices::enter_with(session.client_min_messages());
        // 古い記録を捨ててから実行し、この Execute が動かした個体を実行直後に取る（応答を届けられないときに閉じる）。
        let _ = txn.take_cursor_motion();
        // Issue #3551: Bind 時に解決した準備済み文を持つ portal は、Tx の表・索引の見え方の版を照合して実行する
        // （DDL 済みの Tx でも簡易クエリと同じ受理範囲）。持たない portal は従来の入口（DDL 済みの Tx では
        // DDL・Tx 制御・`SET`/`SHOW` 以外を拒否する安全弁）へ渡す。
        let prepared_for_exec = state
            .portals
            .get(portal_name)
            .and_then(|portal| portal.prepared_snapshot.clone());
        let identity = state
            .portals
            .get(portal_name)
            .map(|portal| &portal.relation_identity);
        // `FETCH` の portal は、Bind で記録した個体の期待値を engine の行 5 の照合へ渡す（束縛が無ければ
        // `Some(None)` で `enter(None)` となり `34000`）。portal は上で `Failed` へ倒し済みで、Tx の失敗化は
        // エラー応答ごとに wire 層が行う。
        let fetch_bound = matches!(
            parsed.peel_session_route(),
            ParsedSql::Cursor(engine::sql::cursor::CursorStatement::Fetch { .. })
        )
        .then(|| {
            state
                .portals
                .get(portal_name)
                .and_then(|p| p.cursor_binding.as_ref())
                .map(|b| b.bound(txn))
        });
        let bound_scope = fetch_bound.map(engine::core::cursor_precedence::BoundCursorScope::enter);
        // 区間 Tx の途中の文は commit しない（commit は Sync）ため、commit 後 panic の注入対象外にする。
        let inject = !txn.is_sync_section_active();
        let outcome =
            crate::simple_query::execute_with_emergency_registration_as(stream, inject, || {
                match prepared_for_exec.as_deref() {
                    // Bind 時の結果列を渡し、`RETURNING` つきの書き込みは定義が変わっていれば書く前に拒否させる。
                    Some(prepared) => engine.execute_prepared_in_txn_with_identity_at(
                        ctx,
                        session,
                        txn,
                        prepared,
                        &parsed,
                        expected_columns.as_deref(),
                        identity,
                        point,
                    ),
                    None => {
                        drop(point);
                        engine.execute_parsed_in_txn_expecting(
                            ctx,
                            session,
                            txn,
                            &parsed,
                            expected_columns.as_deref(),
                        )
                    }
                }
            });
        drop(bound_scope);
        // 区間の後始末。明示 Tx へ昇格した、または区間内の `COMMIT`／`ROLLBACK` が完了したら区間は終わる。
        // 区間 Tx が文の成功後に黙って消えていれば、成功を報告せずエラーにする（fail-closed）。
        let outcome = match outcome {
            Ok(o) => state
                .finish_section_statement(session, txn, &parsed)
                .map(|()| o),
            err => err,
        };
        let pending_notices = notices.finish();
        let moved = txn.take_cursor_motion();
        // 同期レプリケーション（Issue #2245）: commit した LSN の確認を、応答を書く前に待つ。取れなければ
        // commit 済みの応答を `may_be_committed` のエラー（`PostCommit`）へ差し替える。
        if crate::sync_commit_wait::await_sync_commit(engine, || false).is_err() {
            close_moved(txn, moved);
            return Err(HandlerError::PostCommit(Box::new(internal_error(
                crate::sync_commit_wait::NOT_CONFIRMED_MESSAGE,
            ))));
        }
        if let Err(e) = crate::error_response::write_notices(stream, &pending_notices) {
            close_moved(txn, moved);
            let err = io_to_handler(e);
            return Err(if is_write_statement && outcome.is_ok() {
                HandlerError::PostCommit(Box::new(err))
            } else {
                err
            });
        }
        let outcome = outcome.map_err(|e| {
            close_moved(txn, moved);
            HandlerError::Sql(e)
        })?;

        // ここに到達した時点で `is_write_statement` なら commit は既に成功している（上のコメント参照）。
        // これ以降（結果列整合検査・行エンコード・中断バイト上限判定・応答フレーム送出）で発生する失敗は
        // すべて「commit 成功後の後処理失敗」であり、`state=may_be_committed` detail 付きの
        // `HandlerError::PostCommit` へ包んでクライアントに誤解を与えない（ERR-5・`RECOVER-5` (3) の
        // detail 契約を、panic 経由の緊急応答だけでなく通常の Err 経路にも適用する）。
        let commit_wrap = |e: HandlerError| -> HandlerError {
            if is_write_statement {
                HandlerError::PostCommit(Box::new(e))
            } else {
                e
            }
        };

        // カーソル `FETCH` はエンジン実行の成功時点で取得位置を進める。応答を届けられなかった場合は、
        // 動かした個体を id で閉じ（`WITH HOLD` は held 登録簿にも効く）、明示 Tx を `Failed` へ倒す。
        // `fail` は `Active` 以外では何もしない（冪等）。
        let is_cursor_fetch = matches!(
            parsed.peel_session_route(),
            ParsedSql::Cursor(engine::sql::cursor::CursorStatement::Fetch { .. })
        );
        let response = (|| -> Result<(), HandlerError> {
            match crate::simple_query::map_outcome(outcome) {
                crate::simple_query::OutcomeResponse::Command { tag } => {
                    let portal = state
                        .portals
                        .get_mut(portal_name)
                        .ok_or(HandlerError::UnknownPortal)?;
                    set_state(portal, PortalState::Done { tag: tag.clone() }, &mut *txn);
                    write_command_complete(stream, &tag).map_err(commit_wrap)
                }
                crate::simple_query::OutcomeResponse::Rows { result, shape } => {
                    if Some(&result.columns) != expected_columns.as_ref() {
                        return Err(commit_wrap(HandlerError::ResultTypeChanged));
                    }
                    let total = result.rows.len();
                    let take = if max_rows <= 0 {
                        total
                    } else {
                        (max_rows as usize).min(total)
                    };

                    // まず中断保持へ回る行（`take` 以降）だけを対象に、1 行エンコードするたびに合計バイト数を
                    // セッション全体（他の全 portal の中断保持分を含む。portal 単体判定だと名前付き portal
                    // 最大 64 個で接続全体では上限の約 64 倍相当を保持できてしまう）で判定し、超過が判明した
                    // 時点で残りの行を一切エンコードせず即座に拒否する。この判定は `take` 分の送出を始める前に
                    // 完了させる ―― 1 回の Execute は「`take` 行の送出（＋完了／中断マーカー）が丸ごと成功する」か
                    // 「1 バイトも送らず失敗する」かのいずれかである契約を保つ（既に一部の行を送った後で
                    // 中断バイト上限超過の ErrorResponse を返す事態を避ける）。
                    let other_suspended_bytes =
                        state.portals.total_suspended_bytes_excluding(portal_name);
                    // 列メタの保持分は中断が確定する（`take` 以降に行がある）場合のみ加算する。
                    let columns_bytes = retained_columns_bytes(&result.columns);
                    // `max_rows` ちょうどで行が尽きた回も PostgreSQL 17 では
                    // `PortalSuspended` で終える（`atEnd` は `nprocessed < count` の
                    // ときだけ立つ。pquery.c `PortalRunSelect`）ため、中断判定は
                    // 残り行の有無ではなく「`max_rows` 件を送り切ったか」で行う。
                    let suspends = max_rows > 0 && take == max_rows as usize;
                    let mut remaining_bytes: usize = if suspends { columns_bytes } else { 0 };
                    // 全行を送り切って尽きる回（`skip(take)` の行ループが空）でも列メタ分は
                    // 保持されるため、行ループの前に他 portal の保持量との合計を検査する。
                    // 送出前に fail-closed で拒否し、1 バイトも送らない契約を保つ。
                    if other_suspended_bytes.saturating_add(remaining_bytes)
                        > MAX_SUSPENDED_PORTAL_BYTES_PER_SESSION
                    {
                        return Err(commit_wrap(HandlerError::SuspendedBytesExceeded));
                    }
                    let mut frames = std::collections::VecDeque::new();
                    for row in result.rows.iter().skip(take) {
                        // Bind 時点で確定した結果 format code（WIRE-14。
                        // `Portal::result_formats`）を反映する。`validate_binary_
                        // formats` が Bind で事前検査済みのため、ここでの
                        // `EncodeError` は呼び出し元（本モジュール）内部の不整合
                        // のみを意味する（`XX000` 相当。`result_encoder`
                        // モジュールドキュメント参照）。
                        let mut frame = Vec::new();
                        result_encoder::encode_data_row_into_with_columns_in_tz(
                            row,
                            &result.columns,
                            &result_formats,
                            &mut frame,
                            session.time_zone(),
                        )
                        .map_err(|_| commit_wrap(internal_error("failed to encode data row")))?;
                        let retained = retained_row_bytes(row, frame.len());
                        remaining_bytes = remaining_bytes.saturating_add(retained);
                        let session_total = other_suspended_bytes.saturating_add(remaining_bytes);
                        if session_total > MAX_SUSPENDED_PORTAL_BYTES_PER_SESSION {
                            return Err(commit_wrap(HandlerError::SuspendedBytesExceeded));
                        }
                        frames.push_back((row.clone(), retained));
                    }

                    // 中断保持分の検査を通過した後で初めて `take` 分の送出へ移る。`take` 分は 1 行ずつ
                    // エンコード→`ResponseBuffer` へ積んでその場で送出し、結果セット全体（`take` 分を含む）を
                    // 先にメモリへ確保しない（`max_rows` が非常に大きい／`max_rows<=0` の場合 `take` は
                    // `total` と一致し得るため、先にすべてエンコードすると外部 wire 入力の結果セット規模で
                    // 無制限にアロケーションが発生してしまう）。
                    let mut buffer = crate::response_buffer::ResponseBuffer::with_capacity_hint(
                        MAX_RESPONSE_BUFFER_BYTES,
                        0,
                    );
                    for row in result.rows.iter().take(take) {
                        let mut frame = Vec::new();
                        result_encoder::encode_data_row_into_with_columns_in_tz(
                            row,
                            &result.columns,
                            &result_formats,
                            &mut frame,
                            session.time_zone(),
                        )
                        .map_err(|_| commit_wrap(internal_error("failed to encode data row")))?;
                        buffer
                            .push_frame(stream, &frame)
                            .map_err(|e| commit_wrap(io_to_handler(e)))?;
                        if buffer.len() >= MAX_RESPONSE_BUFFER_BYTES {
                            buffer
                                .flush(stream)
                                .map_err(|e| commit_wrap(io_to_handler(e)))?;
                        }
                    }

                    if !suspends {
                        // `max_rows` 未満（または無制限）で行が尽きた。`CommandComplete`
                        // のタグは PostgreSQL 17 の `PortalRun` と同じくその回の Execute
                        // で送った件数（`take`）から組み立てる（累計ではない）。
                        let tag = shape.render(take);
                        let msg = result_encoder::encode_command_complete(&tag).map_err(|_| {
                            commit_wrap(internal_error("failed to encode command complete"))
                        })?;
                        buffer
                            .push_frame(stream, &msg)
                            .map_err(|e| commit_wrap(io_to_handler(e)))?;
                        buffer
                            .flush(stream)
                            .map_err(|e| commit_wrap(io_to_handler(e)))?;

                        let portal = state
                            .portals
                            .get_mut(portal_name)
                            .ok_or(HandlerError::UnknownPortal)?;
                        set_state(portal, PortalState::Done { tag }, &mut *txn);
                        return Ok(());
                    }

                    buffer
                        .push_frame(stream, &result_encoder::encode_portal_suspended())
                        .map_err(|e| commit_wrap(io_to_handler(e)))?;
                    buffer
                        .flush(stream)
                        .map_err(|e| commit_wrap(io_to_handler(e)))?;

                    let portal = state
                        .portals
                        .get_mut(portal_name)
                        .ok_or(HandlerError::UnknownPortal)?;
                    set_state(
                        portal,
                        PortalState::Suspended(PortalRows {
                            frames,
                            columns: result.columns.clone(),
                            columns_bytes,
                            shape,
                            committed: is_write_statement,
                        }),
                        &mut *txn,
                    );
                    Ok(())
                }
            }
        })();
        if response.is_err() {
            close_moved(txn, moved);
            if is_cursor_fetch {
                txn.fail();
            }
        }
        return response.map(|()| PortalExecution::Responded);
    }

    // 完了済み portal（`Done`）はタグの再送だけで行を送らないため、再検査の対象外。
    let resume_gate = {
        let portal = state
            .portals
            .get(portal_name)
            .ok_or(HandlerError::UnknownPortal)?;
        let binding_ok = portal
            .cursor_binding
            .as_ref()
            .is_none_or(|b| b.is_still_valid(txn));
        // 個体の照合（`34000`）が通った後に、持ち越した個体の D4 の再検査（ロール → 定義 → 権限 → 可視性）を行う。
        let held_gate = match (&portal.state, &portal.cursor_binding) {
            (PortalState::Suspended(_), Some(b)) if binding_ok => engine
                .check_cursor_operation_in_txn(
                    ctx,
                    session,
                    txn,
                    engine::core::cursor_precedence::CursorCheck::Resume,
                    &engine::core::cursor_precedence::CursorTarget {
                        name: &b.cursor_name,
                        bound: Some(b.bound(txn)),
                    },
                ),
            _ => Ok(()),
        };
        match &portal.state {
            // カーソル束縛の照合（`34000`）が先。権限の再検査は束縛が有効なときだけ行う。
            PortalState::Suspended(_) if binding_ok => Some((
                // 再送は読み取りをしない。ゲートの 1 つの時点だけに使い、すぐ手放す。
                held_gate.and_then(|()| {
                    if session.object_privileges_enforced() {
                        engine
                            .open_autocommit_read_point(session, txn)
                            .and_then(|point| {
                                recheck_portal_read_gate(engine, session, txn, portal, &point)
                            })
                    } else {
                        Ok(())
                    }
                }),
                portal_committed(portal),
            )),
            _ => None,
        }
    };
    if let Some((Err(e), committed)) = resume_gate {
        // 保持行は 1 行も送らずに手放す（fail-closed）。
        if let Some(portal) = state.portals.get_mut(portal_name) {
            abandon_resumed_portal(portal, &mut *txn);
        }
        txn.fail();
        let err = HandlerError::Sql(e);
        return Err(if committed {
            HandlerError::PostCommit(Box::new(err))
        } else {
            err
        });
    }

    let portal = state
        .portals
        .get_mut(portal_name)
        .ok_or(HandlerError::UnknownPortal)?;

    // Tx の終了で保持行を捨てた portal は、束縛の照合に依らず無条件に `34000` で拒否する（fail-closed）。
    if matches!(portal.state, PortalState::Expired) {
        set_state(portal, PortalState::Failed, &mut *txn);
        return Err(HandlerError::Sql(
            engine::sql::allowlist::SqlSurfaceError::invalid_cursor_name(),
        ));
    }

    // 完了済み portal（`Done`）の再 Execute は保持済みの完了タグを再送するだけで行を一切送出しないため、
    // カーソル束縛の検証より先に処理する（`CLOSE`／`COMMIT`／`ROLLBACK` 後に完了済み `FETCH` portal を
    // 再 Execute しても `34000` にせず、`Done` の扱いを `FETCH` 以外の portal と揃える）。
    if let PortalState::Done { tag } = &portal.state {
        let tag = tag.clone();
        return write_command_complete(stream, &tag).map(|()| PortalExecution::Responded);
    }

    // カーソル `FETCH` 由来 portal の中断保持分（`PortalState::Suspended`）を再送出する前に、
    // Bind 時に記録した世代・カーソル個体識別子が現在も有効かを検証する（終了したカーソルの
    // FETCH portal から行を送出させない）。`CLOSE`（同名の再 `DECLARE` を含む）・`COMMIT`／`ROLLBACK`
    // （→ 新しい世代／`Idle`）のいずれを挟んでいても不一致となり fail-closed に拒否する。
    // 検証対象は保持行を送出し得る `Suspended` のみ（`Done` は直前で処理済み、`Failed` は下の分岐で
    // `PortalFailed` になる）。`Fetch` 以外から作った portal は `cursor_binding` が常に `None` のため
    // 対象外。`Ready`（初回実行）はこの分岐に到達せず、上のブロックで Bind 時の束縛を照合する。
    if let (PortalState::Suspended(_), Some(binding)) = (&portal.state, &portal.cursor_binding) {
        let still_valid = binding.is_still_valid(txn);
        if !still_valid {
            set_state(portal, PortalState::Failed, &mut *txn);
            return Err(HandlerError::Sql(
                engine::sql::allowlist::SqlSurfaceError::invalid_cursor_name(),
            ));
        }
    }

    let was_suspended = matches!(portal.state, PortalState::Suspended(_));
    let was_unsent = holds_unsent_rows(portal);
    let finished = (|| -> Result<Option<String>, HandlerError> {
        let finished_tag = {
            let rows = match &mut portal.state {
                PortalState::Suspended(rows) => rows,
                // `Ready` はここに至る前に実行済みへ遷移し、`Done` は直前で早期 return 済みのはず。
                // `Failed` は実行を試みたが失敗した終端状態で、再実行を許さず `HandlerError::PortalFailed`
                // を返す（失敗した portal への再 Execute は正常なクライアント操作として到達しうるため、
                // 「内部エラー」ではなくクライアントに意味の伝わるエラーへ写像する）。内部状態機械の
                // 不変条件が将来崩れた場合に備え、それ以外（到達しないはずの `Ready`/`Done`）は panic ではなく
                // fail-closed な内部エラーへ倒す（wire 入力経路で panic を避ける方針）。
                PortalState::Failed => return Err(HandlerError::PortalFailed),
                PortalState::Ready | PortalState::Done { .. } | PortalState::Expired => {
                    return Err(internal_error(
                        "portal state machine invariant violated: expected Suspended state",
                    ))
                }
            };

            // この中断保持分の送出継続が、先行する Execute で既に commit 済みの
            // 書き込み系文の結果を運んでいるか（`PortalRows::committed`。
            // `PortalRows` を構築した Execute 呼び出し内で確定済みの値をそのまま
            // 引き継ぐ）。以降のエンコード・IO 失敗はこの値に応じて
            // `HandlerError::PostCommit` へ包む。
            let committed = rows.committed;
            let commit_wrap = |e: HandlerError| -> HandlerError {
                if committed {
                    HandlerError::PostCommit(Box::new(e))
                } else {
                    e
                }
            };

            let total = rows.frames.len();
            let take = if max_rows <= 0 {
                total
            } else {
                (max_rows as usize).min(total)
            };

            // 会計値（行本体の見積りを含む）は送出バッファの容量ヒントには過大のため
            // 行数ベースの概算に留める（上限は `with_capacity_hint` 側で抑えられる）。
            let hint: usize = take.saturating_mul(64);
            let mut buffer = crate::response_buffer::ResponseBuffer::with_capacity_hint(
                MAX_RESPONSE_BUFFER_BYTES,
                hint,
            );
            for _ in 0..take {
                if let Some((row, _)) = rows.frames.pop_front() {
                    // 送出時点のセッション TimeZone で整形する（中断中の変更を反映）。
                    let mut frame = Vec::new();
                    result_encoder::encode_data_row_into_with_columns_in_tz(
                        &row,
                        &rows.columns,
                        &portal.result_formats,
                        &mut frame,
                        session.time_zone(),
                    )
                    .map_err(|_| commit_wrap(internal_error("failed to encode data row")))?;
                    buffer
                        .push_frame(stream, &frame)
                        .map_err(|e| commit_wrap(io_to_handler(e)))?;
                }
                if buffer.len() >= MAX_RESPONSE_BUFFER_BYTES {
                    buffer
                        .flush(stream)
                        .map_err(|e| commit_wrap(io_to_handler(e)))?;
                }
            }

            // PostgreSQL 17 の `PortalRun` は完了タグの件数に「その回の Execute で処理した
            // 件数」を使い（pquery.c の `qc->nprocessed = nprocessed`）、`max_rows` ちょうどで
            // 残りが尽きた回も `PortalSuspended` で終える（`PortalRunSelect` の `atEnd` は
            // `nprocessed < count` のときだけ立つ）。次の Execute が 0 行と `SELECT 0` を返す。
            let suspends = max_rows > 0 && take == max_rows as usize;
            if !suspends {
                let tag = rows.shape.render(take);
                let msg = result_encoder::encode_command_complete(&tag).map_err(|_| {
                    commit_wrap(internal_error("failed to encode command complete"))
                })?;
                buffer
                    .push_frame(stream, &msg)
                    .map_err(|e| commit_wrap(io_to_handler(e)))?;
                buffer
                    .flush(stream)
                    .map_err(|e| commit_wrap(io_to_handler(e)))?;
                Some(tag)
            } else {
                buffer
                    .push_frame(stream, &result_encoder::encode_portal_suspended())
                    .map_err(|e| commit_wrap(io_to_handler(e)))?;
                buffer
                    .flush(stream)
                    .map_err(|e| commit_wrap(io_to_handler(e)))?;
                None
            }
        };
        Ok(finished_tag)
    })();
    match finished {
        Ok(Some(tag)) => {
            set_state(portal, PortalState::Done { tag }, &mut *txn);
            // 送出で frames が空になり set_state からは所有が見えないため、再開前の保持有無で印を外す。
            if was_unsent {
                if let Some(binding) = &portal.cursor_binding {
                    txn.set_cursor_rows_pending(binding.cursor_id, false);
                }
            }
        }
        Ok(None) => {
            if let Some(binding) = &portal.cursor_binding {
                let now = holds_unsent_rows(portal);
                if now || was_unsent {
                    txn.set_cursor_rows_pending(binding.cursor_id, now);
                }
            }
        }
        Err(e) => {
            if was_suspended {
                abandon_resumed_portal(portal, &mut *txn);
            }
            return Err(e);
        }
    }
    Ok(PortalExecution::Responded)
}

// ---------------------------------------------------------------------------
// Sync（'S'）
// ---------------------------------------------------------------------------

/// Sync（'S'）を処理する。body は厳密に空（length=4）以外を fail-closed で
/// 拒否する（フレーム違反であり回復しない。`'X'` と同じ扱い）。
///
/// 順序（Issue #4321・WIRE-11。入れ替えてはならない）:
/// 1. [`ExtendedQueryState::ignore_till_sync`] と COPY の計数を解除する（解除前に区間の失敗の有無を読む）
/// 2. 区間 Tx が生きていれば、`ResponseBoundaryGuard` と緊急応答の登録の内側で 1 回だけ commit する。
///    失われていれば ErrorResponse（`54000`／`XX000`）に倒す。commit の失敗は ErrorResponse の後に `I`。
///    fault-injection の注入点は commit 成功の直後（登録の内側）
/// 3. commit の後の `status()` で portal を整理する（`status()` は暗黙の `Active` を `InTransaction` に写すため、
///    commit より前に読んではならない）。明示 Tx 中は同世代の名前付き portal だけ保持する
/// 4. `ReadyForQuery` を書く
///
/// 名前付き prepared statement は対象外で Sync を越えて残る。
pub(crate) fn handle_sync<'e, S: WireStream>(
    stream: &mut S,
    engine: &'e EngineCore,
    session: &mut SessionState,
    state: &mut ExtendedQueryState,
    txn: &mut engine::sql::transaction::SessionTransaction<'e>,
) -> io::Result<LoopSignal> {
    // commit 成功から応答を書き終えるまでを覆う（RECOVER-5 (3)。区間 Tx の commit は Sync が行う）。
    let _response_boundary = ResponseBoundaryGuard::new();

    let _body = match framing::read_length_prefixed_body(stream, 4, 4) {
        Ok(b) => b,
        Err(FrameError::Truncated) => return Ok(LoopSignal::Closed),
        Err(e @ FrameError::Io(_)) => return Err(io_error_from_frame(e)),
        Err(e) => {
            respond_error_and_close(stream, Some(txn), &HandlerError::Frame(e))?;
            return Ok(LoopSignal::Closed);
        }
    };

    let failed = state.ignore_till_sync;
    state.ignore_till_sync = false;
    state.ignore_till_sync_internal = false;
    state.ignored_copy_bytes = 0;
    state.ignored_copy_messages = 0;

    let mut sync_error: Option<HandlerError> = None;
    if failed {
        // 失敗の片付けは `post_auth_loop` が済ませている。残っていれば（Tx 未開始の区間を含め）防御的に戻す。
        state.rollback_section(session, txn);
    } else if let Some(section) = state.section.take() {
        if section.tx_start.is_some() {
            if txn.is_sync_section_active() {
                // commit 前に読む。行ロックだけの区間は実際の commit を行わないため注入の対象外にする。
                #[cfg(feature = "fault-injection")]
                let had_writes = txn.implicit_has_writes();
                let committed =
                    crate::simple_query::execute_with_emergency_registration(stream, || {
                        txn.commit_implicit(session)?;
                        // commit 成功の直後・登録の内側（注入点はここだけ。区間内の Execute では消費しない）。
                        // 書き込みのない区間（行ロックのみ）は arm を保持する。
                        #[cfg(feature = "fault-injection")]
                        if had_writes {
                            crate::fault_injection::maybe_panic_after_sync_section_commit();
                        }
                        Ok(engine::sql::SqlOutcome::Commit)
                    });
                match committed {
                    Ok(_) => {
                        // 同期レプリケーション（Issue #2245）: commit の確認を応答の前に待つ。
                        if crate::sync_commit_wait::await_sync_commit(engine, || false).is_err() {
                            sync_error = Some(HandlerError::PostCommit(Box::new(internal_error(
                                crate::sync_commit_wait::NOT_CONFIRMED_MESSAGE,
                            ))));
                        }
                    }
                    Err(e) => {
                        // commit の失敗は Tx 開始時点までしか戻らないため、設定は区間の開始時点へ戻す。
                        section.restore_after_failure(session);
                        sync_error = Some(HandlerError::Sql(e));
                    }
                }
            } else {
                // 報告なしに失われた区間 Tx（期限切れなど）。成功に見せず ErrorResponse で知らせる。
                state.section = Some(section);
                sync_error = state.check_section_alive(session, txn);
            }
        }
    }
    // 区間の外に暗黙 Tx が残るのは不変条件違反。abort して fail-closed に報告する。
    if txn.is_implicit_active() {
        txn.abort_implicit();
        sync_error.get_or_insert_with(|| internal_error("implicit transaction was not closed"));
    }
    state.section = None;
    state.executed_in_cycle = false;
    txn.leave_autocommit_block();

    // WIRE-11・SQL-31・TASK-221: 明示トランザクション中（`InTransaction` かつ世代確定）は、
    // 同世代で Bind した名前付き portal のみ Sync を越えて保持する。それ以外
    // （`Idle`／`Failed`・世代不明）は全 portal を破棄する（fail-closed）。
    match (txn.status(), txn.active_generation()) {
        (engine::sql::transaction::TransactionStatus::InTransaction, Some(generation)) => {
            let mut sink = Some(&mut *txn);
            state
                .portals
                .retain_named_for_generation(generation, &mut sink);
        }
        _ => {
            let mut sink = Some(&mut *txn);
            state.portals.clear_all(&mut sink);
        }
    }
    if let Some(err) = &sync_error {
        let body = build_error_response_body(err).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "failed to encode ErrorResponse")
        })?;
        stream.write_all(&body)?;
    }
    // `[ParameterStatus(TimeZone)] ReadyForQuery`。状態バイトは commit 後の `txn` から決める。
    let ready_frames = crate::handshake::ready_for_query_frames(session, txn);
    stream.write_all(&ready_frames)?;
    stream.flush()?;
    Ok(LoopSignal::Continue)
}

// ---------------------------------------------------------------------------
// Close（'C'）
// ---------------------------------------------------------------------------

/// Close（'C'）を処理する。statement 対象はその statement から作られた
/// portal もまとめて閉じる（PostgreSQL 17 の実装は閉じない。`docs/design/discard-all.md`）。存在しない名前を
/// 渡しても失敗させない（これは PostgreSQL と同じ挙動）。
pub(crate) fn handle_close<S: WireStream>(
    stream: &mut S,
    state: &mut ExtendedQueryState,
    mut txn: Option<&mut engine::sql::transaction::SessionTransaction<'_>>,
) -> io::Result<LoopSignal> {
    let body = match framing::read_length_prefixed_body(
        stream,
        MIN_CLOSE_BODY_LEN,
        framing::MAX_MESSAGE_LEN,
    ) {
        Ok(b) => b,
        Err(FrameError::Truncated) => return Ok(LoopSignal::Closed),
        Err(e @ FrameError::Io(_)) => return Err(io_error_from_frame(e)),
        Err(e) => {
            respond_error_and_close(stream, txn.as_deref_mut(), &HandlerError::Frame(e))?;
            return Ok(LoopSignal::Closed);
        }
    };

    match parse_close_body(&body) {
        Ok(msg) => {
            match msg.target {
                TargetKind::Statement => {
                    state.statements.remove(&msg.name);
                    state.portals.remove_all_for_statement(&msg.name, &mut txn);
                }
                TargetKind::Portal => {
                    state.portals.remove(&msg.name, &mut txn);
                }
            }
            stream.write_all(&result_encoder::encode_close_complete())?;
            stream.flush()?;
            Ok(LoopSignal::Continue)
        }
        Err(e) => {
            respond_error_and_await_sync(stream, &HandlerError::Body(e), state)?;
            Ok(LoopSignal::Continue)
        }
    }
}

// ---------------------------------------------------------------------------
// Flush（'H'）
// ---------------------------------------------------------------------------

/// Flush（'H'）を処理する。body は厳密に空（length=4）以外を fail-closed で
/// 拒否する（`'S'`/`'X'` と同じ扱い）。出力を flush するのみで `ReadyForQuery`
/// は送らない（PostgreSQL の規約）。
pub(crate) fn handle_flush<S: WireStream>(
    stream: &mut S,
    txn: Option<&mut engine::sql::transaction::SessionTransaction<'_>>,
) -> io::Result<LoopSignal> {
    let _body = match framing::read_length_prefixed_body(stream, 4, 4) {
        Ok(b) => b,
        Err(FrameError::Truncated) => return Ok(LoopSignal::Closed),
        Err(e @ FrameError::Io(_)) => return Err(io_error_from_frame(e)),
        Err(e) => {
            respond_error_and_close(stream, txn, &HandlerError::Frame(e))?;
            return Ok(LoopSignal::Closed);
        }
    };
    stream.flush()?;
    Ok(LoopSignal::Continue)
}

#[cfg(test)]
mod tests {
    /// 行 5〜7 の判定は engine の 1 か所を通る。呼び出しは Bind・Describe(Statement／Portal)・再開の 4 か所だけで、
    /// 最初の Execute は束縛の期待値を張ってから engine を呼ぶ。
    #[test]
    fn cursor_precedence_is_wired_through_one_engine_entry() {
        let src = include_str!("extended_query.rs");
        let prod = src
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .unwrap_or_default();
        assert_eq!(prod.matches(".check_cursor_operation_in_txn(").count(), 4);
        for gone in [
            "check_cursor_caller_in_txn",
            "recheck_cursor_before_use_in_txn",
        ] {
            assert!(!prod.contains(gone), "{gone}");
        }
        let scope = prod.find("BoundCursorScope::enter").expect("scope");
        let exec = prod
            .find("execute_prepared_in_txn_with_identity_at(")
            .expect("exec");
        assert!(scope < exec);
    }

    /// Issue #1967: portal は Bind 時点の準備済み文を保持し、後続の無名 statement の置換・破棄に
    /// 影響されない（Execute の権限再検査は現在の statement を引き直さずこの値を使う）。
    #[test]
    fn portal_keeps_bind_time_prepared_snapshot_across_unnamed_reparse() {
        use engine::kernel::CpuScalarProvider;
        use engine::storage::Storage;
        let path = std::env::temp_dir().join(format!(
            "portal-snap-{}-{:?}.redb",
            std::process::id(),
            std::thread::current().id()
        ));
        let storage = Storage::open(&path).expect("open storage");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        let session = engine::sql::mode::SessionState::default();
        let mut txn = engine::sql::transaction::SessionTransaction::new(
            engine::sql::transaction::TransactionLimits::default(),
        );
        let mut state = ExtendedQueryState::new();
        let parse = |q: &str| {
            let mut b = Vec::new();
            b.push(0u8);
            b.extend_from_slice(q.as_bytes());
            b.push(0);
            b.extend_from_slice(&0i16.to_be_bytes());
            b
        };
        let mut bind = vec![b'p', 0, 0];
        bind.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        handle_parse_body(
            &core,
            &session,
            &mut txn,
            &mut state.statements,
            &parse("SELECT 1"),
        )
        .map_err(|_| ())
        .expect("parse 1");
        handle_bind_body(&core, &test_ctx(), &session, &mut txn, &mut state, &bind)
            .map_err(|_| ())
            .expect("bind");
        let before = format!(
            "{:?}",
            state.portals.get("p").expect("portal").prepared_snapshot
        );
        handle_parse_body(
            &core,
            &session,
            &mut txn,
            &mut state.statements,
            &parse("SELECT 2"),
        )
        .map_err(|_| ())
        .expect("parse 2");
        let after = format!(
            "{:?}",
            state.portals.get("p").expect("portal").prepared_snapshot
        );
        assert_eq!(before, after);
        assert!(state
            .portals
            .get("p")
            .expect("portal")
            .prepared_snapshot
            .is_some());
        let _ = std::fs::remove_file(&path);
    }

    /// 同じ文を多数の named portal へ Bind しても準備済み文は複製されず、
    /// statement と全 portal が同一の `Arc` を共有する（算入外の複製で接続の保持量上限を迂回できない）。
    #[test]
    fn many_portals_share_one_prepared_statement() {
        use engine::kernel::CpuScalarProvider;
        use engine::storage::Storage;
        let path = std::env::temp_dir().join(format!(
            "portal-share-{}-{:?}.redb",
            std::process::id(),
            std::thread::current().id()
        ));
        let storage = Storage::open(&path).expect("open storage");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        let session = engine::sql::mode::SessionState::default();
        let mut txn = engine::sql::transaction::SessionTransaction::new(
            engine::sql::transaction::TransactionLimits::default(),
        );
        let mut state = ExtendedQueryState::new();
        let mut parse = vec![b's', 0];
        parse.extend_from_slice(b"SELECT 1");
        parse.extend(std::iter::repeat_n(b' ', 100_000));
        parse.push(0);
        parse.extend_from_slice(&0i16.to_be_bytes());
        handle_parse_body(&core, &session, &mut txn, &mut state.statements, &parse)
            .map_err(|_| ())
            .expect("parse");
        for i in 0..MAX_PORTALS_PER_SESSION {
            let mut bind = format!("p{i}").into_bytes();
            bind.push(0);
            bind.extend_from_slice(b"s\0");
            bind.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
            handle_bind_body(&core, &test_ctx(), &session, &mut txn, &mut state, &bind)
                .map_err(|_| ())
                .expect("bind");
        }
        let statement_arc = match state.statements.get("s") {
            Some(PreparedStatement::Parsed { prepared, .. }) => prepared,
            _ => panic!("parsed statement expected"),
        };
        assert_eq!(
            std::sync::Arc::strong_count(statement_arc),
            1 + MAX_PORTALS_PER_SESSION
        );
        let _ = std::fs::remove_file(&path);
    }

    /// 無名 statement の再 Parse で台帳から外れた旧文でも、portal が保持して
    /// いる間は接続の保持量に算入され続け、上限を超える前に Parse が拒否される。portal を Close すれば
    /// 容量が戻り、再び Parse できる。
    #[test]
    fn replaced_statement_held_by_portal_stays_accounted_until_portal_closes() {
        use engine::kernel::CpuScalarProvider;
        use engine::storage::Storage;
        let path = std::env::temp_dir().join(format!(
            "portal-orphan-{}-{:?}.redb",
            std::process::id(),
            std::thread::current().id()
        ));
        let storage = Storage::open(&path).expect("open storage");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        let session = engine::sql::mode::SessionState::default();
        let mut txn = engine::sql::transaction::SessionTransaction::new(
            engine::sql::transaction::TransactionLimits::default(),
        );
        let mut state = ExtendedQueryState::new();
        let parse_unnamed = |pad: usize| {
            let mut b = vec![0u8];
            b.extend_from_slice(b"SELECT 1");
            b.extend(std::iter::repeat_n(b' ', pad));
            b.push(0);
            b.extend_from_slice(&0i16.to_be_bytes());
            b
        };
        let pad = 900 * 1024;
        let mut accepted = 0usize;
        let mut rejected = false;
        for i in 0..MAX_PORTALS_PER_SESSION {
            if handle_parse_body(
                &core,
                &session,
                &mut txn,
                &mut state.statements,
                &parse_unnamed(pad),
            )
            .is_err()
            {
                rejected = true;
                break;
            }
            let mut bind = format!("p{i}").into_bytes();
            bind.push(0);
            bind.push(0);
            bind.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
            handle_bind_body(&core, &test_ctx(), &session, &mut txn, &mut state, &bind)
                .map_err(|_| ())
                .expect("bind");
            accepted += 1;
        }
        assert!(
            rejected,
            "旧文を保持する portal があっても Parse が拒否されない"
        );
        assert!(accepted <= MAX_PREPARED_SQL_BYTES_PER_SESSION / pad);
        // 旧文を保持する portal を閉じると容量が戻る。
        state.portals.clear_all(&mut Recorder::default());
        handle_parse_body(
            &core,
            &session,
            &mut txn,
            &mut state.statements,
            &parse_unnamed(pad),
        )
        .map_err(|_| ())
        .expect("parse after portals closed");
        let _ = std::fs::remove_file(&path);
    }

    /// 束縛済みセッションの portal が保持する relation 定義（同一性）のコピーは、
    /// portal の保持量（`bound_bytes`）へ算入される（大きなビューを多数の named portal へ Bind して
    /// 接続単位の上限を超える保持を作れない）。
    #[test]
    fn portal_retained_bytes_include_relation_definitions_of_bound_sessions() {
        use engine::kernel::CpuScalarProvider;
        use engine::storage::Storage;
        let path = std::env::temp_dir().join(format!(
            "portal-identity-{}-{:?}.redb",
            std::process::id(),
            std::thread::current().id()
        ));
        let storage = Storage::open(&path).expect("open storage");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        let ctx = engine::policy::PolicyContext::with_visibilities(
            "t1",
            [
                engine::storage::Visibility::Public,
                engine::storage::Visibility::Private,
            ],
        )
        .expect("ctx");
        let run = |s: &mut engine::sql::mode::SessionState, sql: &str| {
            core.execute_sql_in_session(&ctx, s, sql)
                .unwrap_or_else(|e| panic!("{:.60}: {e:?}", sql));
        };
        let mut op = engine::sql::mode::SessionState::default();
        op.allow_ddl();
        run(&mut op, "CREATE ROLE ra");
        run(&mut op, "CREATE ROLE alice");
        let mut admin = engine::sql::mode::SessionState::default();
        admin.bind_role_ids(1, 1);
        assert!(admin.bind_resolution_tenant("t1"));
        admin.allow_ddl();
        let cols: Vec<String> = (0..40)
            .map(|i| format!("{}{i:02}", "c".repeat(55)))
            .collect();
        let defs: Vec<String> = cols.iter().map(|c| format!("{c} BIGINT")).collect();
        run(
            &mut admin,
            &format!(
                "CREATE TABLE ca (id BIGINT PRIMARY KEY, {})",
                defs.join(", ")
            ),
        );
        run(
            &mut admin,
            &format!("CREATE VIEW v AS SELECT {} FROM ca", cols.join(", ")),
        );
        run(&mut admin, "GRANT SELECT ON v TO alice");
        let mut alice = engine::sql::mode::SessionState::default();
        alice.bind_role_ids(2, 2);
        assert!(alice.bind_resolution_tenant("t1"));
        let mut txn = engine::sql::transaction::SessionTransaction::new(
            engine::sql::transaction::TransactionLimits::default(),
        );
        let mut state = ExtendedQueryState::new();
        let mut parse = vec![b's', 0];
        parse.extend_from_slice(b"SELECT * FROM v");
        parse.push(0);
        parse.extend_from_slice(&0i16.to_be_bytes());
        handle_parse_body(&core, &alice, &mut txn, &mut state.statements, &parse)
            .map_err(|_| ())
            .expect("parse");
        let mut bind = b"p".to_vec();
        bind.push(0);
        bind.extend_from_slice(b"s\0");
        bind.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        handle_bind_body(&core, &test_ctx(), &alice, &mut txn, &mut state, &bind)
            .map_err(|_| ())
            .expect("bind");
        let portal = state.portals.get("p").expect("portal");
        assert!(
            portal.bound_bytes >= 2000,
            "relation definition bytes must be accounted: {}",
            portal.bound_bytes
        );
        let _ = std::fs::remove_file(&path);
    }

    /// 中断 portal の保持量見積りは wire 表現（`frame_len`）より行本体・`Cell` 配列分だけ大きい
    /// （NULL 多数の行で上限会計が過小にならない）。
    #[test]
    fn retained_row_bytes_counts_cells_and_heap_beyond_frame_len() {
        use engine::sql::exec::{Cell, ResultRow};
        let row = ResultRow {
            id: 1,
            score: 0.0,
            cells: vec![Cell::Null; 1000],
        };
        // NULL セルの DataRow 表現は 1 セル 4 バイト相当だが、保持量は Cell 配列分を含む。
        let n = retained_row_bytes(&row, 4000);
        assert!(n >= 1000 * std::mem::size_of::<Cell>());
        assert!(n > 4000);
        let text_row = ResultRow {
            id: 2,
            score: 0.0,
            cells: vec![Cell::Text("x".repeat(100))],
        };
        assert!(retained_row_bytes(&text_row, 104) >= 100);
        assert_eq!(retained_columns_bytes(&[]), 0);
    }

    /// 配列セルは wire 表現（空文字列要素は 2 バイト程度）ではなく要素スロット分で計上する。
    #[test]
    fn retained_row_bytes_counts_array_slots_not_frame_len() {
        use engine::row_codec::ArrayValue;
        use engine::sql::exec::{Cell, ResultRow};
        let row = ResultRow {
            id: 1,
            score: 0.0,
            cells: vec![Cell::Array(ArrayValue::Text(vec![
                Some(String::new());
                10_000
            ]))],
        };
        let slot = std::mem::size_of::<Option<String>>();
        assert!(retained_row_bytes(&row, 0) >= 10_000 * slot);
        let big = ResultRow {
            id: 2,
            score: 0.0,
            cells: vec![Cell::Array(ArrayValue::Bytea(vec![
                Some(vec![0u8; 64]);
                100
            ]))],
        };
        assert!(retained_row_bytes(&big, 0) >= 100 * 64);
    }

    use super::*;
    use crate::limits::MAX_PREPARED_STATEMENTS_PER_SESSION;

    #[test]
    fn parse_parse_body_decodes_name_query_and_zero_params() {
        let mut body = Vec::new();
        body.extend_from_slice(b"stmt1\0");
        body.extend_from_slice(b"SELECT 1\0");
        body.extend_from_slice(&0i16.to_be_bytes());

        let msg = parse_parse_body(&body).expect("valid Parse body");
        assert_eq!(msg.name, "stmt1");
        assert_eq!(msg.query, "SELECT 1");
        assert_eq!(msg.num_param_types, 0);
    }

    #[test]
    fn parse_parse_body_decodes_anonymous_statement() {
        let mut body = Vec::new();
        body.extend_from_slice(b"\0");
        body.extend_from_slice(b"SELECT 1\0");
        body.extend_from_slice(&0i16.to_be_bytes());

        let msg = parse_parse_body(&body).expect("valid Parse body");
        assert_eq!(msg.name, "");
        assert_eq!(msg.query, "SELECT 1");
    }

    #[test]
    fn parse_parse_body_rejects_missing_nul_terminator() {
        let body = b"stmt1".to_vec();
        assert!(matches!(
            parse_parse_body(&body),
            Err(BodyError::MissingNulTerminator)
        ));
    }

    #[test]
    fn parse_parse_body_rejects_negative_param_count() {
        let mut body = Vec::new();
        body.extend_from_slice(b"\0");
        body.extend_from_slice(b"SELECT 1\0");
        body.extend_from_slice(&(-1i16).to_be_bytes());

        assert!(matches!(
            parse_parse_body(&body),
            Err(BodyError::NegativeCount)
        ));
    }

    #[test]
    fn parse_parse_body_rejects_trailing_bytes() {
        let mut body = Vec::new();
        body.extend_from_slice(b"\0");
        body.extend_from_slice(b"SELECT 1\0");
        body.extend_from_slice(&0i16.to_be_bytes());
        body.push(0xff); // 余剰バイト

        assert!(matches!(
            parse_parse_body(&body),
            Err(BodyError::TrailingOrTruncatedBytes)
        ));
    }

    #[test]
    fn parse_parse_body_rejects_truncated_param_oids() {
        let mut body = Vec::new();
        body.extend_from_slice(b"\0");
        body.extend_from_slice(b"SELECT 1\0");
        body.extend_from_slice(&1i16.to_be_bytes()); // 1 件宣言だが OID 本体なし

        assert!(matches!(
            parse_parse_body(&body),
            Err(BodyError::TrailingOrTruncatedBytes)
        ));
    }

    #[test]
    fn parse_describe_body_decodes_statement_target() {
        let mut body = Vec::new();
        body.push(b'S');
        body.extend_from_slice(b"stmt1\0");

        let msg = parse_describe_body(&body).expect("valid Describe body");
        assert_eq!(msg.target, TargetKind::Statement);
        assert_eq!(msg.name, "stmt1");
    }

    #[test]
    fn parse_describe_body_decodes_portal_target() {
        let mut body = Vec::new();
        body.push(b'P');
        body.extend_from_slice(b"\0");

        let msg = parse_describe_body(&body).expect("valid Describe body");
        assert_eq!(msg.target, TargetKind::Portal);
    }

    #[test]
    fn parse_describe_body_rejects_invalid_kind() {
        let mut body = Vec::new();
        body.push(b'X');
        body.extend_from_slice(b"\0");

        assert!(matches!(
            parse_describe_body(&body),
            Err(BodyError::InvalidTargetKind)
        ));
    }

    #[test]
    fn parse_describe_body_rejects_trailing_bytes() {
        let mut body = Vec::new();
        body.push(b'S');
        body.extend_from_slice(b"stmt1\0");
        body.push(0xff);

        assert!(matches!(
            parse_describe_body(&body),
            Err(BodyError::TrailingOrTruncatedBytes)
        ));
    }

    #[test]
    fn parse_close_body_decodes_statement_and_portal() {
        let mut body = Vec::new();
        body.push(b'S');
        body.extend_from_slice(b"stmt1\0");
        let msg = parse_close_body(&body).expect("valid Close body");
        assert_eq!(msg.target, TargetKind::Statement);
        assert_eq!(msg.name, "stmt1");

        let mut body = Vec::new();
        body.push(b'P');
        body.extend_from_slice(b"portal1\0");
        let msg = parse_close_body(&body).expect("valid Close body");
        assert_eq!(msg.target, TargetKind::Portal);
        assert_eq!(msg.name, "portal1");
    }

    #[test]
    fn parse_execute_body_decodes_portal_and_max_rows() {
        let mut body = Vec::new();
        body.extend_from_slice(b"portal1\0");
        body.extend_from_slice(&5i32.to_be_bytes());
        let msg = parse_execute_body(&body).expect("valid Execute body");
        assert_eq!(msg.portal_name, "portal1");
        assert_eq!(msg.max_rows, 5);
    }

    #[test]
    fn parse_execute_body_accepts_zero_max_rows_as_unbounded() {
        let mut body = Vec::new();
        body.extend_from_slice(b"portal1\0");
        body.extend_from_slice(&0i32.to_be_bytes());
        let msg = parse_execute_body(&body).expect("max_rows=0 means unbounded fetch");
        assert_eq!(msg.max_rows, 0);
    }

    #[test]
    fn parse_execute_body_rejects_negative_max_rows() {
        // untrusted wire 入力の負値 `max_rows` を `as usize` へキャストすると
        // 巨大値化し「無制限取得（0 専用の意味）」を僭称してしまうため、
        // fail-closed に拒否することを固定する。
        let mut body = Vec::new();
        body.extend_from_slice(b"portal1\0");
        body.extend_from_slice(&(-1i32).to_be_bytes());
        assert!(matches!(
            parse_execute_body(&body),
            Err(BodyError::NegativeCount)
        ));
    }

    #[test]
    fn parse_execute_body_rejects_trailing_bytes() {
        let mut body = Vec::new();
        body.extend_from_slice(b"\0");
        body.extend_from_slice(&0i32.to_be_bytes());
        body.push(0xff);
        assert!(matches!(
            parse_execute_body(&body),
            Err(BodyError::TrailingOrTruncatedBytes)
        ));
    }

    #[test]
    fn parse_bind_body_decodes_minimal_message() {
        let mut body = Vec::new();
        body.extend_from_slice(b"\0"); // portal name
        body.extend_from_slice(b"\0"); // statement name
        body.extend_from_slice(&0i16.to_be_bytes()); // param format code count
        body.extend_from_slice(&0i16.to_be_bytes()); // param count
        body.extend_from_slice(&0i16.to_be_bytes()); // result format code count

        let msg = parse_bind_body(&body).expect("valid Bind body");
        assert_eq!(msg.portal_name, "");
        assert_eq!(msg.statement_name, "");
        assert!(msg.param_format_codes.is_empty());
        assert!(msg.param_values.is_empty());
        assert!(msg.result_format_codes.is_empty());
    }

    #[test]
    fn parse_bind_body_decodes_null_and_non_null_params() {
        let mut body = Vec::new();
        body.extend_from_slice(b"p\0");
        body.extend_from_slice(b"s\0");
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&2i16.to_be_bytes()); // 2 params
        body.extend_from_slice(&(-1i32).to_be_bytes()); // NULL
        body.extend_from_slice(&3i32.to_be_bytes());
        body.extend_from_slice(b"abc");
        body.extend_from_slice(&0i16.to_be_bytes());

        let msg = parse_bind_body(&body).expect("valid Bind body");
        assert_eq!(msg.param_values, vec![None, Some(b"abc".to_vec())]);
    }

    #[test]
    fn parse_bind_body_rejects_negative_param_value_length() {
        let mut body = Vec::new();
        body.extend_from_slice(b"\0");
        body.extend_from_slice(b"\0");
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&1i16.to_be_bytes());
        body.extend_from_slice(&(-2i32).to_be_bytes()); // -1 以外の負値は不正

        assert!(matches!(
            parse_bind_body(&body),
            Err(BodyError::NegativeCount)
        ));
    }

    #[test]
    fn parse_bind_body_rejects_value_length_exceeding_body() {
        let mut body = Vec::new();
        body.extend_from_slice(b"\0");
        body.extend_from_slice(b"\0");
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&1i16.to_be_bytes());
        body.extend_from_slice(&100i32.to_be_bytes()); // 宣言長に対し本体が無い

        assert!(matches!(
            parse_bind_body(&body),
            Err(BodyError::TrailingOrTruncatedBytes)
        ));
    }

    #[test]
    fn parse_bind_body_rejects_trailing_bytes() {
        let mut body = Vec::new();
        body.extend_from_slice(b"\0");
        body.extend_from_slice(b"\0");
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
        body.push(0xff);

        assert!(matches!(
            parse_bind_body(&body),
            Err(BodyError::TrailingOrTruncatedBytes)
        ));
    }

    #[test]
    fn validate_format_codes_accepts_zero_one_or_target_count() {
        assert!(validate_format_codes(&[], 5).is_ok());
        assert!(validate_format_codes(&[0], 5).is_ok());
        assert!(validate_format_codes(&[0, 0, 0, 0, 0], 5).is_ok());
    }

    #[test]
    fn validate_format_codes_rejects_mismatched_count() {
        assert!(matches!(
            validate_format_codes(&[0, 0], 5),
            Err(HandlerError::FormatCodeCountMismatch)
        ));
    }

    #[test]
    fn validate_format_codes_accepts_binary_and_rejects_unknown_codes() {
        // binary（1）のスロット別受理可否は Bind 本体が `ParamSlot` で判定する。
        assert!(validate_format_codes(&[1], 1).is_ok());
        assert!(matches!(
            validate_format_codes(&[2], 1),
            Err(HandlerError::InvalidParamFormatCode)
        ));
        assert!(matches!(
            validate_format_codes(&[0, -1], 2),
            Err(HandlerError::InvalidParamFormatCode)
        ));
    }

    /// Issue #2454（WIRE-25 ポインタ）: 件数上限は構築時の値に従い、無名は数えない。
    #[test]
    fn store_honors_configured_named_limit() {
        let mut store = PreparedStatementStore::with_max_named(2);
        for name in ["a", "b"] {
            store
                .insert(name.to_string(), 1, PreparedStatement::Empty)
                .expect("within configured limit");
        }
        store
            .insert(String::new(), 1, PreparedStatement::Empty)
            .expect("anonymous is not counted");
        let result = store.insert("c".to_string(), 1, PreparedStatement::Empty);
        assert!(matches!(result, Err(StoreError::TooManyStatements)));
        let state = ExtendedQueryState::with_session_limits(crate::limits::SessionLimits {
            max_prepared_statements: 1,
        });
        assert_eq!(state.statements.max_named, 1);
    }

    #[test]
    fn store_rejects_name_too_long() {
        let mut store = PreparedStatementStore::new();
        let long_name = "a".repeat(MAX_STATEMENT_NAME_LEN + 1);
        let result = store.insert(long_name, 10, PreparedStatement::Empty);
        assert!(matches!(result, Err(StoreError::NameTooLong)));
    }

    #[test]
    fn store_rejects_duplicate_named_statement() {
        let mut store = PreparedStatementStore::new();
        store
            .insert("stmt1".to_string(), 10, PreparedStatement::Empty)
            .expect("first insert succeeds");
        let result = store.insert("stmt1".to_string(), 10, PreparedStatement::Empty);
        assert!(matches!(result, Err(StoreError::DuplicateName)));
    }

    #[test]
    fn store_allows_repeated_anonymous_inserts_without_counting_toward_limit() {
        let mut store = PreparedStatementStore::new();
        for _ in 0..(MAX_PREPARED_STATEMENTS_PER_SESSION * 2) {
            store
                .insert(String::new(), 10, PreparedStatement::Empty)
                .expect("anonymous insert always succeeds within byte budget");
        }
        assert_eq!(store.statements.len(), 1);
    }

    #[test]
    fn store_rejects_too_many_named_statements() {
        let mut store = PreparedStatementStore::new();
        for i in 0..MAX_PREPARED_STATEMENTS_PER_SESSION {
            store
                .insert(format!("stmt{i}"), 10, PreparedStatement::Empty)
                .expect("insert within limit succeeds");
        }
        let result = store.insert(
            format!("stmt{MAX_PREPARED_STATEMENTS_PER_SESSION}"),
            10,
            PreparedStatement::Empty,
        );
        assert!(matches!(result, Err(StoreError::TooManyStatements)));
    }

    /// 無名 statement が先に存在していても、名前付き statement は規定の
    /// `MAX_PREPARED_STATEMENTS_PER_SESSION` 件をすべて保持できる（無名エントリを件数上限へ
    /// 誤って算入しない）。
    #[test]
    fn store_allows_full_named_quota_alongside_anonymous_statement() {
        let mut store = PreparedStatementStore::new();
        store
            .insert(String::new(), 10, PreparedStatement::Empty)
            .expect("anonymous insert succeeds");
        for i in 0..MAX_PREPARED_STATEMENTS_PER_SESSION {
            store
                .insert(format!("stmt{i}"), 10, PreparedStatement::Empty)
                .expect("named insert within limit succeeds despite anonymous entry present");
        }
        let result = store.insert(
            format!("stmt{MAX_PREPARED_STATEMENTS_PER_SESSION}"),
            10,
            PreparedStatement::Empty,
        );
        assert!(matches!(result, Err(StoreError::TooManyStatements)));
    }

    #[test]
    fn store_rejects_total_bytes_exceeded() {
        let mut store = PreparedStatementStore::new();
        let result = store.insert(
            "big".to_string(),
            MAX_PREPARED_SQL_BYTES_PER_SESSION + 1,
            PreparedStatement::Empty,
        );
        assert!(matches!(result, Err(StoreError::TotalBytesExceeded)));
    }

    #[test]
    fn store_remove_clears_entry_and_byte_accounting() {
        let mut store = PreparedStatementStore::new();
        store
            .insert("stmt1".to_string(), 100, PreparedStatement::Empty)
            .expect("insert succeeds");
        store.remove("stmt1");
        assert!(store.get("stmt1").is_none());
        // 累計バイト数が正しく戻っていることを、上限ぎりぎりの別ステートメント
        // が挿入できることで確認する。
        store
            .insert(
                "stmt2".to_string(),
                MAX_PREPARED_SQL_BYTES_PER_SESSION,
                PreparedStatement::Empty,
            )
            .expect("insert succeeds after removal frees the byte budget");
    }

    #[test]
    fn describe_portal_rejection_depends_only_on_result_columns() {
        let mut p = portal_with_bound_bytes(0);
        p.columns = None;
        assert!(!describe_portal_rejected_while_failed(&p));
        p.columns = Some(Vec::new());
        assert!(describe_portal_rejected_while_failed(&p));
        assert!(!describe_statement_rejected_while_failed(
            &PreparedStatement::Empty
        ));
    }

    #[test]
    fn store_remove_of_unknown_name_is_a_no_op() {
        let mut store = PreparedStatementStore::new();
        store.remove("does-not-exist");
    }

    #[derive(Default)]
    struct Recorder {
        closed: Vec<u64>,
        pending: Vec<(u64, bool)>,
    }

    impl RetainedCursorSink for Recorder {
        fn close_abandoned(&mut self, id: u64) {
            self.closed.push(id);
        }
        fn set_pending(&mut self, id: u64, pending: bool) {
            self.pending.push((id, pending));
        }
    }

    fn suspended_state(rows: usize) -> PortalState {
        let frames = (0..rows)
            .map(|i| {
                (
                    engine::sql::exec::ResultRow {
                        id: i as u64,
                        score: 0.0,
                        cells: Vec::new(),
                    },
                    1,
                )
            })
            .collect();
        PortalState::Suspended(PortalRows {
            frames,
            columns: Vec::new(),
            columns_bytes: 0,
            shape: crate::simple_query::TagShape::Dynamic("SELECT"),
            committed: false,
        })
    }

    fn test_ctx() -> engine::policy::PolicyContext {
        engine::policy::PolicyContext::new("tenant-a").expect("valid tenant id")
    }

    fn bound_portal(id: Option<u64>, state: PortalState) -> Portal {
        let mut p = portal_with_bound_bytes(0);
        p.cursor_binding = id.map(|cursor_id| CursorBinding {
            cursor_name: "c".into(),
            txn_generation: Some(1),
            cursor_id,
            hold: true,
        });
        p.bound_txn_generation = Some(1);
        p.state = state;
        p
    }

    /// 保持行のある portal だけが束縛 id を閉じ、それ以外の状態・束縛なしは閉じない。
    fn releasing_cases() -> Vec<(Portal, bool)> {
        vec![
            (bound_portal(Some(1), suspended_state(2)), true),
            (bound_portal(Some(2), suspended_state(0)), false),
            (bound_portal(Some(3), PortalState::Ready), false),
            (
                bound_portal(
                    Some(4),
                    PortalState::Done {
                        tag: "SELECT 1".into(),
                    },
                ),
                false,
            ),
            (bound_portal(Some(5), PortalState::Failed), false),
            (bound_portal(None, suspended_state(2)), false),
        ]
    }

    #[test]
    fn state_change_does_not_clear_another_portals_pending_mark() {
        let mut rec = Recorder::default();
        let mut p1 = bound_portal(Some(1), suspended_state(0));
        set_state(&mut p1, suspended_state(0), &mut rec);
        set_state(
            &mut p1,
            PortalState::Done {
                tag: "FETCH 0".into(),
            },
            &mut rec,
        );
        assert!(
            rec.pending.is_empty(),
            "no-rows portal must not touch the mark"
        );
        let mut p2 = bound_portal(Some(1), suspended_state(2));
        set_state(
            &mut p2,
            PortalState::Done {
                tag: "FETCH 2".into(),
            },
            &mut rec,
        );
        assert_eq!(rec.pending, vec![(1, false)]);
    }

    #[test]
    fn release_closes_only_portals_with_unsent_rows() {
        for (portal, expect) in releasing_cases() {
            let mut rec = Recorder::default();
            release_portal(&portal, &mut rec);
            assert_eq!(!rec.closed.is_empty(), expect);
        }
    }

    #[test]
    fn every_discard_path_releases_unsent_rows() {
        let build = || {
            let mut store = PortalStore::new();
            let mut rec = Recorder::default();
            for (i, (mut p, _)) in releasing_cases().into_iter().enumerate() {
                p.source_statement = "s".into();
                p.survived_sync = true;
                store.insert(format!("p{i}"), p, &mut rec).unwrap();
            }
            store
        };
        let expected = vec![1u64];
        let mut rec = Recorder::default();
        build().clear_all(&mut rec);
        assert_eq!(rec.closed, expected);
        let mut rec = Recorder::default();
        build().remove_all_for_statement("s", &mut rec);
        assert_eq!(rec.closed, expected);
        let mut rec = Recorder::default();
        build().retain_named_for_generation(2, &mut rec);
        assert_eq!(rec.closed, expected);
        let mut rec = Recorder::default();
        build().discard_retained_outside_generation(None, &mut rec);
        assert_eq!(rec.closed, expected);
        let mut rec = Recorder::default();
        build().remove("p0", &mut rec);
        assert_eq!(rec.closed, expected);
        let mut rec = Recorder::default();
        build().remove("p1", &mut rec);
        assert!(rec.closed.is_empty());
    }

    #[test]
    fn anonymous_paths_release_unsent_rows() {
        let mut store = PortalStore::new();
        let mut rec = Recorder::default();
        store
            .insert(
                String::new(),
                bound_portal(Some(7), suspended_state(1)),
                &mut rec,
            )
            .unwrap();
        store
            .insert(
                String::new(),
                bound_portal(Some(8), suspended_state(1)),
                &mut rec,
            )
            .unwrap();
        assert_eq!(rec.closed, vec![7], "replacement releases the old portal");
        store.remove_anonymous(&mut rec);
        assert_eq!(rec.closed, vec![7, 8]);
        store
            .insert(
                String::new(),
                bound_portal(Some(9), suspended_state(1)),
                &mut rec,
            )
            .unwrap();
        store.retain_named_for_generation(1, &mut rec);
        assert_eq!(rec.closed, vec![7, 8, 9], "anonymous never survives Sync");
    }

    #[test]
    fn set_state_closes_on_failed_and_toggles_mark() {
        let mut rec = Recorder::default();
        let mut p = bound_portal(Some(1), PortalState::Failed);
        set_state(&mut p, suspended_state(2), &mut rec);
        assert_eq!(rec.pending, vec![(1, true)]);
        set_state(&mut p, suspended_state(0), &mut rec);
        assert_eq!(rec.pending.last(), Some(&(1, false)));
        assert!(rec.closed.is_empty());
        set_state(&mut p, suspended_state(2), &mut rec);
        set_state(&mut p, PortalState::Failed, &mut rec);
        assert_eq!(rec.closed, vec![1]);
        let mut done = bound_portal(Some(2), suspended_state(1));
        set_state(
            &mut done,
            PortalState::Done {
                tag: "SELECT 0".into(),
            },
            &mut rec,
        );
        assert_eq!(rec.closed, vec![1], "Done is not an abandonment");
        assert_eq!(rec.pending.last(), Some(&(2, false)));
    }

    /// 終わった Tx の保持行つき `WITH HOLD` portal だけを失効させ、閉鎖を `PortalStore` の 1 か所から出すことを確かめる。
    #[test]
    fn expire_unsent_rows_targets_only_ended_hold_portals_with_rows() {
        let mut rec = Recorder::default();
        let mut store = PortalStore::new();
        let mut ended = bound_portal(Some(1), suspended_state(2));
        ended.bound_txn_generation = Some(1);
        let mut same_gen = bound_portal(Some(2), suspended_state(2));
        same_gen.bound_txn_generation = Some(3);
        let mut no_rows = bound_portal(Some(3), suspended_state(0));
        no_rows.bound_txn_generation = Some(1);
        let mut idle_bound = bound_portal(Some(4), suspended_state(2));
        idle_bound.bound_txn_generation = None;
        let mut survived = bound_portal(Some(5), suspended_state(2));
        survived.survived_sync = true;
        let mut without_hold = bound_portal(Some(6), suspended_state(2));
        if let Some(b) = without_hold.cursor_binding.as_mut() {
            b.hold = false;
        }
        let no_binding = bound_portal(None, suspended_state(2));
        for (n, p) in [
            ("ended", ended),
            ("same", same_gen),
            ("norows", no_rows),
            ("idle", idle_bound),
            ("survived", survived),
            ("nohold", without_hold),
            ("nobinding", no_binding),
        ] {
            store.portals.insert(n.into(), p);
        }
        store.expire_unsent_rows_of_ended_txn(Some(3), &mut rec);
        assert_eq!(rec.closed, vec![1]);
        let expired = |n: &str| {
            store
                .portals
                .get(n)
                .is_some_and(|p| matches!(p.state, PortalState::Expired))
        };
        assert!(expired("ended"));
        for n in ["same", "norows", "idle", "survived", "nohold", "nobinding"] {
            assert!(!expired(n), "{n}");
        }
        // 新しい BEGIN の世代でも、終わった Tx の portal は失効する。
        let mut rec2 = Recorder::default();
        store.expire_unsent_rows_of_ended_txn(None, &mut rec2);
        assert_eq!(rec2.closed, vec![2]);
        // 失効済みの portal を後で捨てても二重に閉じない。
        let mut rec3 = Recorder::default();
        store.clear_all(&mut rec3);
        assert!(!rec3.closed.contains(&1) && !rec3.closed.contains(&2));
    }

    /// 保持行を手放す経路が入口の関数を迂回していないことを、ソースの形で固定する（書き忘れを CI で止める）。
    #[test]
    fn portal_state_and_store_mutations_go_through_entry_points() {
        let text = include_str!("extended_query.rs");
        let prod = text
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .expect("prod");
        let assignments = prod.matches(".state = ").count();
        assert_eq!(
            assignments, 1,
            "portal.state must only be assigned in set_state"
        );
        let start = prod.find("impl PortalStore {").expect("impl");
        let end = prod
            .find("pub(crate) struct ExtendedQueryState")
            .expect("end");
        for chunk in prod[start..end].split("\n    fn ") {
            let mutates = [
                "self.portals.remove(",
                "self.portals.clear(",
                "self.portals.retain(",
                "self.portals.insert(",
                "self.portals.drain(",
            ]
            .iter()
            .any(|m| chunk.contains(m));
            if mutates {
                assert!(
                    chunk.contains("release_portal("),
                    "bypass: {}",
                    &chunk[..chunk.len().min(60)]
                );
            }
        }
        for chunk in prod[start..end].split("\n    fn ") {
            if chunk.contains("self.portals.values_mut(")
                || chunk.contains("self.portals.iter_mut(")
            {
                assert!(
                    chunk.contains("set_state(") || chunk.contains("release_portal("),
                    "bypass: {}",
                    &chunk[..chunk.len().min(60)]
                );
            }
        }
    }

    fn portal_with_bound_bytes(bound_bytes: usize) -> Portal {
        Portal {
            source_statement: String::new(),
            deallocate_epoch: 0,
            prepared_snapshot: None,
            relation_identity: Default::default(),
            body: PortalBody::Empty,
            columns: None,
            result_formats: Vec::new(),
            state: PortalState::Ready,
            cursor_binding: None,
            bound_txn_generation: None,
            survived_sync: false,
            bound_bytes,
        }
    }

    #[test]
    fn portal_store_enforces_bound_bytes_limit_and_replacement_credit() {
        let mut store = PortalStore::new();
        let half = MAX_BOUND_PARAM_BYTES_PER_SESSION / 2;
        store
            .insert(
                "a".to_string(),
                portal_with_bound_bytes(half),
                &mut Recorder::default(),
            )
            .expect("first fits");
        store
            .insert(
                "b".to_string(),
                portal_with_bound_bytes(half),
                &mut Recorder::default(),
            )
            .expect("second fills the limit exactly");
        // 上限超過は拒否される。
        assert!(matches!(
            store.insert(
                "c".to_string(),
                portal_with_bound_bytes(1),
                &mut Recorder::default()
            ),
            Err(PortalStoreError::BoundBytesExceeded)
        ));
        // 無名 portal は同名置換のため、既存の無名分を差し引いて判定する。
        store
            .insert(
                String::new(),
                portal_with_bound_bytes(0),
                &mut Recorder::default(),
            )
            .expect("zero bytes fits at the limit");
        assert!(matches!(
            store.insert(
                String::new(),
                portal_with_bound_bytes(1),
                &mut Recorder::default()
            ),
            Err(PortalStoreError::BoundBytesExceeded)
        ));
        // 除去後は再び受理される。
        store.remove("a", &mut Recorder::default());
        store
            .insert(
                "c".to_string(),
                portal_with_bound_bytes(half),
                &mut Recorder::default(),
            )
            .expect("credit returns after removal");
        store.clear_all(&mut Recorder::default());
        store
            .insert(
                "d".to_string(),
                portal_with_bound_bytes(MAX_BOUND_PARAM_BYTES_PER_SESSION),
                &mut Recorder::default(),
            )
            .expect("credit returns after clear_all");
    }

    /// WIRE-12 ポインタ（Issue #2436）: `Declared` スロットに宣言 OID が無い（短い・0）
    /// 不整合は 0 公告にせず fail-closed で拒否する。
    #[test]
    fn build_param_slots_rejects_declared_slot_without_declared_oid() {
        use engine::sql::params::DeclaredParamType as D;
        let path = std::env::temp_dir().join(format!(
            "fandhe-ext-declared-oid-{}-{:?}.redb",
            std::process::id(),
            std::thread::current().id()
        ));
        let storage = engine::storage::Storage::open(&path).expect("open storage");
        let engine = EngineCore::from_storage(storage, Box::new(engine::kernel::CpuScalarProvider));
        let ctx = engine::policy::PolicyContext::with_visibilities(
            "sys",
            [
                engine::storage::Visibility::Public,
                engine::storage::Visibility::Private,
            ],
        )
        .expect("valid tenant");
        let mut session = SessionState::default();
        session.allow_ddl();
        engine
            .execute_sql_in_session(&ctx, &mut session, "CREATE TABLE docs (n INTEGER)")
            .expect("create table");
        let prepared = engine
            .parse_sql_prepared_with_declared(
                "UPDATE docs SET n = $1 + $2 WHERE id = 1 USING OPERATION_ID 'op-1'",
                &[Some(D::Int4), Some(D::Int4)],
            )
            .expect("prepare");
        assert!(matches!(
            prepared.param_types(),
            [
                PreparedParamType::Declared(_),
                PreparedParamType::Declared(_)
            ]
        ));
        assert!(build_param_slots(&prepared, &[]).is_err());
        assert!(build_param_slots(&prepared, &[23]).is_err());
        assert!(build_param_slots(&prepared, &[0, 23]).is_err());
        assert!(build_param_slots(&prepared, &[UNKNOWN_OID, 23]).is_err());
        let Ok(slots) = build_param_slots(&prepared, &[23, 23]) else {
            panic!("declared oid present must succeed");
        };
        assert_eq!(slots[0].oid, 23);
        drop(engine);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn declared_oid_maps_to_declared_param_type() {
        use engine::sql::params::DeclaredParamType as D;
        assert_eq!(declared_param_type_for_oid(0), Ok(None));
        assert_eq!(declared_param_type_for_oid(UNKNOWN_OID), Ok(None));
        assert_eq!(declared_param_type_for_oid(25), Ok(Some(D::Text)));
        assert_eq!(declared_param_type_for_oid(23), Ok(Some(D::Int4)));
        assert_eq!(declared_param_type_for_oid(1700), Ok(Some(D::Numeric)));
        // 持たない型は Issue #2438 で推論から拒否（`0A000`）へ変更された。
        // 配列 OID（`_int2`=1005・`_time`=1183・`_timestamptz`=1185 は Issue #3230・#3232・#3233 で公告するが、宣言は従来どおり拒否のまま）。
        for oid in [99_999, -5, -1, i32::MIN, 1005, 1007, 1183, 1185, 1187, 1561] {
            assert_eq!(
                declared_param_type_for_oid(oid),
                Err(UnsupportedOid),
                "{oid}"
            );
        }
    }

    #[test]
    fn unsupported_param_type_is_feature_not_supported() {
        let e = HandlerError::UnsupportedParamType { index: 2 };
        assert!(matches!(e.error_class(), ErrorClass::FeatureNotSupported));
        assert!(e.message().contains("$2"));
    }

    #[test]
    fn binary_param_kind_declared_arms() {
        use engine::sql::params::DeclaredParamType as D;
        let kind = |d: D| binary_param_kind(&PreparedParamType::Declared(d), 0, 0);
        assert!(matches!(kind(D::Int2), BinaryParam::Int2));
        assert!(matches!(kind(D::Int4), BinaryParam::Int4));
        assert!(matches!(kind(D::Int8), BinaryParam::Int8));
        assert!(matches!(kind(D::Float4), BinaryParam::Float4));
        assert!(matches!(kind(D::Float8), BinaryParam::Float8));
        assert!(matches!(kind(D::Bool), BinaryParam::Bool));
        assert!(matches!(kind(D::Bytea), BinaryParam::Bytea));
        assert!(matches!(kind(D::Uuid), BinaryParam::Uuid));
        assert!(matches!(kind(D::Time), BinaryParam::Time));
        assert!(matches!(kind(D::TimestampTz), BinaryParam::TimestampTz));
        assert!(matches!(kind(D::Interval), BinaryParam::Interval));
        for d in [D::Text, D::Varchar, D::Bpchar] {
            assert!(matches!(kind(d), BinaryParam::Utf8Identity));
        }
        for d in [D::Numeric, D::Date, D::Timestamp, D::Json, D::Jsonb] {
            assert!(matches!(kind(d), BinaryParam::Unsupported));
        }
    }

    #[test]
    fn decode_declared_oids_reads_big_endian_pairs() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&25i32.to_be_bytes());
        bytes.extend_from_slice(&1043i32.to_be_bytes());
        assert_eq!(decode_declared_oids(&bytes), vec![25, 1043]);
    }

    #[test]
    fn portal_store_rejects_too_many_named_portals() {
        let mut store = PortalStore::new();
        for i in 0..MAX_PORTALS_PER_SESSION {
            store
                .insert(
                    format!("p{i}"),
                    Portal {
                        source_statement: String::new(),
                        deallocate_epoch: 0,
                        prepared_snapshot: None,
                        relation_identity: Default::default(),
                        body: PortalBody::Empty,
                        columns: None,
                        result_formats: Vec::new(),
                        state: PortalState::Ready,
                        cursor_binding: None,
                        bound_txn_generation: None,
                        survived_sync: false,
                        bound_bytes: 0,
                    },
                    &mut Recorder::default(),
                )
                .expect("insert within limit succeeds");
        }
        let result = store.insert(
            format!("p{MAX_PORTALS_PER_SESSION}"),
            Portal {
                source_statement: String::new(),
                deallocate_epoch: 0,
                prepared_snapshot: None,
                relation_identity: Default::default(),
                body: PortalBody::Empty,
                columns: None,
                result_formats: Vec::new(),
                state: PortalState::Ready,
                cursor_binding: None,
                bound_txn_generation: None,
                survived_sync: false,
                bound_bytes: 0,
            },
            &mut Recorder::default(),
        );
        assert!(matches!(result, Err(PortalStoreError::TooManyPortals)));
    }

    #[test]
    fn portal_store_remove_anonymous_only_removes_unnamed() {
        let mut store = PortalStore::new();
        store
            .insert(
                String::new(),
                Portal {
                    source_statement: String::new(),
                    deallocate_epoch: 0,
                    prepared_snapshot: None,
                    relation_identity: Default::default(),
                    body: PortalBody::Empty,
                    columns: None,
                    result_formats: Vec::new(),
                    state: PortalState::Ready,
                    cursor_binding: None,
                    bound_txn_generation: None,
                    survived_sync: false,
                    bound_bytes: 0,
                },
                &mut Recorder::default(),
            )
            .expect("insert succeeds");
        store
            .insert(
                "named".to_string(),
                Portal {
                    source_statement: String::new(),
                    deallocate_epoch: 0,
                    prepared_snapshot: None,
                    relation_identity: Default::default(),
                    body: PortalBody::Empty,
                    columns: None,
                    result_formats: Vec::new(),
                    state: PortalState::Ready,
                    cursor_binding: None,
                    bound_txn_generation: None,
                    survived_sync: false,
                    bound_bytes: 0,
                },
                &mut Recorder::default(),
            )
            .expect("insert succeeds");

        store.remove_anonymous(&mut Recorder::default());
        assert!(store.get("").is_none());
        assert!(store.get("named").is_some());
    }

    #[test]
    fn portal_store_remove_all_for_statement_closes_derived_portals_only() {
        let mut store = PortalStore::new();
        store
            .insert(
                "p1".to_string(),
                Portal {
                    source_statement: "stmt1".to_string(),
                    deallocate_epoch: 0,
                    prepared_snapshot: None,
                    relation_identity: Default::default(),
                    body: PortalBody::Empty,
                    columns: None,
                    result_formats: Vec::new(),
                    state: PortalState::Ready,
                    cursor_binding: None,
                    bound_txn_generation: None,
                    survived_sync: false,
                    bound_bytes: 0,
                },
                &mut Recorder::default(),
            )
            .expect("insert succeeds");
        store
            .insert(
                "p2".to_string(),
                Portal {
                    source_statement: "stmt2".to_string(),
                    deallocate_epoch: 0,
                    prepared_snapshot: None,
                    relation_identity: Default::default(),
                    body: PortalBody::Empty,
                    columns: None,
                    result_formats: Vec::new(),
                    state: PortalState::Ready,
                    cursor_binding: None,
                    bound_txn_generation: None,
                    survived_sync: false,
                    bound_bytes: 0,
                },
                &mut Recorder::default(),
            )
            .expect("insert succeeds");

        store.remove_all_for_statement("stmt1", &mut Recorder::default());
        assert!(store.get("p1").is_none());
        assert!(store.get("p2").is_some());
    }

    fn portal_bound_at(generation: Option<u64>, survived_sync: bool) -> Portal {
        Portal {
            source_statement: String::new(),
            deallocate_epoch: 0,
            prepared_snapshot: None,
            relation_identity: Default::default(),
            body: PortalBody::Empty,
            columns: None,
            result_formats: Vec::new(),
            state: PortalState::Ready,
            cursor_binding: None,
            bound_txn_generation: generation,
            survived_sync,
            bound_bytes: 0,
        }
    }

    #[test]
    fn portal_store_retain_named_for_generation_keeps_only_same_generation_named() {
        let mut store = PortalStore::new();
        for (name, generation) in [
            ("", Some(7)),
            ("same", Some(7)),
            ("other", Some(6)),
            ("none", None),
        ] {
            store
                .insert(
                    name.to_string(),
                    portal_bound_at(generation, false),
                    &mut Recorder::default(),
                )
                .expect("insert succeeds");
        }

        store.retain_named_for_generation(7, &mut Recorder::default());
        assert!(store.get("").is_none());
        assert!(store.get("other").is_none());
        assert!(store.get("none").is_none());
        assert!(store.get("same").is_some_and(|p| p.survived_sync));
    }

    #[test]
    fn portal_store_discard_retained_only_touches_survivors_of_other_generation() {
        let mut store = PortalStore::new();
        for (name, generation, survived) in [
            ("fresh_other", Some(6), false),
            ("kept_same", Some(7), true),
            ("kept_stale", Some(6), true),
            ("kept_none", None, true),
        ] {
            store
                .insert(
                    name.to_string(),
                    portal_bound_at(generation, survived),
                    &mut Recorder::default(),
                )
                .expect("insert succeeds");
        }

        store.discard_retained_outside_generation(Some(7), &mut Recorder::default());
        assert!(store.get("fresh_other").is_some());
        assert!(store.get("kept_same").is_some());
        assert!(store.get("kept_stale").is_none());
        assert!(store.get("kept_none").is_none());

        store.discard_retained_outside_generation(None, &mut Recorder::default());
        assert!(store.get("kept_same").is_none());
        assert!(store.get("fresh_other").is_some());
    }

    /// NUMERIC スロットと `id` スロットは実効 OID 1700 のみ numeric バイナリを受理する
    /// （WIRE-26・Issue #2443）。互換表外の宣言 OID は fail-closed。
    #[test]
    fn binary_param_kind_numeric_and_id_slots() {
        use engine::catalog::ColumnType;
        let num = PreparedParamType::Column(ColumnMeta::Scalar {
            name: "p".to_string(),
            ty: ColumnType::Numeric {
                precision: 5,
                scale: 2,
            },
        });
        for declared in [0, 1700] {
            assert_eq!(
                binary_param_kind(&num, declared, 1700),
                BinaryParam::Numeric
            );
        }
        for declared in [20, 23, 25, 701] {
            assert_eq!(
                binary_param_kind(&num, declared, declared),
                BinaryParam::Unsupported
            );
        }
        let id = PreparedParamType::Column(ColumnMeta::Id);
        for declared in [0, 1700] {
            assert_eq!(binary_param_kind(&id, declared, 1700), BinaryParam::Numeric);
        }
        assert_eq!(binary_param_kind(&id, 20, 20), BinaryParam::Int8);
        assert_eq!(binary_param_kind(&id, 23, 23), BinaryParam::Int4);
    }

    /// CHAR(n) スロットは宣言 OID 0・25・1043・1042 のバイナリを UTF-8 恒等で受理し、
    /// text／varchar スロットでの宣言 1042 は fail-closed（Issue #1565）。
    #[test]
    fn binary_param_kind_bpchar_slot_accepts_1042_but_text_slot_does_not() {
        use engine::catalog::ColumnType;
        let slot = |ty: ColumnType| {
            PreparedParamType::Column(ColumnMeta::Scalar {
                name: "c".to_string(),
                ty,
            })
        };
        let is_utf8 = |k: BinaryParam| matches!(k, BinaryParam::Utf8Identity);
        let bp = slot(ColumnType::Bpchar(5));
        for declared in [0, 25, 1043, 1042] {
            assert!(
                is_utf8(binary_param_kind(&bp, declared, 1042)),
                "{declared}"
            );
        }
        assert!(!is_utf8(binary_param_kind(&bp, 23, 23)));
        for ty in [ColumnType::Text, ColumnType::Varchar(Some(5))] {
            let sl = slot(ty);
            assert!(!is_utf8(binary_param_kind(&sl, 1042, 1042)));
            assert!(is_utf8(binary_param_kind(&sl, 1043, 1043)));
        }
    }

    /// 書き込みが常に失敗する `WireStream`。
    struct FailingStream;

    impl std::io::Read for FailingStream {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Ok(0)
        }
    }

    impl std::io::Write for FailingStream {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("write failed"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("flush failed"))
        }
    }

    impl WireStream for FailingStream {
        fn read_timeout(&self) -> std::io::Result<Option<std::time::Duration>> {
            Ok(None)
        }
        fn set_read_timeout(&mut self, _: Option<std::time::Duration>) -> std::io::Result<()> {
            Ok(())
        }
        fn set_write_timeout(&mut self, _: Option<std::time::Duration>) -> std::io::Result<()> {
            Ok(())
        }
        fn shutdown_both(&mut self) -> std::io::Result<()> {
            Ok(())
        }
        fn shutdown_write(&mut self) -> std::io::Result<()> {
            Ok(())
        }
        fn emergency_channel(&self) -> Option<std::net::TcpStream> {
            None
        }
        fn graceful_close(&mut self) {}
    }

    /// 再開の送出ループが失敗した portal は `Failed` になり、次の Execute は欠けた行から再開しない（Issue #4504）。
    #[test]
    fn failed_resume_does_not_continue_from_missing_rows() {
        use engine::kernel::CpuScalarProvider;
        use engine::storage::Storage;
        let path = std::env::temp_dir().join(format!(
            "portal-resume-fail-{}-{:?}.redb",
            std::process::id(),
            std::thread::current().id()
        ));
        let storage = Storage::open(&path).expect("open storage");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        let mut session = engine::sql::mode::SessionState::default();
        let mut txn = engine::sql::transaction::SessionTransaction::new(
            engine::sql::transaction::TransactionLimits::default(),
        );
        let mut state = ExtendedQueryState::new();
        let mut portal = portal_with_bound_bytes(0);
        portal.body = PortalBody::Parsed(Box::new(core.parse_sql("SELECT 1").expect("parse")));
        portal.state = suspended_state(3);
        let mut sink = Recorder::default();
        state
            .portals
            .insert("p".to_string(), portal, &mut sink)
            .map_err(|_| ())
            .expect("insert");

        let first = execute_portal(
            &mut FailingStream,
            &core,
            &test_ctx(),
            &mut session,
            &mut txn,
            &mut state,
            "p",
            2,
        );
        assert!(first.is_err(), "the write failure must surface");

        let mut out: Vec<u8> = Vec::new();
        let second = execute_portal(
            &mut VecStream(&mut out),
            &core,
            &test_ctx(),
            &mut session,
            &mut txn,
            &mut state,
            "p",
            0,
        );
        assert!(matches!(second, Err(HandlerError::PortalFailed)));
        assert!(
            out.is_empty(),
            "no rows may be written after a failed resume"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// 開始済みの区間 Tx が失われていれば、`COMMIT`／`ROLLBACK` は成功にならない（Issue #4540）。
    #[test]
    fn lost_section_tx_is_not_reported_as_success_by_commit_or_rollback() {
        use engine::kernel::CpuScalarProvider;
        use engine::storage::Storage;
        let path = std::env::temp_dir().join(format!(
            "section-lost-{}-{:?}.redb",
            std::process::id(),
            std::thread::current().id()
        ));
        let storage = Storage::open(&path).expect("open storage");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        for sql in ["COMMIT", "ROLLBACK"] {
            let mut session = engine::sql::mode::SessionState::default();
            let mut txn = engine::sql::transaction::SessionTransaction::new(
                engine::sql::transaction::TransactionLimits::default(),
            );
            let mut state = ExtendedQueryState::new();
            state.section = Some(SyncSection {
                start: session.clone(),
                tx_start: Some(session.clone()),
                autocommitted_effect: false,
            });
            let mut portal = portal_with_bound_bytes(0);
            portal.body = PortalBody::Parsed(Box::new(core.parse_sql(sql).expect("parse")));
            portal.state = PortalState::Ready;
            let mut sink = Recorder::default();
            state
                .portals
                .insert("p".to_string(), portal, &mut sink)
                .map_err(|_| ())
                .expect("insert");
            let mut out: Vec<u8> = Vec::new();
            let got = execute_portal(
                &mut VecStream(&mut out),
                &core,
                &test_ctx(),
                &mut session,
                &mut txn,
                &mut state,
                "p",
                0,
            );
            assert!(
                matches!(got, Err(HandlerError::Internal(_))),
                "{sql}: a lost section must be reported as an internal error"
            );
            assert!(state.section.is_none(), "{sql}");
            assert!(out.is_empty(), "{sql}");
        }
        let _ = std::fs::remove_file(&path);
    }

    /// 失敗した区間が Sync まで残っていれば、区間 Tx が未開始でも設定を区間の開始前へ戻す（Issue #4554）。
    #[test]
    fn sync_after_failure_restores_settings_of_a_leftover_section() {
        use engine::kernel::CpuScalarProvider;
        use engine::storage::Storage;
        let path = std::env::temp_dir().join(format!(
            "section-leftover-{}-{:?}.redb",
            std::process::id(),
            std::thread::current().id()
        ));
        let storage = Storage::open(&path).expect("open storage");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let mut client =
            std::net::TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        let (mut server, _) = listener.accept().expect("accept");
        for started in [false, true] {
            let mut session = engine::sql::mode::SessionState::default();
            let start = session.clone();
            core.execute_sql_in_session(&test_ctx(), &mut session, "SET statement_timeout = 1111")
                .expect("set");
            assert_ne!(session.statement_timeout(), start.statement_timeout());
            let mut txn = engine::sql::transaction::SessionTransaction::new(
                engine::sql::transaction::TransactionLimits::default(),
            );
            let mut state = ExtendedQueryState::new();
            state.ignore_till_sync = true;
            state.section = Some(SyncSection {
                start: start.clone(),
                tx_start: started.then(|| session.clone()),
                autocommitted_effect: false,
            });
            std::io::Write::write_all(&mut client, &4i32.to_be_bytes()).expect("sync body");
            let got = handle_sync(&mut server, &core, &mut session, &mut state, &mut txn);
            assert!(matches!(got, Ok(LoopSignal::Continue)), "{started}");
            assert!(state.section.is_none(), "{started}");
            assert_eq!(
                session.statement_timeout(),
                start.statement_timeout(),
                "{started}"
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    /// 書き込みに成功する `WireStream`（出力を `Vec` へ溜める）。
    struct VecStream<'a>(&'a mut Vec<u8>);

    impl std::io::Read for VecStream<'_> {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Ok(0)
        }
    }

    impl std::io::Write for VecStream<'_> {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl WireStream for VecStream<'_> {
        fn read_timeout(&self) -> std::io::Result<Option<std::time::Duration>> {
            Ok(None)
        }
        fn set_read_timeout(&mut self, _: Option<std::time::Duration>) -> std::io::Result<()> {
            Ok(())
        }
        fn set_write_timeout(&mut self, _: Option<std::time::Duration>) -> std::io::Result<()> {
            Ok(())
        }
        fn shutdown_both(&mut self) -> std::io::Result<()> {
            Ok(())
        }
        fn shutdown_write(&mut self) -> std::io::Result<()> {
            Ok(())
        }
        fn emergency_channel(&self) -> Option<std::net::TcpStream> {
            None
        }
        fn graceful_close(&mut self) {}
    }
}
