//! PostgreSQL wire プロトコル v3 のハンドシェイク・簡易クエリ最小応答を担う。
//!
//! `main.rs` の接続受け付けループ（`TcpListener` + thread-per-connection）から
//! 1 接続 1 スレッドで [`handle_connection_bounded`] が呼ばれる。認証の実照合は
//! `auth::verify` に委譲し、本モジュールはメッセージのフレーミング（読み書き・
//! 長さ検証）と応答メッセージの組み立てに専念する。
//!
//! 受信データ（SSLRequest/StartupMessage/PasswordMessage/簡易クエリ）はすべて
//! untrusted 入力として扱い、`unwrap`/`expect`/添字アクセスを用いず `get()`・
//! `checked_*` で処理する（`.claude/rules/coding-rust.md` P0）。
//! メッセージ長の検証・fail-closed なエラー分類は `crate::framing` に集約する。
//!
//! 対応: TASK-67（ポインタ: `docs/spec/05-tasks.md`。対象ビヘイビア WIRE-1, WIRE-2, WIRE-3）、
//! TASK-68（正式なフレーミング上限体系。対象ビヘイビア WIRE-4, WIRE-10）。

use std::io;
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::wire_stream::WireStream;
use engine::error_format::{ClassifiedError, ErrorClass};

use crate::auth::{self, base64_std, scram, AuthMethod, UserStore};
use crate::framing::{self, FrameError};
use crate::receive_deadline::{AuthDeadlineGuard, DeadlineBound, FrameDeadlineGuard};
use crate::send_deadline::SendDeadlineGuard;
use crate::tls_opt::TlsMode;

/// StartupMessage が名乗るべきプロトコルバージョン（3.0 = major 3, minor 0）。
const PROTOCOL_VERSION_3_0: i32 = 0x0003_0000;

const SSL_REQUEST_CODE: i32 = 80_877_103;
const GSSENC_REQUEST_CODE: i32 = 80_877_104;
const CANCEL_REQUEST_CODE: i32 = 80_877_102;

#[derive(Debug)]
enum HandshakeError {
    Io(io::Error),
    /// fail-closed に倒すプロトコル違反（詳細は理由をログ用途にのみ保持し、
    /// クライアントへは SQLSTATE 経由の定型メッセージのみ返す）。フレーミング外の
    /// 構文違反（パラメータ解析・型ごとの形状検証等）に用いる。
    Protocol(&'static str),
    /// `framing` モジュールが検出したフレーミング違反（WIRE-4/WIRE-10）。
    Frame(FrameError),
}

impl From<io::Error> for HandshakeError {
    fn from(e: io::Error) -> Self {
        HandshakeError::Io(e)
    }
}

impl From<FrameError> for HandshakeError {
    fn from(e: FrameError) -> Self {
        match e {
            // I/O 異常（タイムアウト等）はフレーミング分類ではなく通常の I/O エラー
            // として扱う（呼び出し元の `handle_connection_bounded` が `Err` を返す経路と
            // 揃える）。
            FrameError::Io(io_err) => HandshakeError::Io(io_err),
            other => HandshakeError::Frame(other),
        }
    }
}

/// [`write_error_response`] が [`crate::error_response::encode`]（ErrorResponse バイト列組み立ての
/// 唯一の実体。TASK-153・ERR-1）に委譲する際のエラー写像。フレーム長超過等のエンコード失敗は
/// fail-closed に倒し `Protocol` 分類として扱う（本モジュールの `class`/`message` 引数は固定英語文言のみを
/// 渡す契約のため実運用では発生しない想定）。
impl From<crate::result_encoder::EncodeError> for HandshakeError {
    fn from(_: crate::result_encoder::EncodeError) -> Self {
        HandshakeError::Protocol("failed to encode error response")
    }
}

/// `handle_connection_bounded` の戻り値型（`io::Result<()>`）へ `?` で直接畳み込めるようにする
/// 変換。`Protocol`/`Frame` 側は `io::ErrorKind::InvalidData` に写像し、呼び出し元
/// （`main.rs`）にはログ用途の文字列のみを残す（詳細な違反理由をクライアントへ
/// 返すことはない）。
impl From<HandshakeError> for io::Error {
    fn from(e: HandshakeError) -> Self {
        match e {
            HandshakeError::Io(io_err) => io_err,
            HandshakeError::Protocol(msg) => io::Error::new(io::ErrorKind::InvalidData, msg),
            HandshakeError::Frame(frame_err) => {
                io::Error::new(io::ErrorKind::InvalidData, frame_err.to_string())
            }
        }
    }
}

type Result<T> = std::result::Result<T, HandshakeError>;

// ---------------------------------------------------------------------------
// 低レベル読み書きプリミティブ
// ---------------------------------------------------------------------------

fn write_all<S: WireStream>(stream: &mut S, data: &[u8]) -> Result<()> {
    stream.write_all(data)?;
    Ok(())
}

/// null 終端 C 文字列を `body[*pos..]` から読み取り、UTF-8 として検証する
/// （不正 UTF-8・未終端はいずれも `Err`。添字アクセスは行わず `get()` のみ使う）。
fn read_c_string<'a>(body: &'a [u8], pos: &mut usize) -> Result<&'a str> {
    let start = *pos;
    let rest = body
        .get(start..)
        .ok_or(HandshakeError::Protocol("truncated frame"))?;
    let nul_offset = rest
        .iter()
        .position(|&b| b == 0)
        .ok_or(HandshakeError::Protocol("unterminated C string"))?;
    let s = std::str::from_utf8(&rest[..nul_offset])
        .map_err(|_| HandshakeError::Protocol("invalid UTF-8 in C string"))?;
    *pos = start + nul_offset + 1;
    Ok(s)
}

// ---------------------------------------------------------------------------
// 応答メッセージ組み立て
// ---------------------------------------------------------------------------

fn write_ssl_no_response<S: WireStream>(stream: &mut S) -> Result<()> {
    write_all(stream, b"N")
}

fn write_authentication_cleartext_password<S: WireStream>(stream: &mut S) -> Result<()> {
    // 'R' + length(4) + AuthenticationCleartextPassword コード(4) = 3
    let mut msg = Vec::with_capacity(9);
    msg.push(b'R');
    msg.extend_from_slice(&8i32.to_be_bytes());
    msg.extend_from_slice(&3i32.to_be_bytes());
    write_all(stream, &msg)
}

fn write_authentication_ok<S: WireStream>(stream: &mut S) -> Result<()> {
    let mut msg = Vec::with_capacity(9);
    msg.push(b'R');
    msg.extend_from_slice(&8i32.to_be_bytes());
    msg.extend_from_slice(&0i32.to_be_bytes());
    write_all(stream, &msg)
}

/// SASL メッセージ 1 個あたりの上限（Issue #940・WIRE-18・TASK-222）。
/// 妥当な SCRAM メッセージ（機構名・nonce・salt・proof を含む）は数百バイト
/// 以内に収まるため、余裕を持った固定上限とする。超過は `54000`
/// （[`FrameError::TooLarge`] と同じ分類）へ写像する。
const MAX_SASL_MESSAGE_LEN: usize = 2048;

/// `AuthenticationSASL`（'R'/10）: `offer_plus` が `false` の場合は
/// [`scram::MECHANISM_NAME`] の 1 つのみ（TLS 未接続、または TLS 接続でも
/// チャネルバインディング非提供・提示無効化設定の場合。既存挙動とビット
/// 同一）。`true` の場合は [`scram::MECHANISM_NAME_PLUS`] を先頭に加えた
/// 2 機構を提示する（TLS 接続かつ `tls-server-end-point` を算出できた場合。
/// Issue #970・WIRE-18）。
fn write_authentication_sasl<S: WireStream>(stream: &mut S, offer_plus: bool) -> Result<()> {
    let mut body = Vec::new();
    if offer_plus {
        body.extend_from_slice(scram::MECHANISM_NAME_PLUS.as_bytes());
        body.push(0);
    }
    body.extend_from_slice(scram::MECHANISM_NAME.as_bytes());
    body.push(0);
    body.push(0); // 機構リストの終端（空文字列）。
    let total_len = (8 + body.len()) as i32;
    let mut msg = Vec::with_capacity(5 + body.len());
    msg.push(b'R');
    msg.extend_from_slice(&total_len.to_be_bytes());
    msg.extend_from_slice(&10i32.to_be_bytes());
    msg.extend_from_slice(&body);
    write_all(stream, &msg)
}

/// `AuthenticationSASLContinue`（'R'/11）: server-first-message を運ぶ。
fn write_authentication_sasl_continue<S: WireStream>(stream: &mut S, data: &[u8]) -> Result<()> {
    let total_len = (8 + data.len()) as i32;
    let mut msg = Vec::with_capacity(5 + data.len());
    msg.push(b'R');
    msg.extend_from_slice(&total_len.to_be_bytes());
    msg.extend_from_slice(&11i32.to_be_bytes());
    msg.extend_from_slice(data);
    write_all(stream, &msg)
}

/// `AuthenticationSASLFinal`（'R'/12）: server-final-message（`v=...`）を運ぶ。
/// proof の検証に成功した場合にのみ送出し、これを送った直後は必ず
/// `AuthenticationOk` 以降の既存シーケンスへ進む（`v=` を送ってからエラーに
/// する経路は作らない）。
fn write_authentication_sasl_final<S: WireStream>(stream: &mut S, data: &[u8]) -> Result<()> {
    let total_len = (8 + data.len()) as i32;
    let mut msg = Vec::with_capacity(5 + data.len());
    msg.push(b'R');
    msg.extend_from_slice(&total_len.to_be_bytes());
    msg.extend_from_slice(&12i32.to_be_bytes());
    msg.extend_from_slice(data);
    write_all(stream, &msg)
}

/// `SASLInitialResponse`（型 'p'）を読む。本文は「機構名（C 文字列）」
/// 「int32 の長さ（`-1` は不可）」「client-first-message 本体」の順。
/// PasswordMessage と型バイトは同じだが本文形状が異なるため
/// `read_password_message` は流用しない。
///
/// `offer_plus` が `true`（[`write_authentication_sasl`] が PLUS を提示した
/// 接続）の場合のみ [`scram::MECHANISM_NAME_PLUS`] も受理し、戻り値の
/// `bool` で「クライアントが PLUS を選んだか」を返す（Issue #970）。
/// `offer_plus` が `false` の場合の受理条件・エラーはビット単位で不変。
fn read_sasl_initial_response<S: WireStream>(
    stream: &mut S,
    offer_plus: bool,
) -> Result<(bool, Vec<u8>)> {
    let type_byte = match framing::read_typed_frame_header(stream)? {
        Some(b) => b,
        None => return Err(HandshakeError::Protocol("expected SASLInitialResponse")),
    };
    if type_byte != b'p' {
        return Err(HandshakeError::Protocol("expected SASLInitialResponse"));
    }
    let body = framing::read_length_prefixed_body(
        stream,
        framing::MIN_TYPED_MESSAGE_LEN,
        MAX_SASL_MESSAGE_LEN,
    )?;

    let mut pos = 0usize;
    let mechanism = read_c_string(&body, &mut pos)?;
    let selected_plus = if offer_plus && mechanism == scram::MECHANISM_NAME_PLUS {
        true
    } else if mechanism == scram::MECHANISM_NAME {
        false
    } else {
        return Err(HandshakeError::Protocol("unsupported SASL mechanism"));
    };
    let len_bytes: [u8; 4] = body
        .get(pos..pos + 4)
        .and_then(|s| s.try_into().ok())
        .ok_or(HandshakeError::Protocol("truncated SASL message length"))?;
    let declared_len = i32::from_be_bytes(len_bytes);
    pos += 4;
    if declared_len < 0 {
        return Err(HandshakeError::Protocol("negative SASL message length"));
    }
    let rest = body
        .get(pos..)
        .ok_or(HandshakeError::Protocol("truncated SASL message body"))?;
    if rest.len() != declared_len as usize {
        return Err(HandshakeError::Protocol(
            "SASL message length does not match declared value",
        ));
    }
    Ok((selected_plus, rest.to_vec()))
}

/// `SASLResponse`（型 'p'）を読む。本文は raw bytes（PasswordMessage と異なり
/// NUL 終端ではない）。
fn read_sasl_response<S: WireStream>(stream: &mut S) -> Result<Vec<u8>> {
    let type_byte = match framing::read_typed_frame_header(stream)? {
        Some(b) => b,
        None => return Err(HandshakeError::Protocol("expected SASLResponse")),
    };
    if type_byte != b'p' {
        return Err(HandshakeError::Protocol("expected SASLResponse"));
    }
    framing::read_length_prefixed_body(stream, framing::MIN_TYPED_MESSAGE_LEN, MAX_SASL_MESSAGE_LEN)
        .map_err(HandshakeError::from)
}

/// BackendKeyData（'K'）: pid・secret key を通知する。CancelRequest 経路は本タスクの
/// スコープ外だが、クライアント実装（psql 等）が本メッセージの到達を前提に
/// StartupMessage 後続シーケンスを進めるため送出する。
fn write_backend_key_data<S: WireStream>(stream: &mut S, pid: i32, secret: i32) -> Result<()> {
    let mut msg = Vec::with_capacity(13);
    msg.push(b'K');
    msg.extend_from_slice(&12i32.to_be_bytes());
    msg.extend_from_slice(&pid.to_be_bytes());
    msg.extend_from_slice(&secret.to_be_bytes());
    write_all(stream, &msg)
}

/// ParameterStatus（'S'）フレームを組み立てる。`name`・`value` は engine が正規化した
/// 表示値（NUL を含まない。呼び出し元は untrusted 入力を直接渡さない）。
fn encode_parameter_status(name: &str, value: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(name.len() + value.len() + 2);
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    body.extend_from_slice(value.as_bytes());
    body.push(0);
    let total_len = (4 + body.len()) as i32;
    let mut msg = Vec::with_capacity(1 + body.len() + 4);
    msg.push(b'S');
    msg.extend_from_slice(&total_len.to_be_bytes());
    msg.extend_from_slice(&body);
    msg
}

fn write_parameter_status<S: WireStream>(stream: &mut S, name: &str, value: &str) -> Result<()> {
    write_all(stream, &encode_parameter_status(name, value))
}

/// 成功応答の末尾（`CommandComplete` の後）に置く `[ParameterStatus(TimeZone)] ReadyForQuery`
/// を組み立てる（TABLE-33・Issue #1575）。セッションの現在の TimeZone が `txn` に記録された
/// 通知済みの値と異なるときだけ ParameterStatus を先頭に付け、記録を更新する。
/// SET・`DEFAULT`・`ROLLBACK` による復元・単純／拡張プロトコルを、RFQ を書く場所での
/// 比較だけで網羅する。エラー応答経路も、セッション復元を済ませてからこの関数経由で RFQ を書く
/// （ParameterStatus は常に RFQ より前に出る）。
pub(crate) fn ready_for_query_frames(
    session: &engine::sql::mode::SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'_>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(48);
    let current = session.time_zone().display();
    if txn.reported_time_zone() != Some(current) {
        out.extend_from_slice(&encode_parameter_status("TimeZone", current));
        txn.set_reported_time_zone(current);
    }
    out.extend_from_slice(&crate::result_encoder::encode_ready_for_query(txn.status()));
    out
}

/// [`ready_for_query_frames`] をストリームへ書く（`crate::simple_query`／`crate::copy` が
/// 成功応答の終端で使う）。
pub(crate) fn write_ready_for_query_synced_io<S: WireStream>(
    stream: &mut S,
    session: &engine::sql::mode::SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'_>,
) -> io::Result<()> {
    stream.write_all(&ready_for_query_frames(session, txn))
}

/// `ReadyForQuery`（'Z'）を単独送出する（ハンドシェイク完了直後など、応答バッファ組み立てを
/// 経由しない経路向け）。バイトレイアウトの実体は `crate::result_encoder::encode_ready_for_query`
/// に一元化している（`crate::response_buffer::ResponseBuffer` へ他フレームと同じ形で積める）。
/// `status` は明示トランザクション（SQL-31・TASK-221・WIRE-19）の状態バイトへそのまま写像する。
/// 呼び出し元に `SessionTransaction` が無い箇所（ハンドシェイク直後）は `TransactionStatus::Idle` を渡す。
fn write_ready_for_query<S: WireStream>(
    stream: &mut S,
    status: engine::sql::transaction::TransactionStatus,
) -> Result<()> {
    write_all(
        stream,
        &crate::result_encoder::encode_ready_for_query(status),
    )
}

/// ErrorResponse（'E'）。SQLSTATE と英語メッセージのみを含む最小フィールド構成
/// （severity 'S'・code 'C'・message 'M' のみ。他テナント・存在情報は含めない）。
/// `protocol_dispatch::reject_and_close` から呼ばれる `io::Result` 版のラッパー。
/// `HandshakeError`／`handshake::Result` は本モジュール限定の型のため、モジュール
/// 境界をまたいで直接公開せず、戻り値を `io::Result` へ写像したこの関数のみを
/// `pub(crate)` にする（`HandshakeError` 自体は private のまま維持する）。
pub(crate) fn write_error_response_io<S: WireStream>(
    stream: &mut S,
    class: ErrorClass,
    message: &str,
) -> io::Result<()> {
    write_error_response(stream, class, message).map_err(io::Error::from)
}

/// バイト列組み立ては [`crate::error_response::encode`] に委譲する（`ErrorClass` から severity・SQLSTATE を
/// 一元的に決定し、通常応答経路がこの横断写像を必ず経由するようにする。TASK-153・ERR-1。
/// `&str` の SQLSTATE を受け取り severity を `ERROR` 固定にする経路では、`ErrorClass::ConnectionLimitExceeded`
/// のような `FATAL` 契約の分類でも `ERROR` に丸められてしまう）。
fn write_error_response<S: WireStream>(
    stream: &mut S,
    class: ErrorClass,
    message: &str,
) -> Result<()> {
    let msg = crate::error_response::encode(class, message)?;
    write_all(stream, &msg)
}

// ---------------------------------------------------------------------------
// StartupMessage 受理・認証・最小クエリループ
// ---------------------------------------------------------------------------

/// SSLRequest/GSSENCRequest には 'N'（非対応）で応答して次のパケットを待ち、
/// CancelRequest は即座に接続を閉じ、それ以外はプロトコルバージョン 3.0 の
/// StartupMessage として `user` パラメータを取り出す（WIRE-1）。
///
/// SSLRequest/GSSENCRequest への応答ループは無制限に繰り返させない
/// （各コードにつき応答は高々 1 回。2 回目以降は fail-closed で拒否し、
/// 無限ループでスレッドを占有させる経路を作らない）。
fn negotiate_startup<S: WireStream + DeadlineBound>(stream: &mut S) -> Result<StartupParams> {
    let mut ssl_seen = false;
    let mut gssenc_seen = false;
    loop {
        let body = framing::read_startup_frame(stream)?;
        let code_bytes: [u8; 4] = body
            .get(0..4)
            .and_then(|s| s.try_into().ok())
            .ok_or(HandshakeError::Protocol("truncated startup code"))?;
        let code = i32::from_be_bytes(code_bytes);

        match code {
            SSL_REQUEST_CODE if !ssl_seen => {
                ssl_seen = true;
                write_ssl_no_response(stream)?;
                continue;
            }
            GSSENC_REQUEST_CODE if !gssenc_seen => {
                gssenc_seen = true;
                write_ssl_no_response(stream)?;
                continue;
            }
            SSL_REQUEST_CODE | GSSENC_REQUEST_CODE => {
                return Err(HandshakeError::Protocol("repeated SSL/GSSENC negotiation"));
            }
            CANCEL_REQUEST_CODE => {
                return Err(HandshakeError::Protocol(
                    "cancel request (not supported on this path)",
                ));
            }
            PROTOCOL_VERSION_3_0 => {
                return parse_startup_params(&body[4..]);
            }
            _ => {
                return Err(HandshakeError::Protocol("unsupported protocol version"));
            }
        }
    }
}

/// StartupMessage のパラメータ列（null 終端キー・値ペアの繰り返し、空文字列で終端）
/// から `user` を取り出す。`user` 以外のパラメータはテナント決定に用いない
/// （ポインタ: TASK-67・WIRE-2）。
///
/// 終端（空キー）を読んだ時点で `params_body` を使い切っていること（終端後の
/// 残余バイトがないこと）・`user` キーが複数回出現しないことを検証する
/// （残余バイトの無視・重複キーの後勝ち上書きは、フレーミングの
/// 曖昧さやテナント決定への不正な入力混入余地を生むため fail-closed で拒否する）。
fn parse_startup_params(params_body: &[u8]) -> Result<StartupParams> {
    let mut pos = 0usize;
    let mut user: Option<String> = None;
    let mut time_zone: Option<String> = None;
    let mut database: Option<String> = None;
    let mut row_security: Option<String> = None;
    let mut application_name: Option<String> = None;
    loop {
        let key = read_c_string(params_body, &mut pos)?;
        if key.is_empty() {
            if pos != params_body.len() {
                return Err(HandshakeError::Protocol(
                    "trailing data after startup params",
                ));
            }
            break;
        }
        let value = read_c_string(params_body, &mut pos)?;
        if key == "user" {
            if user.is_some() {
                return Err(HandshakeError::Protocol("duplicate user parameter"));
            }
            user = Some(value.to_string());
        } else if key == "database" {
            // Issue #4528: `current_database()` の表示専用の値。テナントの決定には使わず、識別子の検証は
            // 認証成功後の束縛で行う。重複は `user` と同じく拒否する。
            if database.is_some() {
                return Err(HandshakeError::Protocol("duplicate database parameter"));
            }
            database = Some(value.to_string());
        } else if key.eq_ignore_ascii_case("timezone") {
            // TABLE-33・Issue #1575: StartupMessage の `TimeZone`（キーは大文字小文字を区別しない）。
            // ここでは長さと重複だけを検査し、解決（tzdb の参照）は認証成功後に行う
            // （認証前の入力に解決結果の観測手段を与えない）。重複は `user` と同じく fail-closed
            // で拒否する（PG は後勝ちだが、曖昧さを持ち込まない）。
            if time_zone.is_some() {
                return Err(HandshakeError::Protocol("duplicate TimeZone parameter"));
            }
            if value.len() > engine::datetime::MAX_TIMEZONE_SETTING_LEN {
                return Err(HandshakeError::Protocol("TimeZone parameter is too long"));
            }
            time_zone = Some(value.to_string());
        } else if key.eq_ignore_ascii_case("row_security") {
            // RLS-13・Issue #2278: StartupMessage の `row_security`。TimeZone と同じく長さと重複だけを
            // ここで検査し、解釈は認証成功後に行う。重複は fail-closed で拒否する。
            if row_security.is_some() {
                return Err(HandshakeError::Protocol("duplicate row_security parameter"));
            }
            if value.len() > MAX_ROW_SECURITY_SETTING_LEN {
                return Err(HandshakeError::Protocol(
                    "row_security parameter is too long",
                ));
            }
            row_security = Some(value.to_string());
        } else if key.eq_ignore_ascii_case("application_name") {
            // Issue #4529: 表示専用の値。受理する起動パケットの範囲を変えないため、長さ・重複では拒否しない
            // （重複は後勝ち。切り詰めと非 ASCII の置換は認証成功後の束縛で行う）。
            application_name = Some(value.to_string());
        }
        // その他のパラメータは意図的に読み捨てる（ポインタ: WIRE-2）。
    }
    let user = user.ok_or(HandshakeError::Protocol("missing required parameter: user"))?;
    Ok(StartupParams {
        user,
        database,
        time_zone,
        row_security,
        application_name,
    })
}

/// StartupMessage から取り出す値（TASK-67・WIRE-2。`TimeZone` は TABLE-33・Issue #1575）。
/// `user` はテナント決定、`database` は `current_database()` の表示値、`time_zone` は認証成功後にセッションの初期値・reset 値へ解決する
/// 未検証の生テキスト（`None` はサーバー既定の UTC）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct StartupParams {
    user: String,
    database: Option<String>,
    time_zone: Option<String>,
    /// `row_security` の生テキスト（未検証。`None` は既定の on。RLS-13・Issue #2278）。
    row_security: Option<String>,
    /// `application_name` の生テキスト（未検証。`SHOW` が返す表示専用の値。Issue #4529）。
    application_name: Option<String>,
}

/// StartupMessage の `row_security` 値の最大バイト長（真偽の語は短いので小さな上限で足りる）。
const MAX_ROW_SECURITY_SETTING_LEN: usize = 16;

/// PasswordMessage（'p'）を読み、末尾 null を除いた生パスワードバイト列を返す。
///
/// body は null 終端 C 文字列 1 個であること（末尾以外に NUL を含む不正フレームは
/// 拒否する。`password\0suffix\0` のような多重 NUL フレームを
/// Argon2id 照合へそのまま渡すと、フレーミングの曖昧さがパスワード照合の意味論に
/// 混入するため fail-closed で拒否する）。
fn read_password_message<S: WireStream>(stream: &mut S) -> Result<Vec<u8>> {
    let type_byte = match framing::read_typed_frame_header(stream)? {
        Some(b) => b,
        None => return Err(HandshakeError::Protocol("expected PasswordMessage")),
    };
    if type_byte != b'p' {
        return Err(HandshakeError::Protocol("expected PasswordMessage"));
    }
    let body = framing::read_length_prefixed_body(
        stream,
        framing::MIN_TYPED_MESSAGE_LEN,
        framing::MAX_MESSAGE_LEN,
    )?;
    let end = body
        .len()
        .checked_sub(1)
        .ok_or(HandshakeError::Protocol("empty password body"))?;
    if body.get(end) != Some(&0) {
        return Err(HandshakeError::Protocol(
            "password message not null-terminated",
        ));
    }
    let password = body
        .get(..end)
        .ok_or(HandshakeError::Protocol("truncated password body"))?;
    if password.contains(&0) {
        return Err(HandshakeError::Protocol(
            "password message contains embedded NUL",
        ));
    }
    Ok(password.to_vec())
}

/// 認証成功後の最小メッセージループ。`engine` が `Some` の場合、簡易クエリ（'Q'）は UTF-8 検証後
/// [`crate::simple_query::execute_and_respond`] へ委譲し、engine の SQL 表層で実行した結果
/// （または SQL エラー）を wire メッセージへ整形して返す（TASK-73・WIRE-1）。`engine` が `None`
/// （`handle_connection_bounded` 経由）の場合は未実装エラー（SQLSTATE `0A000`）を返す。
/// いずれの経路も Terminate（'X'）で正常終了する。それ以外の型（拡張クエリプロトコル等）は
/// `protocol_dispatch` へ委譲し、fail-closed でエラー応答後に接続を切断する（TASK-71・WIRE-8）。
///
/// `Q`・`X` いずれも構造検証を行う（構造を検証せず読み捨てるだけではフレーミングの曖昧さが残る）。
/// `Q` は単一の NUL 終端文字列（空 body・終端 NUL なし・末尾以外の埋め込み NUL はいずれも拒否）に加え、
/// 本文が UTF-8 として妥当であることを要求する（`simple_query`／engine の SQL 表層はいずれも `&str`
/// のみを受け取る契約のため、境界はここで確定させる。不正 UTF-8 は `08P01` で fail-closed に拒否する）。
/// `X` は length=4・body が厳密に空であることを要求し、違反は protocol violation として
/// fail-closed で扱う。
///
/// `ctx` は認証成功時に導出された `engine::policy::PolicyContext`（テナント境界・可視性判定の
/// 唯一の入力経路）、`session` は接続単位の `engine::sql::mode::SessionState`（取得モード・
/// 宣言的 UDF レジストリ）で、いずれも本ループの全クエリを通じて 1 個の値を使い回す
/// （`EngineCore` 自体はセッション状態を保持しない設計。`sql::mode` モジュールドキュメント参照）。
fn post_auth_loop<'e, S: WireStream + DeadlineBound>(
    stream: &mut S,
    ctx: &engine::policy::PolicyContext,
    engine: Option<&'e engine::core::EngineCore>,
    session: &mut engine::sql::mode::SessionState,
    txn: &mut Option<engine::sql::transaction::SessionTransaction<'e>>,
    extended: &mut crate::extended_query::ExtendedQueryState,
) -> Result<()> {
    // 接続全体に設定済みの読み取りタイムアウト（WIRE-5。`server::accept_loop_*` が受理直後に設定する）。
    let base_timeout = stream.read_timeout()?;
    // Issue #1798: 実行中の文が切断を検出して中断できるよう、切断検出用のソケット複製を
    // 接続ごとに 1 回だけ取る（メッセージごとの dup を避ける）。取れない接続は検出なし。
    let probe_sock = stream.liveness_probe().map(std::rc::Rc::new);
    loop {
        let type_byte = match read_next_frame_header(stream, txn, base_timeout)? {
            Some(b) => b,
            None => return Ok(()),
        };

        // SQL-31・TASK-221: 明示トランザクションの持続時間上限を、要求の種類（Sync・Flush 等 SQL を
        // 伴わない要求を含む）を問わず受信のたびに検査する。期限を過ぎていれば共有書き込み
        // トランザクションを abort してライタを解放し `Failed` へ遷移させる（最初の文／`COMMIT` には
        // `54000` が返る）。無通信の間の期限到達は [`read_next_frame_header`] が受信待ちを期限で
        // 打ち切って同じ遷移を行う。
        if let Some(txn) = txn.as_mut() {
            txn.release_if_expired();
            // 拡張クエリプロトコルのエラー後（`ignore_till_sync`）は、ループ末尾の
            // 同じ検査に加えてここでも `Failed` へ遷移させる（ループ末尾へ到達しない
            // `continue` 経路が将来追加されても取りこぼさないための多層防御）。
            if extended.ignore_till_sync {
                if extended.ignore_till_sync_internal {
                    txn.fail_unrecoverable();
                } else {
                    txn.fail();
                }
                extended.rollback_section(session, txn);
            }
            // Sync 区間 Tx が報告なしに失われていれば（期限切れなど）ここで ErrorResponse にして同期回復へ入る。
            if extended.report_lost_section(stream, session, txn, type_byte)? {
                // 簡易クエリ（`'Q'`）: 本文を読み捨て、同期回復に入らず `ReadyForQuery` を返す。
                // 通常の 'Q' と同じ本文検証を通し、不正な本文は同じく拒否・切断する。
                let body = framing::read_length_prefixed_body(stream, 5, framing::MAX_MESSAGE_LEN)?;
                validate_query_body(&body)?;
                write_ready_for_query_synced_io(stream, session, txn)?;
                stream.flush()?;
                continue;
            }
            // Issue #3545: 直前の `DISCARD ALL` が接続の外側の状態（準備済み文・portal）の初期化を求めていれば、
            // 次の要求の処理より先に行う（簡易・拡張クエリのどちらから実行されても同じ入口）。
            if txn.take_discard_all() {
                extended.discard_all(txn);
            }
            // Issue #4575: `DEALLOCATE ALL` は名前付きの準備済み文だけを外す（portal は残す）。
            if txn.take_deallocate_all() {
                extended.deallocate_all();
            }
            // WIRE-11・Issue #1174: Sync を越えて保持された名前付き portal のうち
            // 所属トランザクションが終わったものを、以降の処理に先立って破棄する。
            extended.purge_expired_portals(txn);
        }

        // SQL-31・TASK-221: `Active` の間は、型バイトに続く長さ・本文の受信全体にも持続時間上限
        // （と接続の読み取りタイムアウト）までの期限を課す。期限を過ぎたら応答を送らずに接続を閉じ
        // （I/O エラー）、`SessionTransaction` の drop でライタを解放する。
        let _frame_deadline = txn
            .as_ref()
            .and_then(|t| t.remaining_duration())
            .map(|remaining| frame_deadline_within(remaining, base_timeout));

        // WIRE-11: 拡張クエリプロトコルのエラー後は Sync（'S'）まで後続メッセージを破棄する
        // 「同期回復」モードに入る（`extended_query` モジュールドキュメント「エラー後の同期回復」節）。
        // 'S' はここでは処理せず下の通常分岐へフォールスルーさせてフラグを解除する。'X' は通常の分岐と
        // 同じく length=4・body 厳密に空であることを検証してから終了する（検証を素通りする経路があると、
        // 長さフィールド欠落・不正長・余剰 body を持つ malformed Terminate が「エラー後」という条件だけで
        // 正規の Terminate として受理され、フレーミング検証契約が ignore_till_sync モードでだけ回避可能になる）。
        // 長さ検証自体が失敗した場合は通常の `X` 分岐と同じく `?` で fail-closed に伝播する。
        // WIRE-21 (3): COPY 失敗後にクライアントが送り続ける CopyData（'d'）・CopyDone（'c'）・
        // CopyFail（'f'）は、失敗の発生源が COPY か否かを問わず同期回復中は応答なしで読み捨てて接続を継続する。
        // 本文はアロケートせず `discard_body` で捨て、バイト・件数の二重予算
        // （`copy::enforce_discard_budget`）で有界化する。超過は `08P01` + 切断。
        // 同期回復の外での 'd'/'c'/'f' は WIRE-8 の `0A000` + 切断。FunctionCall・未知の型バイトは
        // fail-closed に `reject_and_close`（WIRE-8 契約）。それ以外（'Q'/'P'/'D'/'B'/'E'/'C'/'H'）は
        // 長さフィールドのみ検証して本文を読み捨て、応答を一切送らない。
        if extended.ignore_till_sync && type_byte != b'S' {
            if type_byte == b'X' {
                let _body = framing::read_length_prefixed_body(stream, 4, 4)?;
                return Ok(());
            }
            if matches!(type_byte, b'c' | b'd' | b'f') {
                let body_len = if type_byte == b'c' {
                    // CopyDone は固定形状（length=4・本文なし）。逸脱は fail-closed。
                    framing::read_length_prefixed_body(stream, 4, 4)?;
                    0
                } else {
                    let total_len = framing::validate_typed_message_length_prefix(
                        stream,
                        framing::MIN_TYPED_MESSAGE_LEN,
                        framing::MAX_MESSAGE_LEN,
                    )?;
                    let body_len = total_len
                        .checked_sub(4)
                        .ok_or(FrameError::Malformed("message length below header size"))?;
                    if type_byte == b'f' {
                        // CopyFail の本文は `String`（単一の末尾 NUL）の形を有界バッファで検証し、
                        // 不正形は `copy.rs` と同じく 08P01 で切断する（Issue #1761）。
                        if !framing::discard_c_string_body(stream, body_len)? {
                            let _ = write_error_response_io(
                                stream,
                                ErrorClass::ProtocolViolation,
                                "malformed CopyFail message",
                            );
                            return Ok(());
                        }
                    } else {
                        framing::discard_body(stream, body_len)?;
                    }
                    body_len
                };
                extended.ignored_copy_bytes = extended
                    .ignored_copy_bytes
                    .saturating_add(body_len)
                    .saturating_add(crate::limits::COPY_DISCARD_FRAME_OVERHEAD_BYTES);
                extended.ignored_copy_messages = extended.ignored_copy_messages.saturating_add(1);
                if crate::copy::enforce_discard_budget(
                    stream,
                    extended.ignored_copy_bytes,
                    extended.ignored_copy_messages,
                )
                .is_err()
                {
                    return Ok(());
                }
                continue;
            }
            let kind = crate::protocol_dispatch::classify(type_byte);
            match kind {
                crate::protocol_dispatch::FrontendMessageKind::UnsupportedFeature(_)
                | crate::protocol_dispatch::FrontendMessageKind::Unknown(_) => {
                    framing::validate_typed_message_length_prefix(
                        stream,
                        framing::MIN_TYPED_MESSAGE_LEN,
                        framing::MAX_MESSAGE_LEN,
                    )?;
                    discard_txn_before_close(txn);
                    crate::protocol_dispatch::reject_and_close(
                        stream,
                        kind,
                        write_error_response_io,
                    )?;
                    return Ok(());
                }
                _ => {
                    let total_len = framing::validate_typed_message_length_prefix(
                        stream,
                        framing::MIN_TYPED_MESSAGE_LEN,
                        framing::MAX_MESSAGE_LEN,
                    )?;
                    let body_len = total_len
                        .checked_sub(4)
                        .ok_or(FrameError::Malformed("message length below header size"))?;
                    framing::discard_body(stream, body_len)?;
                    continue;
                }
            }
        }

        match type_byte {
            b'Q' => {
                // 最小 5（length 4 バイト + 終端 NUL 1 バイト）。空 body は拒否する。
                let body = framing::read_length_prefixed_body(stream, 5, framing::MAX_MESSAGE_LEN)?;
                let text = validate_query_body(&body)?;

                // PostgreSQL は simple Query の処理を無名 statement／無名 portal への暗黙の
                // Parse／Bind／Execute と同一視し、その処理時に両方を破棄する。拡張クエリプロトコルで
                // 確立した無名 portal を残したまま simple Query を発行すると、後続の `Execute("")` が
                // simple Query 実行前の古い portal を誤って再開してしまう。名前付き
                // statement／portal は維持する（PostgreSQL と同じ挙動）。
                extended.discard_unnamed_for_simple_query(txn.as_mut());

                // SQL-31・TASK-221: `engine` が `Some` の間は `txn` も `Some`
                // （`post_auth_loop` 呼び出し元で対で構築する）。受信経路で
                // `expect` に頼らず、万一片方だけ `Some` の場合は engine 未接続と
                // 同じ fail-closed 分岐（`0A000`）へ倒す。
                match (engine, txn.as_mut()) {
                    (Some(engine), Some(txn)) => {
                        // Sync 区間 Tx が生きている間の簡易クエリは受理しない（fail-closed）。区間全体を
                        // rollback し、`0A000`（`DISCARD ALL` は PG17 と同じ `25001`）と
                        // `ReadyForQuery('I')` を返す。
                        if txn.is_sync_section_active() {
                            extended.rollback_section(session, txn);
                            if engine::sql::statement_splitter::starts_with_discard_all_statement(
                                text,
                            ) {
                                let e = engine::sql::allowlist::SqlSurfaceError::DiscardAllInTransaction;
                                write_error_response(stream, e.error_class(), &e.client_message())?;
                            } else {
                                write_error_response(
                                    stream,
                                    ErrorClass::FeatureNotSupported,
                                    "simple query is not supported inside an implicit transaction section",
                                )?;
                            }
                            write_ready_for_query_synced_io(stream, session, txn)?;
                            stream.flush()?;
                            continue;
                        }
                        // 区間は持ち越さない（簡易クエリが `BEGIN`／`COMMIT` で状態を変えうる）。写しと効果の
                        // 記録はこの 1 通にだけ引き継ぐ（Issue #4540）。
                        let carried = extended.hand_over_section_to_simple_query();
                        // SQL-66・Issue #1921・#4351: 他セッションの CREATE／DROP FUNCTION を実行前に反映する。
                        // Tx 対応の入口を使い、関数 DDL を積んだ Tx では確定済みカタログへ戻さない。
                        // 失敗したら本文を実行せず、`XX000` と失敗状態の `ReadyForQuery` を返す。
                        if let Err(e) = engine.refresh_session_udfs_in_txn(ctx, session, txn) {
                            crate::simple_query::revert_carried_settings(session, carried.as_ref());
                            // 引き継いだ区間はここで終わる（`execute_and_respond` を通らない）。
                            txn.leave_autocommit_block();
                            crate::simple_query::respond_refresh_failure(stream, session, txn, &e)?;
                            stream.flush()?;
                            continue;
                        }
                        // Issue #1798: この Query（COPY のサブプロトコルを含む）の実行中だけ
                        // 切断検出の中断スコープを有効にする。
                        let _interrupt = crate::liveness::install(probe_sock.as_ref());
                        // `COPY`（WIRE-17）を含むすべての 'Q' 本文を `execute_and_respond` へ委譲する。
                        // COPY の判定・状態検査・サブプロトコルは文単位で `simple_query::run_copy_statement`
                        // が担う（複数文メッセージの 2 文目以降の COPY を扱うため）。COPY サブプロトコル中に
                        // Terminate（'X'）を受信した場合は `LoopSignal::Closed` が返る。ここで判定せず捨てると、
                        // クライアントは切断済みのつもりで応答を待たなくなる一方サーバー側は接続スロットを
                        // 保持し続けてしまう（`P`／`D` 分岐と同じ判定作法）。
                        match crate::simple_query::execute_and_respond(
                            stream, engine, ctx, session, txn, text, carried,
                        )? {
                            crate::extended_query::LoopSignal::Continue => {}
                            crate::extended_query::LoopSignal::Closed => return Ok(()),
                        }
                    }
                    _ => {
                        write_error_response(
                            stream,
                            ErrorClass::FeatureNotSupported,
                            "simple query execution is not yet implemented",
                        )?;
                        write_ready_for_query(
                            stream,
                            engine::sql::transaction::TransactionStatus::Idle,
                        )?;
                    }
                }
            }
            b'X' => {
                // Terminate は length=4（body 厳密に空）以外を fail-closed で拒否する。
                let _body = framing::read_length_prefixed_body(stream, 4, 4)?;
                return Ok(());
            }
            b'P' => {
                // WIRE-11（Issue #933）: engine が接続済みの場合のみ
                // `crate::extended_query::handle_parse` へ委譲する。`engine: None`
                // （`handle_connection_bounded` 経由の後方互換パス）では SQL 表層
                // 自体が存在しないため、従来どおり `protocol_dispatch::
                // reject_and_close`（`0A000` + 切断）へ倒す（WIRE-8 が Parse に
                // 適用していた契約をそのまま維持）。
                match (engine, txn.as_mut()) {
                    (Some(engine), Some(txn)) => {
                        // refresh（SQL-66・#4351）は本文を読んだ後に `handle_parse` が行う。
                        match crate::extended_query::handle_parse(
                            stream, engine, ctx, session, txn, extended,
                        )? {
                            crate::extended_query::LoopSignal::Continue => {}
                            crate::extended_query::LoopSignal::Closed => return Ok(()),
                        }
                    }
                    _ => {
                        // `other` 分岐（WIRE-8）と同じく、`0A000` を返す前に長さ
                        // フィールド自体を検証する（malformed frame を正規の
                        // 未対応機能扱いにしない）。
                        framing::validate_typed_message_length_prefix(
                            stream,
                            framing::MIN_TYPED_MESSAGE_LEN,
                            framing::MAX_MESSAGE_LEN,
                        )?;
                        let kind = crate::protocol_dispatch::classify(type_byte);
                        crate::protocol_dispatch::reject_and_close(
                            stream,
                            kind,
                            write_error_response_io,
                        )?;
                        return Ok(());
                    }
                }
            }
            b'D' => {
                // WIRE-11（Issue #933）: Describe。`b'P'` と同じ engine 有無の分岐。
                // WIRE-15・TASK-218: `txn`（`engine` と Some/None が一致する—— 上の
                // `let mut txn = engine.map(...)` 参照）も渡し、`FETCH` の Describe が
                // 開いているカーソルの列メタデータを参照できるようにする。
                match (engine, txn.as_mut()) {
                    (Some(engine), Some(txn)) => {
                        match crate::extended_query::handle_describe(
                            stream, engine, ctx, session, txn, extended,
                        )? {
                            crate::extended_query::LoopSignal::Continue => {}
                            crate::extended_query::LoopSignal::Closed => return Ok(()),
                        }
                    }
                    _ => {
                        framing::validate_typed_message_length_prefix(
                            stream,
                            framing::MIN_TYPED_MESSAGE_LEN,
                            framing::MAX_MESSAGE_LEN,
                        )?;
                        let kind = crate::protocol_dispatch::classify(type_byte);
                        crate::protocol_dispatch::reject_and_close(
                            stream,
                            kind,
                            write_error_response_io,
                        )?;
                        return Ok(());
                    }
                }
            }
            b'B' => match (engine, txn.as_mut()) {
                (Some(engine), Some(txn)) => {
                    match crate::extended_query::handle_bind(
                        stream, engine, ctx, session, txn, extended,
                    )? {
                        crate::extended_query::LoopSignal::Continue => {}
                        crate::extended_query::LoopSignal::Closed => return Ok(()),
                    }
                }
                _ => {
                    framing::validate_typed_message_length_prefix(
                        stream,
                        framing::MIN_TYPED_MESSAGE_LEN,
                        framing::MAX_MESSAGE_LEN,
                    )?;
                    let kind = crate::protocol_dispatch::classify(type_byte);
                    crate::protocol_dispatch::reject_and_close(
                        stream,
                        kind,
                        write_error_response_io,
                    )?;
                    return Ok(());
                }
            },
            // SQL-31・TASK-221: `engine` が
            // `Some` の間は `txn` も `Some`（`'Q'` 分岐と同じ不変条件。
            // `post_auth_loop` 呼び出し元で対で構築する）。拡張クエリプロトコル
            // 経由の Execute も簡易クエリと同一の `SessionTransaction` を共有し、
            // `BEGIN`/`COMMIT`/`ROLLBACK` を受理できるようにする。片方だけ
            // `Some` の場合は engine 未接続と同じ fail-closed 分岐へ倒す。
            b'E' => match (engine, txn.as_mut()) {
                (Some(engine), Some(txn)) => {
                    // Issue #1798: この Execute の実行中だけ切断検出の中断スコープを有効にする。
                    let _interrupt = crate::liveness::install(probe_sock.as_ref());
                    match crate::extended_query::handle_execute(
                        stream, engine, ctx, session, txn, extended,
                    )? {
                        crate::extended_query::LoopSignal::Continue => {}
                        crate::extended_query::LoopSignal::Closed => return Ok(()),
                    }
                }
                _ => {
                    framing::validate_typed_message_length_prefix(
                        stream,
                        framing::MIN_TYPED_MESSAGE_LEN,
                        framing::MAX_MESSAGE_LEN,
                    )?;
                    let kind = crate::protocol_dispatch::classify(type_byte);
                    crate::protocol_dispatch::reject_and_close(
                        stream,
                        kind,
                        write_error_response_io,
                    )?;
                    return Ok(());
                }
            },
            b'S' => match (engine, txn.as_mut()) {
                // 区間 Tx の commit・portal の整理・状態バイトの決定は `handle_sync` が順序を守って行う。
                (Some(engine), Some(txn)) => {
                    match crate::extended_query::handle_sync(
                        stream, engine, session, extended, txn,
                    )? {
                        crate::extended_query::LoopSignal::Continue => {}
                        crate::extended_query::LoopSignal::Closed => return Ok(()),
                    }
                }
                _ => {
                    framing::validate_typed_message_length_prefix(
                        stream,
                        framing::MIN_TYPED_MESSAGE_LEN,
                        framing::MAX_MESSAGE_LEN,
                    )?;
                    let kind = crate::protocol_dispatch::classify(type_byte);
                    crate::protocol_dispatch::reject_and_close(
                        stream,
                        kind,
                        write_error_response_io,
                    )?;
                    return Ok(());
                }
            },
            b'C' => match engine {
                Some(_engine) => {
                    match crate::extended_query::handle_close(stream, extended, txn.as_mut())? {
                        crate::extended_query::LoopSignal::Continue => {}
                        crate::extended_query::LoopSignal::Closed => return Ok(()),
                    }
                }
                None => {
                    framing::validate_typed_message_length_prefix(
                        stream,
                        framing::MIN_TYPED_MESSAGE_LEN,
                        framing::MAX_MESSAGE_LEN,
                    )?;
                    let kind = crate::protocol_dispatch::classify(type_byte);
                    crate::protocol_dispatch::reject_and_close(
                        stream,
                        kind,
                        write_error_response_io,
                    )?;
                    return Ok(());
                }
            },
            b'H' => match engine {
                Some(_engine) => match crate::extended_query::handle_flush(stream, txn.as_mut())? {
                    crate::extended_query::LoopSignal::Continue => {}
                    crate::extended_query::LoopSignal::Closed => return Ok(()),
                },
                None => {
                    framing::validate_typed_message_length_prefix(
                        stream,
                        framing::MIN_TYPED_MESSAGE_LEN,
                        framing::MAX_MESSAGE_LEN,
                    )?;
                    let kind = crate::protocol_dispatch::classify(type_byte);
                    crate::protocol_dispatch::reject_and_close(
                        stream,
                        kind,
                        write_error_response_io,
                    )?;
                    return Ok(());
                }
            },
            other => {
                // 拡張クエリプロトコル等の未対応メッセージ。長さフィールド
                // （最低 4 バイト、MIN_TYPED_MESSAGE_LEN..=MAX_MESSAGE_LEN）だけは
                // 他の型付きメッセージと同じ基準で検証する。未検証のまま
                // `0A000`（未対応機能）を返すと、長さフィールド欠落・範囲外の
                // malformed frame まで正規の未対応機能扱いにしてしまい、既存の
                // framing/protocol error 契約（`54000`/`08P01`）を迂回してしまう
                // ため。本文自体は読まない
                // （`protocol_dispatch` 側が型バイトのみで分類し、ErrorResponse
                // 送出後は有界 lingering close で未読データを読み捨てる。
                // ポインタ: TASK-71・WIRE-8）。
                framing::validate_typed_message_length_prefix(
                    stream,
                    framing::MIN_TYPED_MESSAGE_LEN,
                    framing::MAX_MESSAGE_LEN,
                )?;
                let kind = crate::protocol_dispatch::classify(other);
                discard_txn_before_close(txn);
                crate::protocol_dispatch::reject_and_close(stream, kind, write_error_response_io)?;
                return Ok(());
            }
        }

        // SQL-31・TASK-221: 拡張クエリプロトコルの
        // Parse／Bind／Describe／Execute 等でエラー応答を返した場合
        // （`ignore_till_sync` が立つ）、明示トランザクション中なら種類を問わず
        // `Failed` へ遷移させる（PostgreSQL と同じ）。`Active` のまま残すと後続の
        // `COMMIT` が先行する書き込みを永続化してしまう。`fail` は `Active` 以外
        // では何もしないため、トランザクション外・既に `Failed` の挙動は不変。
        if extended.ignore_till_sync {
            if let Some(txn) = txn.as_mut() {
                // 内部エラー（`XX000`）は `ROLLBACK TO` で復帰させず writer を即時解放する（Issue #1947）。
                if extended.ignore_till_sync_internal {
                    txn.fail_unrecoverable();
                } else {
                    txn.fail();
                }
                // 失敗した区間 Tx は abort 済み。セッションを区間開始時点へ戻す。
                extended.rollback_section(session, txn);
            }
        }
    }
}

/// トランザクションの残り時間と接続の読み取りタイムアウトの早いほうまでを、1 通の受信の期限にする。
pub(crate) fn frame_deadline_within(
    remaining: Duration,
    base_timeout: Option<Duration>,
) -> FrameDeadlineGuard {
    let budget = base_timeout.map_or(remaining, |b| remaining.min(b));
    FrameDeadlineGuard::set(deadline_after(Instant::now(), budget))
}

/// `start` から `budget` 後の時刻。表せなければ `start`（すぐに期限切れ。fail-closed）。
fn deadline_after(start: Instant, budget: Duration) -> Instant {
    start.checked_add(budget).unwrap_or(start)
}

/// 簡易クエリ（`'Q'`）本文の検証。終端 NUL・埋め込み NUL・UTF-8 を fail-closed に確かめ、SQL 文字列を返す。
/// 通常分岐と期限切れ直後の読み捨て分岐で共有する。
fn validate_query_body(body: &[u8]) -> Result<&str> {
    let end = body
        .len()
        .checked_sub(1)
        .ok_or(HandshakeError::Protocol("empty query body"))?;
    if body.get(end) != Some(&0) {
        return Err(HandshakeError::Protocol(
            "query message not null-terminated",
        ));
    }
    let text = body
        .get(..end)
        .ok_or(HandshakeError::Protocol("truncated query body"))?;
    if text.contains(&0) {
        return Err(HandshakeError::Protocol(
            "query message contains embedded NUL",
        ));
    }
    std::str::from_utf8(text).map_err(|_| HandshakeError::Protocol("query text is not valid UTF-8"))
}

/// 接続を閉じる応答を書く前に、トランザクションを破棄する。
fn discard_txn_before_close(txn: &mut Option<engine::sql::transaction::SessionTransaction<'_>>) {
    if let Some(txn) = txn.as_mut() {
        txn.fail_unrecoverable();
    }
}

/// [`post_auth_loop`] が次の要求の型バイトを待つ（SQL-31・TASK-221）。
///
/// 明示トランザクションが `Active` の間は、持続時間上限を受信待ちの期限にする。期限に達したら
/// `SessionTransaction::release_if_expired` でライタを解放し、応答は送らずに（次の文／`COMMIT` に
/// `54000` が返る）、接続を維持したまま受信待ちを続ける。
///
/// - WIRE-5 の無通信上限は不変: 解放した後は、この関数へ入った時点から数えた `base_timeout` を
///   期限にして待ち、過ぎたら応答なしで切断する（I/O エラー）。
/// - 失敗の後も `ROLLBACK TO` のためにライタを持つ状態は `Active` と同じ。ライタを解放済みの
///   `Failed` は、`Idle` と同じく期限を張らずに `base_timeout` で待つ。
fn read_next_frame_header<S: WireStream + DeadlineBound>(
    stream: &mut S,
    txn: &mut Option<engine::sql::transaction::SessionTransaction<'_>>,
    base_timeout: Option<Duration>,
) -> Result<Option<u8>> {
    let waiting_since = Instant::now();
    let mut limit_reached = false;
    loop {
        if let Some(t) = txn.as_mut() {
            t.release_if_expired();
        }
        let txn_deadline = txn
            .as_ref()
            .and_then(|t| t.remaining_duration())
            .map(|r| deadline_after(Instant::now(), r));
        let deadline = match txn_deadline {
            Some(d) => Some(d),
            None if limit_reached => base_timeout.map(|b| deadline_after(waiting_since, b)),
            None => None,
        };
        let _deadline = deadline.map(FrameDeadlineGuard::set);
        match framing::read_typed_frame_header(stream) {
            Ok(header) => return Ok(header),
            // 上限に達した。次の反復の先頭で `release_if_expired` がライタを解放する。
            Err(FrameError::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) && txn_deadline.is_some_and(|d| Instant::now() >= d) =>
            {
                limit_reached = true;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// `negotiate_startup`・`read_password_message`・`post_auth_loop` いずれのエラーも
/// ここへ集約して応答を分岐する（WIRE-4/WIRE-10）。
///
/// - `sqlstate()` が `Some`（`Protocol`・`Frame(TooLarge)`・`Frame(Malformed)`）:
///   固定の英語メッセージで ErrorResponse を送ってから切断する（送信失敗は無視。
///   相手が既に切断していれば送信自体が失敗しうるが、その場合も fail-closed に
///   切断で終わる）。`Frame` 由来のメッセージは `FrameError::client_message()` を、
///   `Protocol` 由来は呼び出し元が渡す `fallback_message` を用いる（`Protocol` は
///   フレーミング外の構文違反であり、`FrameError` に対応するメッセージを持たない
///   ため）。
/// - `Frame(Truncated)`: 相手が既に切断しているため応答を送らずに `Ok(())`。
/// - `Io`: サーバー側の異常として `Err` をそのまま返す（呼び出し元の
///   `server::accept_loop` がログに残す）。
fn respond_and_close<S: WireStream>(
    stream: &mut S,
    err: HandshakeError,
    fallback_message: &str,
) -> io::Result<()> {
    match err {
        HandshakeError::Io(e) => Err(e),
        HandshakeError::Frame(FrameError::Truncated) => Ok(()),
        HandshakeError::Frame(frame_err) => {
            if let Some(class) = frame_err.error_class() {
                let _ = write_error_response(stream, class, frame_err.client_message());
            }
            Ok(())
        }
        HandshakeError::Protocol(_) => {
            let _ = write_error_response(stream, ErrorClass::ProtocolViolation, fallback_message);
            Ok(())
        }
    }
}

/// 1 接続ぶんのハンドシェイク・認証・最小クエリループ全体。
/// `server::accept_loop_with_limiter` の接続受け付けスレッドから呼ばれる。
/// 戻り値の `Err` はネットワーク I/O 異常（クライアント切断・読み取りタイムアウト等）を表し、
/// 呼び出し元はログのみでスレッドを終了してよい（他接続には影響させない）。
///
/// 受信の待ちには次の上限があり、早いほうで切れる（どれも応答なしで閉じ、`Err` を返す）。
///
/// - 読み取りタイムアウト: 呼び出し元がソケットへ設定した値。認証の前後で同じ（WIRE-5）。
/// - 認証の完了まで: 接続を受け取ってから最初の `ReadyForQuery` の前までの受信の合計で 60 秒。固定値で、
///   この関数を直接呼ぶ組み込みの利用にも効く。
/// - トランザクションの残り時間: 明示トランザクションの 1 通の受信（SQL-31・TASK-221）。要求を待つ間に
///   過ぎたときは、ライタを放して接続を残す（[`read_next_frame_header`]）。
///
/// 対応: TASK-69（WIRE-5）。旧 3 引数シグネチャ（`post_auth_idle_timeout` を直接受け取る形）は
/// [`handle_connection`]（deprecated 互換ラッパー）として維持する。
///
/// `engine` が `None` の場合、簡易クエリには `0A000`（未実装）を返す。`Some` を渡す新規エントリポイントは
/// [`handle_connection_with_engine`]（TASK-73・WIRE-1）。
pub fn handle_connection_bounded(stream: TcpStream, store: &UserStore) -> io::Result<()> {
    handle_connection_inner(stream, store, None)
}

/// engine（SQL 表層）を接続した簡易クエリ実行経路（TASK-73・WIRE-1）。
/// `server::accept_loop_with_engine` の接続受け付けスレッドから呼ばれる。
/// 認証・ハンドシェイクの契約は [`handle_connection_bounded`] と同一で、簡易
/// クエリ（'Q'）の実処理だけが `engine::core::EngineCore` へ委譲される点が異なる。
///
/// 認証の完了までの受信の合計は 60 秒で切れる（[`handle_connection_bounded`] と同じ）。
pub fn handle_connection_with_engine(
    stream: TcpStream,
    store: &UserStore,
    engine: &engine::core::EngineCore,
) -> io::Result<()> {
    handle_connection_inner(stream, store, Some(engine))
}

/// TLS opt-in を含む公開入口（Issue #966）。`tls` が `Some` の場合に限り
/// `SSLRequest` へ `'S'` を返し、`crate::tls::server_handshake::
/// perform_server_handshake` を実行してから以後の pg wire メッセージを
/// `crate::tls::stream::TlsStream` 上で処理する。`None` の場合は
/// [`handle_connection_bounded`]／[`handle_connection_with_engine`] と
/// ビット単位で同一の平文経路になる（受入基準 2）。
///
/// **`--tls-mode` opt-in（Issue #967）**: 本関数は常に
/// [`TlsMode::Allow`]（`SSLRequest` を経ない平文 StartupMessage も受理する。
/// #966 時点の既存挙動）で [`handle_connection_with_tls_mode`] へ委譲する
/// 後方互換ラッパーとして維持する（AGENTS.md 公開 API 互換方針）。CLI から
/// `--tls-mode require` を選んだ場合の平文拒否経路は新規エントリポイント
/// [`handle_connection_with_tls_mode`] が担う。
///
/// 認証の完了までの受信の合計は 60 秒で切れる（[`handle_connection_bounded`] と同じ）。
pub fn handle_connection_with_options(
    stream: TcpStream,
    store: &UserStore,
    engine: Option<&engine::core::EngineCore>,
    tls: Option<Arc<crate::tls::server_handshake::TlsServerConfig>>,
) -> io::Result<()> {
    handle_connection_with_tls_mode(stream, store, engine, tls, TlsMode::Allow)
}

/// TLS opt-in と平文接続ポリシー（[`TlsMode`]）の双方を含む新しい公開入口
/// （Issue #967。`server::accept_loop_with_tls_mode` から呼ばれる想定）。
///
/// `tls` が `None` の場合、`mode` は無視され [`handle_connection_bounded`]／
/// [`handle_connection_with_engine`] とビット単位で同一の平文経路になる
/// （TLS を CLI で構成していない構成は `--tls-mode` の意味を持たない）。
/// `tls` が `Some` の場合、`mode` が [`TlsMode::Require`] なら `SSLRequest`
/// を経ない平文 StartupMessage を `08P01` で拒否する（受入基準 3。
/// startup パラメータを解釈する前に拒否する。D8）。
///
/// 認証の完了までの受信の合計（TLS ハンドシェイクを含む）は 60 秒で切れる（[`handle_connection_bounded`] と同じ）。
pub fn handle_connection_with_tls_mode(
    stream: TcpStream,
    store: &UserStore,
    engine: Option<&engine::core::EngineCore>,
    tls: Option<Arc<crate::tls::server_handshake::TlsServerConfig>>,
    mode: TlsMode,
) -> io::Result<()> {
    handle_connection_inner_with_tls(
        stream,
        store,
        engine,
        tls,
        mode,
        crate::limits::SessionLimits::default(),
        crate::limits::AUTHENTICATION_TIMEOUT,
    )
}

/// 起動時 CLI で解決済みの接続単位上限（[`crate::limits::SessionLimits`]。Issue #2454・
/// WIRE-25 ポインタ）を適用する公開入口。`server::accept_loop_with_session_limits` の
/// 接続スレッドから呼ばれる。[`handle_connection_with_tls_mode`] は
/// `SessionLimits::default()`（従来のコンパイル時定数）でこの経路と同一動作になる。
///
/// 認証の完了までの受信の合計は 60 秒で切れる（[`handle_connection_bounded`] と同じ）。
pub fn handle_connection_with_session_limits(
    stream: TcpStream,
    store: &UserStore,
    engine: Option<&engine::core::EngineCore>,
    tls: Option<Arc<crate::tls::server_handshake::TlsServerConfig>>,
    mode: TlsMode,
    session_limits: crate::limits::SessionLimits,
) -> io::Result<()> {
    handle_connection_inner_with_tls(
        stream,
        store,
        engine,
        tls,
        mode,
        session_limits,
        crate::limits::AUTHENTICATION_TIMEOUT,
    )
}

/// 認証の結果（成功時の `PolicyContext`、または失敗〔`ErrorResponse` は
/// [`authenticate`] 内で既に送出済みで、呼び出し元は接続を閉じるだけでよい〕）。
enum AuthOutcome {
    Success(AuthenticatedPrincipal),
    Failure,
}

/// 認証に成功した主体（接続のテナントの `PolicyContext` と、主体の種別）。
struct AuthenticatedPrincipal {
    ctx: engine::policy::PolicyContext,
    kind: PrincipalKind,
}

/// 認証主体の種別。users ファイルのユーザーと、カタログのロール（Issue #2233）。
enum PrincipalKind {
    /// users ファイルのユーザー（従来の経路。主体の名前は startup の user そのもの）。
    UsersFile,
    /// カタログのロール。テナントはロールの所属から決まる（クライアントの申告は使わない）。
    CatalogRole(CatalogPrincipal),
    /// 同名のカタログのロールへ対応づけた users ファイルのユーザー（Issue #1971）。束縛・属性の判定は
    /// `CatalogRole` と共通だが、DDL 権限の付与は users ファイルの経路（`--ddl-allowed-users`）に従う。
    UsersFileBound(CatalogPrincipal),
}

/// 認証済みのカタログのロール。検証の後の判定（LOGIN 属性・`CONNECTION LIMIT`）と、セッションへの
/// 束縛に使う。
struct CatalogPrincipal {
    role_id: u64,
    role_name: String,
    login: bool,
    connection_limit: i32,
    /// users ファイル経路で、テナントのブートストラップ済みマーカーがあるか（Issue #2238）。真なら
    /// `allow_ddl` は `--ddl-allowed-users` と永続の DDL フラグの積で決める。
    bootstrapped: bool,
    /// 初期ロールの全権限（オブジェクト権限の所有者相当。DDL は含まない。経路を問わず束縛時に写す）。
    all_object_privileges: bool,
    /// 初期ロールの永続の DDL フラグ。
    ddl_flag: bool,
}

impl CatalogPrincipal {
    /// users ファイルのユーザーを同名ロールへ対応づけた結果から作る（Issue #1971・#2238）。
    fn from_bound(b: auth::users_file_role::BoundUsersFileRole) -> Self {
        Self {
            role_id: b.role_id,
            role_name: b.role_name,
            login: b.login,
            connection_limit: b.connection_limit,
            bootstrapped: b.bootstrapped,
            all_object_privileges: b.all_object_privileges,
            ddl_flag: b.ddl_flag,
        }
    }
}

/// `store.auth_method()` に応じて cleartext／SCRAM-SHA-256 のいずれかの認証
/// フローを実行する（Issue #940・WIRE-18・TASK-222。サーバー全体で 1 方式に
/// 固定し、ユーザーごとには切り替えない設計）。`AuthenticationOk` 以降の
/// 共通シーケンスは呼び出し元（[`handle_connection_inner`]）が担う。
fn authenticate<S: WireStream>(
    stream: &mut S,
    store: &UserStore,
    engine: Option<&engine::core::EngineCore>,
    username: &str,
) -> Result<AuthOutcome> {
    match store.auth_method() {
        AuthMethod::Cleartext => authenticate_cleartext(stream, store, engine, username),
        AuthMethod::ScramSha256 => authenticate_scram(stream, store, engine, username),
    }
}

/// ポインタ: TASK-67・WIRE-3。既存の cleartext password フロー。
fn authenticate_cleartext<S: WireStream>(
    stream: &mut S,
    store: &UserStore,
    engine: Option<&engine::core::EngineCore>,
    username: &str,
) -> Result<AuthOutcome> {
    write_authentication_cleartext_password(stream)?;
    let password = read_password_message(stream)?;
    match auth::users_file_role::verify_and_bind(store, engine, username, &password) {
        Err(_failure) => {
            write_error_response(stream, ErrorClass::AuthInvalid, auth::AuthFailure::MESSAGE)?;
            Ok(AuthOutcome::Failure)
        }
        // cleartext 方式はカタログのロールのパスワードを照合しない（`:` を含む識別子は users ファイルに
        // 存在できず、未知ユーザーとして同じ `28P01` になる。Issue #2233・J5）。users ファイルのユーザーは、
        // カタログが正のテナントでは同名ロールへ対応づける（Issue #1971。失敗は上の `Err` と同じ応答）。
        Ok((ctx, binding)) => Ok(AuthOutcome::Success(AuthenticatedPrincipal {
            ctx,
            kind: users_file_kind(binding),
        })),
    }
}

/// users ファイルの対応づけ結果を主体の種別へ写す（`Reject` は呼び出し側が失敗へ畳むため、ここへは
/// 来ない。万一来ても権限を広げない未束縛へは倒さず、束縛しない種別を返さない設計上 `UsersFile`）。
fn users_file_kind(binding: auth::users_file_role::UsersFileBinding) -> PrincipalKind {
    match binding {
        auth::users_file_role::UsersFileBinding::Bound(b) => {
            PrincipalKind::UsersFileBound(CatalogPrincipal::from_bound(b))
        }
        _ => PrincipalKind::UsersFile,
    }
}

/// SCRAM-SHA-256（RFC 5802／RFC 7677）の SASL 往復（Issue #940・WIRE-18・
/// TASK-222）。未知ユーザーはモック検証子（`scram::mock_verifier`）で
/// 同一手順を最後まで実行し、固定遅延（`client-final` 検証開始時点から
/// [`auth::AUTH_FAILURE_DELAY`]）・同一のエラー応答で列挙攻撃を防ぐ。
/// TLS 接続かつ `tls-server-end-point`（[`crate::wire_stream::WireStream::
/// tls_server_end_point`]）を算出できた場合に限り SCRAM-SHA-256-PLUS
/// （`p=tls-server-end-point`）も提示・受理する（Issue #970）。それ以外
/// （TLS 未接続・非対応の署名アルゴリズム・提示無効化設定）では従来どおり
/// `-PLUS`／`p=<cb-name>` を提示・受理しない（`08P01`）。
fn authenticate_scram<S: WireStream>(
    stream: &mut S,
    store: &UserStore,
    engine: Option<&engine::core::EngineCore>,
    username: &str,
) -> Result<AuthOutcome> {
    // この接続でチャネルバインディングを提供できるか（TLS 接続かつ
    // `tls-server-end-point` を算出できた場合のみ `Some`。TLS 未接続・
    // 非対応の署名アルゴリズム・提示無効化設定はいずれも `None` に畳み込み
    // 済み。Issue #970・WIRE-18）。
    let cb_end_point: Option<Vec<u8>> = stream.tls_server_end_point().map(|b| b.to_vec());
    let server_offers_plus = cb_end_point.is_some();

    write_authentication_sasl(stream, server_offers_plus)?;

    let (selected_plus, client_first_body) =
        read_sasl_initial_response(stream, server_offers_plus)?;
    let parse_client_first_fn = if server_offers_plus {
        scram::parse_client_first_with_cbind
    } else {
        scram::parse_client_first
    };
    let client_first = match parse_client_first_fn(&client_first_body) {
        Ok(c) => c,
        Err(scram::ScramError::ChannelBindingRequested) => {
            write_error_response(
                stream,
                ErrorClass::ProtocolViolation,
                "channel binding is not supported on this connection",
            )?;
            return Ok(AuthOutcome::Failure);
        }
        Err(_) => {
            write_error_response(
                stream,
                ErrorClass::ProtocolViolation,
                "malformed SASL message",
            )?;
            return Ok(AuthOutcome::Failure);
        }
    };

    // チャネルバインディングの交渉（RFC 5802 §6・§7。ユーザーの存在に
    // 依存しない純粋関数のため、mock 検証子の計算前・server-first 送出前に
    // 判定してよい。ダウングレード検出（PLUS 提示時に `y` を選ぶ）を含め、
    // 失敗はすべて同一の 08P01 応答へ収束させる）。
    let channel_binding = match scram::negotiate_channel_binding(
        selected_plus,
        &client_first.cbind_flag,
        server_offers_plus,
    ) {
        Ok(cb) => cb,
        Err(scram::ScramError::ChannelBindingRequested) => {
            write_error_response(
                stream,
                ErrorClass::ProtocolViolation,
                "channel binding is not supported on this connection",
            )?;
            return Ok(AuthOutcome::Failure);
        }
        Err(_) => {
            write_error_response(
                stream,
                ErrorClass::ProtocolViolation,
                "channel binding negotiation failed",
            )?;
            return Ok(AuthOutcome::Failure);
        }
    };
    // `negotiate_channel_binding` の判定表上、`TlsServerEndPoint` は
    // `server_offers_plus`（＝`cb_end_point.is_some()`）が真の場合にしか
    // 返らない。
    let cbind_data: Vec<u8> = match channel_binding {
        scram::ChannelBinding::None => Vec::new(),
        scram::ChannelBinding::TlsServerEndPoint => cb_end_point.clone().unwrap_or_default(),
    };

    // モック検証子の生成コストが
    // 既知/未知ユーザー間で非対称だと、`AuthenticationSASLContinue` 到着まで
    // の時間差でユーザー存在を列挙されうる（既知ユーザーは保存済み検証子の
    // `clone` のみ、未知ユーザーは `mock_verifier` が HMAC-SHA256 を 3 回
    // 実行してから決まる）。`scram_lookup` の分岐に関わらず必ず
    // `mock_verifier` を計算してから分岐することで、既知/未知いずれの経路も
    // 同じ計算量（`mock_verifier` 相当のコスト＋高々 1 回の `clone`）を
    // `server-first` 送出前に必ず消費させる（列挙攻撃対策。
    // ポインタ: WIRE-2, WIRE-3）。
    let Some(mock_key) = store.scram_mock_key() else {
        // 構造的に到達しないはずの分岐（`ScramSha256` は `UserStore::require_scram`
        // 経由でのみ選ばれ、その関数は必ずモック鍵を設定する）だが、
        // fail-closed に認証失敗として扱う（`unwrap`/`expect` でパニックさせない）。
        write_error_response(stream, ErrorClass::AuthInvalid, auth::AuthFailure::MESSAGE)?;
        return Ok(AuthOutcome::Failure);
    };
    let mock = scram::mock_verifier(mock_key, username, scram::SCRAM_ITERATIONS);
    // 経路の振り分けは user の形（ログイン識別子の正規形か）だけで決め、存在には依存させない
    // （存在のオラクルにならない。Issue #2233・J5）。カタログの経路で不在・期限切れ・検証子なし・
    // 検索失敗・検証子の解析失敗は、すべてモック検証子（`success == false`）へ畳み込み、同じ
    // `28P01` と `AUTH_FAILURE_DELAY` へ収束させる（早期 return しない）。
    let mut catalog_principal: Option<CatalogPrincipal> = None;
    // ブートストラップ済みテナントの素の username でカタログの検証子を使ったとき、そのロール ID。
    let mut catalog_verifier_role_id: Option<u64> = None;
    let (tenant_id, verifier) = if engine::core::EngineCore::is_login_identifier(username) {
        match resolve_catalog_scram(engine, username) {
            Some((c, v)) => {
                let tenant = c.tenant_id.clone();
                catalog_principal = Some(CatalogPrincipal {
                    role_id: c.role_id,
                    role_name: c.role_name,
                    login: c.login,
                    connection_limit: c.connection_limit,
                    bootstrapped: false,
                    all_object_privileges: c.initial_privileges.all_object_privileges,
                    ddl_flag: c.initial_privileges.ddl,
                });
                (Some(tenant), v)
            }
            None => (None, mock),
        }
    } else {
        // 経路はファイルの行（テナント）から決め、カタログを先に引く。ファイルに検証子が無くても、
        // ブートストラップ済みならカタログのロールの検証子で照合できる（Issue #2238）。ロールの検証子が
        // 使えない（不在・期限切れ・検証子なし・不正・読み取り失敗）ときはモック検証子へ倒し、同じ
        // `28P01`・同じ遅延へ収束させる。
        match store.tenant_of(username) {
            Some(tenant) => match catalog_scram_for_users_file(engine, tenant, username) {
                CatalogScram::NotBootstrapped => match store.scram_lookup(username) {
                    Some((t, v)) => (Some(t.to_string()), v.clone()),
                    None => (None, mock),
                },
                CatalogScram::Verifier(role_id, cv) => {
                    catalog_verifier_role_id = Some(role_id);
                    (Some(tenant.to_string()), cv)
                }
                CatalogScram::Unusable => (None, mock),
            },
            None => (None, mock),
        }
    };

    let server_nonce_raw = auth::read_urandom(18)?;
    let server_nonce_b64 = base64_std::encode(&server_nonce_raw);
    let combined_nonce = format!("{}{server_nonce_b64}", client_first.client_nonce);

    let server_first =
        scram::build_server_first(&combined_nonce, &verifier.salt, verifier.iterations);
    write_authentication_sasl_continue(stream, &server_first)?;

    let client_final_body = read_sasl_response(stream)?;
    let client_final = match scram::parse_client_final(&client_final_body) {
        Ok(c) => c,
        Err(_) => {
            write_error_response(
                stream,
                ErrorClass::ProtocolViolation,
                "malformed SASL message",
            )?;
            return Ok(AuthOutcome::Failure);
        }
    };

    // 固定遅延の起点は client-final の検証開始時点（構文違反〔上記〕は
    // 遅延の対象外。意味上の不一致〔以下〕はすべて同一の失敗応答・遅延へ
    // 収束させる）。
    let verify_start = std::time::Instant::now();

    // `c=` の期待値は `cbind-input = gs2-header ‖ cbind-data`（RFC 5802 §5・
    // RFC 5929 §4）。`cbind_data` はサーバー側が独立に算出した
    // `tls-server-end-point`（クライアントが送った `c=` から逆算しない。
    // Issue #970）であり、`channel_binding == None` の場合は空（既存
    // 契約とビット同一）。
    let mut expected_cbind_input =
        Vec::with_capacity(client_first.gs2_header.len() + cbind_data.len());
    expected_cbind_input.extend_from_slice(&client_first.gs2_header);
    expected_cbind_input.extend_from_slice(&cbind_data);
    let expected_channel_binding_b64 = base64_std::encode(&expected_cbind_input);
    let nonce_and_binding_match = client_final.channel_binding_b64 == expected_channel_binding_b64
        && client_final.nonce == combined_nonce;

    let client_final_no_proof = scram::client_final_without_proof_with_cbind(
        &client_first.gs2_header,
        &cbind_data,
        &combined_nonce,
    );
    let auth_message = scram::compute_auth_message(
        &client_first.client_first_bare,
        &server_first,
        &client_final_no_proof,
    );
    let verification = scram::verify_client_final(&verifier, &auth_message, &client_final.proof);

    let mut success = nonce_and_binding_match && verification.ok && tenant_id.is_some();

    // 証明の検証が通った後、セッション開始前にカタログのロールを再取得して判定し直す（Issue #2233）。
    // server-first 送信前に読んだ属性は client-final 待ちの間に古くなりうる（`NOLOGIN`・`CONNECTION LIMIT`・
    // `VALID UNTIL`・パスワード変更・ロールの削除／改名）ため、同じ識別子が同じロール ID・テナント・検証子を
    // 指し、期限内であることを確認する。再取得の失敗・不一致はすべて通常の認証失敗（`28P01`・同じ遅延）へ
    // 畳み、ロールの存在情報を漏らさない（fail-closed）。
    if success {
        if let Some(p) = catalog_principal.as_mut() {
            if refresh_catalog_principal(engine, username, p, tenant_id.as_deref(), &verifier)
                .is_none()
            {
                success = false;
            }
        }
    }

    // users ファイルのユーザーは、証明の検証が通った後に同名ロールへ対応づける（Issue #1971）。対応づけの
    // 失敗（カタログが正のテナントで同名ロールが無い・期限切れ・読み取り失敗）は、誤パスワードと同じ
    // `success = false` に畳み、同じ `28P01`・同じ遅延へ収束させる（パスワードを知らない相手に区別させない）。
    let mut users_file_principal: Option<CatalogPrincipal> = None;
    if success && catalog_principal.is_none() {
        let tenant = tenant_id.as_deref().unwrap_or_default();
        match auth::users_file_role::bind_users_file_user(engine, tenant, username) {
            auth::users_file_role::UsersFileBinding::Unbound => {}
            auth::users_file_role::UsersFileBinding::Bound(b) => {
                // カタログの検証子で照合したときは、証明の後に再取得した値が同じロール ID・同じ検証子で
                // あることを確かめる（待機中のパスワード変更・ロールの削除／再作成を許さない。fail-closed）。
                let unchanged = match catalog_verifier_role_id {
                    None => true,
                    Some(id) => {
                        b.bootstrapped
                            && b.role_id == id
                            && scram::ScramVerifier::parse(&b.scram_verifier)
                                .map(|cur| {
                                    cur.salt == verifier.salt
                                        && cur.iterations == verifier.iterations
                                        && cur.stored_key == verifier.stored_key
                                        && cur.server_key == verifier.server_key
                                })
                                .unwrap_or(false)
                    }
                };
                if unchanged {
                    users_file_principal = Some(CatalogPrincipal::from_bound(b));
                } else {
                    success = false;
                }
            }
            auth::users_file_role::UsersFileBinding::Reject => success = false,
        }
    }

    let elapsed = verify_start.elapsed();
    if !success && elapsed < auth::AUTH_FAILURE_DELAY {
        std::thread::sleep(auth::AUTH_FAILURE_DELAY - elapsed);
    }

    if !success {
        write_error_response(stream, ErrorClass::AuthInvalid, auth::AuthFailure::MESSAGE)?;
        return Ok(AuthOutcome::Failure);
    }

    write_authentication_sasl_final(
        stream,
        &scram::build_server_final_success(&verification.server_signature),
    )?;

    // `success` が真の時点で `tenant_id` は必ず `Some`（上の `&&` 条件）。
    let tenant_id = tenant_id.ok_or(HandshakeError::Protocol("unreachable: missing tenant_id"))?;
    let ctx = auth::session_policy_context(&tenant_id)
        .map_err(|_| HandshakeError::Protocol("policy context rejected tenant_id"))?;
    let kind = match (catalog_principal, users_file_principal) {
        (Some(p), _) => PrincipalKind::CatalogRole(p),
        (None, Some(p)) => PrincipalKind::UsersFileBound(p),
        (None, None) => PrincipalKind::UsersFile,
    };
    Ok(AuthOutcome::Success(AuthenticatedPrincipal { ctx, kind }))
}

/// ブートストラップ済みテナントの素の username に対する SCRAM 検証子の解決結果（Issue #2238）。
enum CatalogScram {
    /// マーカーが無い（または engine が無い・引けない）。従来どおりファイルの検証子で照合する。
    NotBootstrapped,
    /// カタログのロールの検証子（ロール ID つき）。
    Verifier(u64, scram::ScramVerifier),
    /// カタログが正だが、使える検証子が無い（不在・期限切れ・検証子なし・不正）。モックへ倒す。
    Unusable,
}

/// users ファイルの行（`tenant`）の素の username について、カタログが正なら SCRAM 検証子を引く。
/// 読み取りの失敗は `Unusable`（モックへ倒す。fail-closed。固定文言で記録し、テナント・名前は出さない）。
fn catalog_scram_for_users_file(
    engine: Option<&engine::core::EngineCore>,
    tenant: &str,
    username: &str,
) -> CatalogScram {
    let Some(engine) = engine else {
        return CatalogScram::NotBootstrapped;
    };
    match engine.resolve_users_file_role(tenant, username) {
        Ok(engine::core::UsersFileRoleBinding::Role(c)) if c.bootstrapped => {
            if c.is_expired() || c.scram_verifier.is_empty() {
                return CatalogScram::Unusable;
            }
            match scram::ScramVerifier::parse(&c.scram_verifier) {
                Ok(v)
                    if v.iterations == scram::SCRAM_ITERATIONS
                        && v.salt.len() == scram::SALT_LEN =>
                {
                    CatalogScram::Verifier(c.role_id, v)
                }
                _ => CatalogScram::Unusable,
            }
        }
        // マーカーのあるテナントで同名ロールが無い。ファイルの検証子で証明させず、モックへ倒す。
        Ok(engine::core::UsersFileRoleBinding::Missing) => CatalogScram::Unusable,
        Ok(_) => CatalogScram::NotBootstrapped,
        Err(_) => {
            engine::log_stderr!(
                "wire-server: role catalog lookup failed during authentication; treating as authentication failure"
            );
            CatalogScram::Unusable
        }
    }
}

/// 認証成功直前にカタログのロールを再取得し、最新の `LOGIN`・`CONNECTION LIMIT` を `principal` へ反映する。
/// ロールの不在・読み取り失敗・ロール ID／テナント／検証子の不一致・`VALID UNTIL` 超過は `None`
/// （呼び出し側が認証失敗へ倒す）。`LOGIN` 属性そのものはここでは拒否しない（検証の後の `28000` で扱う）。
fn refresh_catalog_principal(
    engine: Option<&engine::core::EngineCore>,
    identifier: &str,
    principal: &mut CatalogPrincipal,
    tenant_id: Option<&str>,
    verified: &scram::ScramVerifier,
) -> Option<()> {
    let engine = engine?;
    let fresh = engine.resolve_login_role(identifier).ok()??;
    if fresh.role_id != principal.role_id
        || tenant_id != Some(fresh.tenant_id.as_str())
        || fresh.is_expired()
    {
        return None;
    }
    let current = scram::ScramVerifier::parse(&fresh.scram_verifier).ok()?;
    if current.salt != verified.salt
        || current.iterations != verified.iterations
        || current.stored_key != verified.stored_key
        || current.server_key != verified.server_key
    {
        return None;
    }
    principal.login = fresh.login;
    principal.connection_limit = fresh.connection_limit;
    Some(())
}

/// カタログのロールの SCRAM 検証子を引く。照合に使える（存在し・期限内で・検証子が正しい形の）ときだけ
/// `Some`。それ以外（不在・期限切れ・検証子なし・検索失敗・解析失敗）は `None`（呼び出し側がモックへ
/// 倒す）。`LOGIN` 属性はここでは見ない（検証の後に `28000` で拒否するため。Issue #2233・J2・J5）。
fn resolve_catalog_scram(
    engine: Option<&engine::core::EngineCore>,
    identifier: &str,
) -> Option<(engine::core::LoginRoleCredentials, scram::ScramVerifier)> {
    let engine = engine?;
    let creds = match engine.resolve_login_role(identifier) {
        Ok(found) => found?,
        Err(_) => {
            // 識別子・テナントは記録しない（固定文言）。
            engine::log_stderr!(
                "wire-server: role catalog lookup failed during authentication; treating as authentication failure"
            );
            return None;
        }
    };
    if creds.is_expired() || creds.scram_verifier.is_empty() {
        return None;
    }
    let verifier = scram::ScramVerifier::parse(&creds.scram_verifier).ok()?;
    if verifier.iterations != scram::SCRAM_ITERATIONS || verifier.salt.len() != scram::SALT_LEN {
        return None;
    }
    Some((creds, verifier))
}

fn handle_connection_inner(
    stream: TcpStream,
    store: &UserStore,
    engine: Option<&engine::core::EngineCore>,
) -> io::Result<()> {
    // `tls: None` のため `mode` は意味を持たない（`handle_connection_inner_with_tls`
    // ドキュメント参照）。既存呼び出し元とのビット単位互換のため `Allow` を渡す。
    handle_connection_inner_with_tls(
        stream,
        store,
        engine,
        None,
        TlsMode::Allow,
        crate::limits::SessionLimits::default(),
        crate::limits::AUTHENTICATION_TIMEOUT,
    )
}

/// [`negotiate_startup_or_upgrade`] の戻り値。
enum PreTlsOutcome {
    /// StartupMessage を受理した（TLS へ昇格しない。`SSLRequest` を送らない
    /// クライアント、または `tls` 未設定時の従来経路）。
    Ready(StartupParams),
    /// `SSLRequest` を受理し、TLS へ昇格すべき（Issue #966）。
    UpgradeTls,
    /// `mode == TlsMode::Require` の下で、`SSLRequest` を経ない平文
    /// StartupMessage を受けた（Issue #967・受入基準 3・D8）。startup
    /// パラメータは解釈しない（`parse_startup_params` を呼ばない）。
    PlaintextRejected,
}

/// `tls` opt-in 時の `SSLRequest`/`GSSENCRequest`/StartupMessage 受理
/// （Issue #966・#967）。既存の [`negotiate_startup`]（TLS 未設定時に使う。
/// ビット単位で不変）と受理判定は同じだが、`SSLRequest` を受けた時点で
/// `'N'` を返さず [`PreTlsOutcome::UpgradeTls`] を返す点、および
/// `mode == TlsMode::Require` の下で平文 StartupMessage を
/// [`PreTlsOutcome::PlaintextRejected`] として拒否する点が異なる（応答は
/// 呼び出し元が組み立てる）。GSSENC は TLS 昇格の対象外のまま `'N'`
/// （既存契約を維持。`mode` に関わらず同一）。
fn negotiate_startup_or_upgrade<S: WireStream + DeadlineBound>(
    stream: &mut S,
    mode: TlsMode,
) -> Result<PreTlsOutcome> {
    // `SSLRequest` を受けた時点で即座に `UpgradeTls` を返す（呼び出し元が
    // 制御を引き継ぐ）ため、平文経路の `negotiate_startup` と異なり
    // `ssl_seen` フラグは不要 ―― この関数の同一呼び出し内で `SSLRequest` を
    // 2 回受け取ることは構造的に起こらない。
    let mut gssenc_seen = false;
    loop {
        let body = framing::read_startup_frame(stream)?;
        let code_bytes: [u8; 4] = body
            .get(0..4)
            .and_then(|s| s.try_into().ok())
            .ok_or(HandshakeError::Protocol("truncated startup code"))?;
        let code = i32::from_be_bytes(code_bytes);

        match code {
            SSL_REQUEST_CODE => {
                return Ok(PreTlsOutcome::UpgradeTls);
            }
            GSSENC_REQUEST_CODE if !gssenc_seen => {
                gssenc_seen = true;
                write_ssl_no_response(stream)?;
                continue;
            }
            GSSENC_REQUEST_CODE => {
                return Err(HandshakeError::Protocol("repeated SSL/GSSENC negotiation"));
            }
            CANCEL_REQUEST_CODE => {
                return Err(HandshakeError::Protocol(
                    "cancel request (not supported on this path)",
                ));
            }
            PROTOCOL_VERSION_3_0 => {
                // D8（Issue #967）: `require` では平文 StartupMessage の
                // パラメータを一切解釈せずに拒否する（ユーザー名等の
                // untrusted な値を無駄に処理しない）。
                if mode == TlsMode::Require {
                    return Ok(PreTlsOutcome::PlaintextRejected);
                }
                return parse_startup_params(&body[4..]).map(PreTlsOutcome::Ready);
            }
            _ => {
                return Err(HandshakeError::Protocol("unsupported protocol version"));
            }
        }
    }
}

/// TLS 確立後（`TlsStream` 上）の StartupMessage 受理（Issue #966・受入
/// 基準 3）。`SSLRequest`／`GSSENCRequest` はいずれも（初回であっても）
/// `Protocol` エラーとし、平文経路の「2 回目の SSLRequest」と同じ応答契約
/// （[`respond_and_close`] 経由の ErrorResponse・切断）へ倒す。PostgreSQL
/// 本体も TLS 確立後の再ネゴシエーション要求は拒否する。
fn negotiate_after_tls<S: WireStream + DeadlineBound>(stream: &mut S) -> Result<StartupParams> {
    let body = framing::read_startup_frame(stream)?;
    let code_bytes: [u8; 4] = body
        .get(0..4)
        .and_then(|s| s.try_into().ok())
        .ok_or(HandshakeError::Protocol("truncated startup code"))?;
    let code = i32::from_be_bytes(code_bytes);
    match code {
        SSL_REQUEST_CODE | GSSENC_REQUEST_CODE => Err(HandshakeError::Protocol(
            "SSL/GSSENC negotiation is not allowed once TLS is established",
        )),
        CANCEL_REQUEST_CODE => Err(HandshakeError::Protocol(
            "cancel request (not supported on this path)",
        )),
        PROTOCOL_VERSION_3_0 => parse_startup_params(&body[4..]),
        _ => Err(HandshakeError::Protocol("unsupported protocol version")),
    }
}

/// 認証成功後の共通シーケンス（`AuthenticationOk` 以降・[`post_auth_loop`]）。
/// 平文接続（`tls` 未設定分岐）・TLS 確立後の接続
/// （[`handle_tls_upgrade`]）の双方が共有する（Issue #966）。ロジック
/// （分岐・応答内容・順序）は従来の `handle_connection_inner` から一切
/// 変更せず、ストリーム型を `WireStream` へ一般化しただけ。
fn run_authenticated_session<S: WireStream + DeadlineBound>(
    stream: &mut S,
    store: &UserStore,
    engine: Option<&engine::core::EngineCore>,
    params: StartupParams,
    session_limits: crate::limits::SessionLimits,
    auth_deadline: AuthDeadlineGuard,
) -> io::Result<()> {
    let StartupParams {
        user: username,
        database: startup_database,
        time_zone: startup_time_zone,
        row_security: startup_row_security,
        application_name: startup_application_name,
    } = params;
    let outcome = match authenticate(stream, store, engine, &username) {
        Ok(o) => o,
        Err(e) => {
            // `authenticate` の `HandshakeError::Protocol` は `respond_and_close` の `fallback_message` を
            // そのまま ErrorResponse の M フィールドへ使う（`Frame` エラーは `frame_err.client_message()` を
            // 優先するため本分岐の対象外）。cleartext フローの不正な PasswordMessage は
            // `"invalid password message"` を返す契約のため、cleartext/SCRAM 共通の `authenticate()` でも
            // 認証方式ごとに fallback を分けて既定 cleartext 経路の応答を保つ
            // （SCRAM 経路は `"invalid message frame"`）。
            let fallback = match store.auth_method() {
                AuthMethod::Cleartext => "invalid password message",
                AuthMethod::ScramSha256 => "invalid message frame",
            };
            return respond_and_close(stream, e, fallback);
        }
    };
    let AuthenticatedPrincipal { ctx, kind } = match outcome {
        AuthOutcome::Failure => return Ok(()),
        AuthOutcome::Success(p) => p,
    };

    // 読み取りタイムアウトは呼び出し元が設定した値のまま（WIRE-5）。TLS 昇格時は
    // `handle_tls_upgrade` がハンドシェイクの前後で退避・復元する。
    write_authentication_ok(stream)?;
    // WIRE-18・Issue #2233: カタログのロールは、パスワードの検証が通った後にだけ LOGIN 属性・
    // `CONNECTION LIMIT` を判定する（PG の InitPostgres と同じ順序。パスワードを知らない相手には他の失敗と
    // 区別できない）。拒否は AuthenticationOk の後の FATAL（固定文言。テナント・内部 ID を含めない）で、
    // BackendKeyData・ReadyForQuery は送らない。ガードはセッションの寿命の間保持し、どの経路で抜けても
    // drop で接続数が戻る。
    // DDL 権限は users ファイルの経路（`--ddl-allowed-users`）にだけ付ける。ログイン識別子経由の主体には
    // 付けない（Issue #1971・J7。束縛しても DDL 権限は広がらない）。
    let ddl_by_users_file = matches!(
        kind,
        PrincipalKind::UsersFile | PrincipalKind::UsersFileBound(_)
    );
    let (_role_connection_guard, catalog_role) = match kind {
        PrincipalKind::UsersFile => (None, None),
        PrincipalKind::CatalogRole(p) | PrincipalKind::UsersFileBound(p) => {
            if !p.login {
                let msg = crate::error_response::encode_fatal(
                    ErrorClass::AuthRequired,
                    "role is not permitted to log in",
                )
                .map_err(|_| io::Error::other("failed to encode ErrorResponse"))?;
                return stream.write_all(&msg);
            }
            match store.role_connections().try_acquire(
                ctx.tenant_id(),
                p.role_id,
                p.connection_limit,
            ) {
                Ok(guard) => (Some(guard), Some(p)),
                Err(e) => {
                    let (class, text) = match e {
                        auth::role_connections::AcquireError::LimitExceeded => (
                            ErrorClass::ConnectionLimitExceeded,
                            "too many connections for role",
                        ),
                        auth::role_connections::AcquireError::Unavailable => (
                            ErrorClass::InternalError,
                            "could not check connection limit",
                        ),
                    };
                    let msg = crate::error_response::encode_fatal(class, text)
                        .map_err(|_| io::Error::other("failed to encode ErrorResponse"))?;
                    return stream.write_all(&msg);
                }
            }
        }
    };
    // TABLE-33・Issue #1575: StartupMessage の `TimeZone` は認証成功後に解決する（認証前の入力に
    // tzdb の参照結果を観測させない）。解決できない値は AuthenticationOk の後に FATAL `22023`
    // （固定文言・値を含めない）を返して切断する（PG と同じ。BackendKeyData は送らない）。
    let mut session = engine::sql::mode::SessionState::default();
    if let Some(text) = &startup_time_zone {
        match engine::datetime::SessionTimeZone::parse_setting(text) {
            Ok(tz) => session.apply_startup_time_zone(tz),
            Err(_) => {
                let msg = crate::error_response::encode_fatal(
                    ErrorClass::InvalidParameterValue,
                    engine::datetime::INVALID_TIME_ZONE_DETAIL,
                )
                .map_err(|_| io::Error::other("failed to encode ErrorResponse"))?;
                return stream.write_all(&msg);
            }
        }
    }
    // RLS-13・Issue #2278: StartupMessage の `row_security` も認証成功後に解決する。真偽として読めない値は
    // AuthenticationOk の後に FATAL `22023`（固定文言・値を含めない）で切断する（黙って読み捨てると、
    // off を期待するクライアントが部分的な結果を無言で受け取るため。fail-closed）。
    if let Some(text) = &startup_row_security {
        match engine::sql::allowlist::parse_row_security_bool(text) {
            Some(on) => session.apply_startup_row_security(on),
            None => {
                let msg = crate::error_response::encode_fatal(
                    ErrorClass::InvalidParameterValue,
                    engine::sql::allowlist::INVALID_ROW_SECURITY_DETAIL,
                )
                .map_err(|_| io::Error::other("failed to encode ErrorResponse"))?;
                return stream.write_all(&msg);
            }
        }
    }
    // Issue #4529: StartupMessage の `application_name` を認証成功後に束縛する（表示専用。認証・テナント・
    // ロール・権限の判定とログには使わない）。
    if let Some(text) = &startup_application_name {
        session.apply_startup_application_name(text);
    }
    // SQL-71・Issue #1954: 起動時 CLI の `statement_timeout` 既定値を認証成功後に 1 回だけ取り込む
    // （現在値と reset 値の両方。StartupMessage の `statement_timeout` は従来どおり読み捨てる）。
    if let Some(engine) = engine {
        session.apply_default_statement_timeout(engine.default_statement_timeout());
    }
    // SQL-66・Issue #1921: 認証済みテナントの UDF カタログをセッションへロードする（別接続で作った関数・
    // 再起動前に作った関数を呼べるようにする）。カタログ全体が読めなければ fail-closed で接続を拒否する:
    // AuthenticationOk の後に FATAL `XX000`（固定文言。tenant・内部キー・本体を含めない）を返して切断し、
    // BackendKeyData・ReadyForQuery は送らない（TimeZone 不正時と同じ作法）。`engine: None`（後方互換
    // 経路）は SQL 表層が無いため何もしない。
    if let Some(engine) = engine {
        if engine.load_session_udfs(&ctx, &mut session).is_err() {
            let msg = crate::error_response::encode_fatal(
                ErrorClass::InternalError,
                "could not load function catalog",
            )
            .map_err(|_| io::Error::other("failed to encode ErrorResponse"))?;
            return stream.write_all(&msg);
        }
    }
    // BackendKeyData の値そのものはキャンセル要求の照合以外に使わないため、
    // 暗号学的な強さは要求しない。プロセス ID とプロセス内カウンタで十分。
    let pid = std::process::id() as i32;
    let secret = connection_counter();
    write_backend_key_data(stream, pid, secret)?;
    write_parameter_status(
        stream,
        "server_version",
        engine::sql::session_settings::SERVER_VERSION,
    )?;
    write_parameter_status(
        stream,
        "client_encoding",
        engine::sql::session_settings::CLIENT_ENCODING,
    )?;
    write_parameter_status(stream, "TimeZone", session.time_zone().display())?;
    write_ready_for_query(stream, engine::sql::transaction::TransactionStatus::Idle)?;

    // 接続単位のセッション状態（取得モード・宣言的 UDF レジストリ・TimeZone）。
    // `EngineCore` 自体は保持しない（`sql::mode` モジュールドキュメント参照）。
    // 接続単位の明示トランザクション状態（SQL-31・TASK-221）。`session` と同じく
    // 接続終了（drop）で破棄する ―― 未 commit のまま接続が切れた場合、保持中の
    // 共有 `redb::WriteTransaction` は commit されずに abort され、単一ライタの
    // 占有（`writer_gate::WriterPermit`）も解放される。
    let mut txn = engine.map(|e| e.new_session_transaction());
    // 起動時 ParameterStatus で通知した TimeZone を通知済みとして記録する（以後の変化だけを
    // `ready_for_query_frames` が通知する。TABLE-33・Issue #1575）。
    if let Some(t) = txn.as_mut() {
        t.set_reported_time_zone(session.time_zone().display());
    }
    // SQL-23・TASK-202・TASK-203（Issue #899・#902）: DDL 実行権限
    // （`CREATE TABLE`・`DROP TABLE` 共通）は認証成功後（＝`username` が
    // 確定した時点）に 1 回だけ付与する。`PolicyContext`（`ctx`）はテナント ID・
    // 可視性のみを運び認証主体を持たないため、この判定は `ctx` ではなく
    // `store`（`--ddl-allowed-users`）に基づく。SQL 文経由でセッションが自身の
    // 権限を昇格させる経路は構造的に存在しない。
    // ブートストラップ済みテナントの束縛セッションでは、`--ddl-allowed-users` の列挙と永続の DDL フラグの積
    // にする（Issue #2238。CLI へ後から足しても DDL は広がらず、外せば狭まる。fail-closed）。
    if ddl_by_users_file && store.is_ddl_allowed(&username) {
        let persistent_ok = match &catalog_role {
            Some(p) if p.bootstrapped => p.ddl_flag,
            _ => true,
        };
        if persistent_ok {
            session.allow_ddl();
        }
    }
    // TABLE-27・Issue #1715: `search_path` の `"$user"` は、認証成功後に確定した username から
    // 展開する（接続ごとに 1 回だけ設定し、SQL 文から変える経路は持たない。ADR D6）。
    // カタログのロールでは、主体そのものがロールなので生のロール名（修飾子なし）を渡し、ロールの束縛も
    // 行う。users ファイルのユーザーも、カタログが正のテナントでは認証時に同名ロールへ対応づけ済みで、
    // 同じ束縛を行う（Issue #1971。ロールが無いテナントは従来どおり未束縛）。
    match &catalog_role {
        Some(p) => {
            session.set_session_user(&p.role_name);
            session.bind_role_ids(p.role_id, p.role_id);
            // 初期ロールの全権限（SQL-39 (5)）はロールの性質なので、経路を問わず束縛時に写す。DDL は含まない。
            if p.all_object_privileges {
                session.grant_bootstrap_all_privileges();
            }
        }
        None => session.set_session_user(&username),
    }
    // TABLE-27・Issue #1717（ADR D6）: 拡張クエリの Parse は認証コンテキストを受け取らないため、
    // `schema.name` の修飾を解決するテナントを、認証済みの `ctx` から接続に 1 回だけ束縛する
    // （SQL 文経由で変更する経路は無い）。簡易クエリは実行ごとに `ctx` で解決する。
    session.bind_resolution_tenant(ctx.tenant_id());
    session.bind_database_name(startup_database.as_deref());
    // 接続単位の Parse 済みステートメント・portal 保持（Issue #933・#934・
    // TASK-71・WIRE-11）。`session` と同じく接続終了で破棄し、接続間・
    // テナント間で共有しない（`extended_query` モジュールドキュメント参照）。
    let mut extended =
        crate::extended_query::ExtendedQueryState::with_session_limits(session_limits);

    drop(auth_deadline);
    let _send_deadline = txn
        .as_ref()
        .map(|t| SendDeadlineGuard::install(t.writer_hold()));
    match post_auth_loop(stream, &ctx, engine, &mut session, &mut txn, &mut extended) {
        Ok(()) => Ok(()),
        Err(e) => {
            discard_txn_before_close(&mut txn);
            respond_and_close(stream, e, "invalid message frame")
        }
    }
}

/// TLS opt-in と平文接続ポリシー（[`TlsMode`]）を含む接続処理本体
/// （Issue #966・#967）。`tls` が `None` の場合は `mode` を無視し
/// [`negotiate_startup`]（`'N'` 応答。ビット単位で不変）へそのまま委譲し
/// （受入基準 2。TLS を CLI で構成していない構成に `--tls-mode` の意味は
/// 無い）、`Some` の場合のみ [`negotiate_startup_or_upgrade`] へ `mode` を
/// 渡し、`SSLRequest` を検出して `'S'` を返し TLS ハンドシェイクへ進める。
/// `mode == TlsMode::Require` の下で平文 StartupMessage を受けた場合は
/// startup パラメータを解釈せず `08P01` で拒否する（受入基準 3・D8）。
///
/// `auth_timeout` は、ここから認証の完了までの受信の合計の上限。過ぎたら応答なしで閉じる。
fn handle_connection_inner_with_tls(
    stream: TcpStream,
    store: &UserStore,
    engine: Option<&engine::core::EngineCore>,
    tls: Option<Arc<crate::tls::server_handshake::TlsServerConfig>>,
    mode: TlsMode,
    session_limits: crate::limits::SessionLimits,
    auth_timeout: Duration,
) -> io::Result<()> {
    let auth_deadline = AuthDeadlineGuard::set(deadline_after(Instant::now(), auth_timeout));
    let mut stream = crate::liveness::SideBufTcp::new(stream)?;
    let Some(tls_config) = tls else {
        let username = match negotiate_startup(&mut stream) {
            Ok(u) => u,
            Err(e) => return respond_and_close(&mut stream, e, "invalid startup packet"),
        };
        return run_authenticated_session(
            &mut stream,
            store,
            engine,
            username,
            session_limits,
            auth_deadline,
        );
    };

    match negotiate_startup_or_upgrade(&mut stream, mode) {
        Ok(PreTlsOutcome::Ready(username)) => run_authenticated_session(
            &mut stream,
            store,
            engine,
            username,
            session_limits,
            auth_deadline,
        ),
        Ok(PreTlsOutcome::UpgradeTls) => handle_tls_upgrade(
            stream,
            store,
            engine,
            tls_config,
            session_limits,
            auth_deadline,
        ),
        Ok(PreTlsOutcome::PlaintextRejected) => respond_and_close(
            &mut stream,
            HandshakeError::Protocol("plaintext startup rejected (tls-mode=require)"),
            "TLS is required by this server; plaintext connections are not accepted",
        ),
        Err(e) => respond_and_close(&mut stream, e, "invalid startup packet"),
    }
}

/// `SSLRequest` へ `'S'` を返した直後の TLS ハンドシェイク実行と、以後の
/// pg wire メッセージを [`crate::tls::stream::TlsStream`] 上で処理する
/// 経路（Issue #966）。
fn handle_tls_upgrade(
    mut stream: crate::liveness::SideBufTcp,
    store: &UserStore,
    engine: Option<&engine::core::EngineCore>,
    tls_config: Arc<crate::tls::server_handshake::TlsServerConfig>,
    session_limits: crate::limits::SessionLimits,
    auth_deadline: AuthDeadlineGuard,
) -> io::Result<()> {
    // `'S'`（受理）を返す。以後のバイト列は TLS レコードとして扱われる。
    write_all(&mut stream, b"S")?;
    let mut stream = stream.into_socket()?;

    // ハンドシェイク driver（`perform_server_handshake_with`）は
    // `DeadlineReader`/`DeadlineWriter` でソケットの読み書きタイムアウトを
    // 都度上書きし、成功時も `HANDSHAKE_READ_TIMEOUT` 定数のまま残す
    // （#965 の既存設計。呼び出し元での補正が前提）。ここで接続設定値
    // （`server::accept_loop_*` が受理直後に設定した値。WIRE-5）を退避し、
    // ハンドシェイク完了後に再適用することで、受入基準 4（TLS 上でも同じ
    // タイムアウト値が働く）を満たす。
    let saved_read_timeout = stream.read_timeout()?;
    let saved_write_timeout = stream.write_timeout()?;

    // ハンドシェイクの絶対期限も接続の読み取りタイムアウト設定値へ追従させる
    // （Issue #2454。`--read-timeout-secs` を短縮してもハンドシェイク中に既定 30 秒の
    // 占有窓が残らないようにする）。未設定（`None`）は従来の既定値。認証の期限も越えない。
    let handshake_timeout = saved_read_timeout
        .unwrap_or(crate::limits::READ_TIMEOUT)
        .min(auth_deadline.remaining());
    let session = match crate::tls::server_handshake::perform_server_handshake_with_timeout(
        &mut stream,
        tls_config,
        handshake_timeout,
    ) {
        Ok(session) => session,
        Err(_e) => {
            // alert の送出・切断は driver 側が既に行っている
            // （`perform_server_handshake_with` のドキュメント参照）。
            // ErrorResponse は送らない（TLS ハンドシェイクの失敗は
            // ERR-1/2/4 の wire_code 写像の対象外。
            // `docs/design/tls-wire-connection.md` 参照）。
            return Err(io::Error::other("TLS handshake failed"));
        }
    };

    if stream.set_read_timeout(saved_read_timeout).is_err()
        || stream.set_write_timeout(saved_write_timeout).is_err()
    {
        return Err(io::Error::other(
            "failed to restore connection timeouts after TLS handshake",
        ));
    }

    let mut tls_stream =
        crate::tls::stream::TlsStream::new(crate::liveness::SideBufTcp::new(stream)?, session);

    let username = match negotiate_after_tls(&mut tls_stream) {
        Ok(u) => u,
        Err(e) => {
            let result = respond_and_close(&mut tls_stream, e, "invalid startup packet");
            tls_stream.graceful_close();
            return result;
        }
    };

    let result = run_authenticated_session(
        &mut tls_stream,
        store,
        engine,
        username,
        session_limits,
        auth_deadline,
    );
    tls_stream.graceful_close();
    result
}

/// 旧 `(stream, store, post_auth_idle_timeout)` 3 引数シグネチャの後方互換ラッパー
/// （旧名・旧シグネチャを維持する。新実装は [`handle_connection_bounded`]）。
///
/// 読み取りタイムアウトは呼び出し元がソケットへ設定した 1 つの値（認証の前後で同じ。TASK-69・WIRE-5）で、
/// 本体の実装は受け取らない。受信のほかの上限は [`handle_connection_bounded`] を参照。
/// 本関数は公開 API として利用側に届いている可能性のある旧シグネチャを維持しつつ、内部では
/// [`handle_connection_bounded`] へ委譲する（`server::bind_loopback` と同じ後方互換方針）。
///
/// `post_auth_idle_timeout` は**無視**する（認証の後だけに効く無通信の上限は無い）。新規コードは
/// `handle_connection_bounded` を直接呼ぶこと。
#[deprecated(
    since = "0.1.0",
    note = "use handle_connection_bounded(stream, store) instead; post_auth_idle_timeout is ignored (WIRE-5 uses a single read_timeout for the whole connection)"
)]
pub fn handle_connection(
    stream: TcpStream,
    store: &UserStore,
    _post_auth_idle_timeout: Duration,
) -> io::Result<()> {
    handle_connection_bounded(stream, store)
}

/// BackendKeyData の secret フィールド用のプロセス内カウンタ（接続ごとに異なる値を
/// 割り当てるだけの用途で、暗号学的強度は不要）。
fn connection_counter() -> i32 {
    use std::sync::atomic::{AtomicI32, Ordering};
    static COUNTER: AtomicI32 = AtomicI32::new(1);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    /// フィクスチャ用一時ディレクトリを `Drop` で削除するガード（Issue #1303）。
    /// 削除失敗はテストを失敗させず stderr へ出すのみ。
    struct DirCleanup(std::path::PathBuf);

    impl Drop for DirCleanup {
        fn drop(&mut self) {
            if let Err(e) = std::fs::remove_dir_all(&self.0) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!(
                        "warning: failed to remove temp dir {}: {e}",
                        self.0.display()
                    );
                }
            }
        }
    }

    use super::*;
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 簡易クエリ本文の検証は通常分岐と期限切れ直後の分岐で共有する。不正な本文は拒否する。
    #[test]
    fn validate_query_body_accepts_well_formed_and_rejects_malformed() {
        assert_eq!(validate_query_body(b"SELECT 1\0").ok(), Some("SELECT 1"));
        assert!(validate_query_body(b"").is_err());
        assert!(validate_query_body(b"SELECT 1").is_err(), "missing NUL");
        assert!(validate_query_body(b"SEL\0ECT\0").is_err(), "embedded NUL");
        assert!(validate_query_body(b"\xff\xfe\0").is_err(), "invalid UTF-8");
    }

    /// フィクスチャ一時ディレクトリ名の一意性を pid・時刻だけに委ねないための
    /// プロセス内単調カウンタ（`tests/wire_auth.rs` と同一クラスの競合対策。
    /// Issue #172）。
    static FIXTURE_SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn parse_startup_params_extracts_database_without_affecting_user() {
        let mut body = Vec::new();
        body.extend_from_slice(b"user\0alice\0");
        body.extend_from_slice(b"database\0other-tenant\0");
        body.push(0);
        let params = parse_startup_params(&body).expect("valid params");
        assert_eq!(params.user, "alice");
        assert_eq!(params.database.as_deref(), Some("other-tenant"));
        assert_eq!(params.time_zone, None);
    }

    #[test]
    fn parse_startup_params_rejects_duplicate_database() {
        let body = b"user\0alice\0database\0a\0database\0b\0\0";
        assert!(parse_startup_params(body).is_err());
    }

    #[test]
    fn parse_startup_params_rejects_missing_user() {
        let mut body = Vec::new();
        body.extend_from_slice(b"database\0d\0");
        body.push(0);
        assert!(parse_startup_params(&body).is_err());
    }

    #[test]
    fn parse_startup_params_rejects_unterminated_string() {
        let body = b"user\0alice".to_vec(); // 値が null 終端されていない
        assert!(parse_startup_params(&body).is_err());
    }

    #[test]
    fn parse_startup_params_rejects_invalid_utf8() {
        let mut body = Vec::new();
        body.extend_from_slice(b"user\0");
        body.push(0xFF);
        body.push(0);
        body.push(0);
        assert!(parse_startup_params(&body).is_err());
    }

    /// 終端（空キー）後に残余バイトがあれば拒否すること。
    #[test]
    fn parse_startup_params_rejects_trailing_data_after_terminator() {
        let mut body = Vec::new();
        body.extend_from_slice(b"user\0alice\0");
        body.push(0); // 終端
        body.extend_from_slice(b"trailing garbage");
        assert!(parse_startup_params(&body).is_err());
    }

    /// `user` キーが複数回出現する場合は後勝ちで上書きせず
    /// 拒否すること（テナント決定の唯一の入力経路への曖昧な混入余地を作らない）。
    #[test]
    fn parse_startup_params_rejects_duplicate_user() {
        let mut body = Vec::new();
        body.extend_from_slice(b"user\0alice\0");
        body.extend_from_slice(b"user\0mallory\0");
        body.push(0);
        assert!(parse_startup_params(&body).is_err());
    }

    fn write_ssl_request(stream: &mut TcpStream) {
        let mut msg = Vec::new();
        msg.extend_from_slice(&8i32.to_be_bytes());
        msg.extend_from_slice(&SSL_REQUEST_CODE.to_be_bytes());
        stream.write_all(&msg).expect("send SSLRequest");
    }

    /// SSLRequest への応答は各コードにつき高々 1 回。2 回目は無限ループへ入らず
    /// fail-closed で拒否されること（無応答・スレッド占有の回帰確認）。
    #[test]
    fn negotiate_startup_rejects_repeated_ssl_request() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut stream = crate::liveness::SideBufTcp::new(stream).expect("wrap");
            let result = negotiate_startup(&mut stream);
            assert!(result.is_err(), "second SSLRequest must be rejected");
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        write_ssl_request(&mut client);
        let mut resp = [0u8; 1];
        client.read_exact(&mut resp).expect("read first N");
        assert_eq!(&resp, b"N");

        // 2 回目の SSLRequest: 応答を待たず、サーバー側が拒否して接続を閉じる。
        write_ssl_request(&mut client);
        let mut extra = [0u8; 1];
        let n = client.read(&mut extra).unwrap_or(0);
        assert_eq!(
            n, 0,
            "server must close rather than answer a second SSLRequest"
        );

        server.join().expect("server thread must not panic");
    }

    /// 長さプレフィックス付きメッセージ（type byte + length + body）をそのまま
    /// クライアント側から送るテスト用ヘルパー。
    fn write_length_prefixed_message(stream: &mut TcpStream, type_byte: u8, body: &[u8]) {
        let total_len = (4 + body.len()) as i32;
        let mut msg = Vec::with_capacity(1 + body.len() + 4);
        msg.push(type_byte);
        msg.extend_from_slice(&total_len.to_be_bytes());
        msg.extend_from_slice(body);
        stream.write_all(&msg).expect("send message");
    }

    /// 末尾以外に NUL を含む PasswordMessage
    /// （`password\0suffix\0`）を fail-closed で拒否すること。
    #[test]
    fn read_password_message_rejects_embedded_nul() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let result = read_password_message(&mut stream);
            assert!(result.is_err(), "embedded NUL must be rejected");
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        write_length_prefixed_message(&mut client, b'p', b"password\0suffix\0");

        server.join().expect("server thread must not panic");
    }

    /// 正常系の対照確認: 内部 NUL を含まない PasswordMessage は受理されること。
    #[test]
    fn read_password_message_accepts_well_formed_body() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let result = read_password_message(&mut stream);
            assert_eq!(result.expect("valid password"), b"correct-horse".to_vec());
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        write_length_prefixed_message(&mut client, b'p', b"correct-horse\0");

        server.join().expect("server thread must not panic");
    }

    /// 認証の期限の試験で使う、利用者 1 人のストア。
    fn store_with_alice(scram: bool) -> UserStore {
        let seq = FIXTURE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "wire-server-auth-deadline-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).expect("create unique fixture dir");
        let _cleanup = DirCleanup(dir.clone());
        let phc = crate::auth::argon2id::encode_phc(
            b"correct-horse",
            b"0123456789abcdef",
            &crate::auth::argon2id::RECOMMENDED_PARAMS,
        )
        .expect("phc");
        let path = dir.join("users.txt");
        std::fs::write(&path, format!("alice:tenant-a:{phc}\n")).expect("write user store");
        let store = UserStore::load_from_file(&path).expect("valid store");
        if scram {
            store.require_scram_deferred(b"test-secret-at-least-32-bytes!!!")
        } else {
            store
        }
    }

    /// 1 接続だけを、与えた期限で処理するサーバー。
    fn serve_one(scram: bool, tls: bool, read_timeout: Duration, auth_timeout: Duration) -> Served {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let client = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        client.set_nodelay(true).expect("nodelay");
        let (stream, _) = listener.accept().expect("accept");
        stream
            .set_read_timeout(Some(read_timeout))
            .expect("timeout");
        let store = store_with_alice(scram);
        let server = std::thread::spawn(move || {
            let tls = tls.then(|| {
                Arc::new(crate::tls_opt::tests::tls_client_test_helpers::config_with_ed25519_leaf())
            });
            handle_connection_inner_with_tls(
                stream,
                &store,
                None,
                tls,
                TlsMode::Allow,
                crate::limits::SessionLimits::default(),
                auth_timeout,
            )
        });
        (client, server)
    }

    fn startup_message(user: &str) -> Vec<u8> {
        let mut body = PROTOCOL_VERSION_3_0.to_be_bytes().to_vec();
        body.extend_from_slice(format!("user\0{user}\0\0").as_bytes());
        let mut msg = ((body.len() + 4) as i32).to_be_bytes().to_vec();
        msg.extend_from_slice(&body);
        msg
    }

    fn typed_message(type_byte: u8, body: &[u8]) -> Vec<u8> {
        let mut msg = vec![type_byte];
        msg.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
        msg.extend_from_slice(body);
        msg
    }

    /// 型・長さの後に本文が続く、長さ `body` の 1 通。
    fn long_message(type_byte: Option<u8>, body: usize) -> Vec<u8> {
        let mut msg: Vec<u8> = type_byte.into_iter().collect();
        msg.extend_from_slice(&((body + 4) as i32).to_be_bytes());
        msg.extend(std::iter::repeat_n(b'a', body));
        msg
    }

    fn read_exact_n(client: &mut TcpStream, n: usize) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; n];
        client.read_exact(&mut buf)?;
        Ok(buf)
    }

    /// 型・長さ・本文の 1 通を読み、型を返す。
    fn read_message_type(client: &mut TcpStream) -> io::Result<u8> {
        let head = read_exact_n(client, 5)?;
        let len = i32::from_be_bytes([head[1], head[2], head[3], head[4]]);
        read_exact_n(client, len as usize - 4)?;
        Ok(head[0])
    }

    /// 1 つの接続と、それを処理するサーバー。
    type Served = (TcpStream, std::thread::JoinHandle<io::Result<()>>);

    /// `prepare` へ認証の期限を渡し、確かめたい段階まで進める。遅い環境で準備が期限に間に合わなければ、
    /// 期限を延ばしてやり直す。
    fn prepared<T>(mut prepare: impl FnMut(Duration) -> io::Result<T>) -> T {
        let mut last = None;
        for millis in [700, 3_000, 15_000] {
            match prepare(Duration::from_millis(millis)) {
                Ok(ready) => return ready,
                Err(e) => last = Some(e),
            }
        }
        panic!("could not reach the stage before the deadline: {last:?}");
    }

    /// `wire` を送り終えないうちに、サーバーが応答を足さずに接続を閉じること。
    fn assert_closed_at_the_deadline(
        client: TcpStream,
        server: std::thread::JoinHandle<io::Result<()>>,
        wire: Vec<u8>,
    ) -> io::Error {
        assert_closed_with_at_most(client, server, wire, 0)
    }

    /// [`assert_closed_at_the_deadline`] と同じで、閉じるまでに受け取るのが `max_rest` バイト以下であること。
    fn assert_closed_with_at_most(
        mut client: TcpStream,
        server: std::thread::JoinHandle<io::Result<()>>,
        wire: Vec<u8>,
        max_rest: usize,
    ) -> io::Error {
        let mut writer = client.try_clone().expect("clone");
        let sender = std::thread::spawn(move || {
            wire.iter().all(|b| {
                std::thread::park_timeout(Duration::from_millis(10));
                writer.write_all(&[*b]).is_ok()
            })
        });
        let err = server
            .join()
            .expect("server thread")
            .expect_err("the connection must end with an error");
        let mut rest = Vec::new();
        if let Err(e) = client.read_to_end(&mut rest) {
            assert_eq!(e.kind(), io::ErrorKind::ConnectionReset, "{e:?}");
        }
        assert!(rest.len() <= max_rest, "unexpected response: {rest:?}");
        assert!(
            !sender.join().expect("sender"),
            "the connection must close before the message ends"
        );
        err
    }

    const LONG_READ_TIMEOUT: Duration = Duration::from_secs(60);

    /// 認証の完了までの期限は、StartupMessage の受信に効き、応答なしで閉じる。
    #[test]
    fn authentication_deadline_applies_to_the_startup_message() {
        let auth_timeout = Duration::from_millis(700);
        let (client, server) = serve_one(false, false, LONG_READ_TIMEOUT, auth_timeout);
        let err = assert_closed_at_the_deadline(client, server, long_message(None, 3000));
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    /// `SSLRequest` への 1 バイトの応答まで進める。
    fn serve_after_ssl_request(tls: bool, auth_timeout: Duration) -> io::Result<Served> {
        let (mut client, server) = serve_one(false, tls, LONG_READ_TIMEOUT, auth_timeout);
        write_ssl_request(&mut client);
        let expected: &[u8] = if tls { b"S" } else { b"N" };
        assert_eq!(read_exact_n(&mut client, 1)?, expected);
        Ok((client, server))
    }

    /// TLS の設定が無いサーバーが `SSLRequest` に答えた後にも効く。
    #[test]
    fn authentication_deadline_applies_after_ssl_request_is_declined() {
        let (client, server) = prepared(|t| serve_after_ssl_request(false, t));
        let err = assert_closed_at_the_deadline(client, server, long_message(None, 3000));
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    /// パスワードか SASL の要求を受け取るまで進める。
    fn serve_until_auth_request(
        scram: bool,
        user: &str,
        auth_timeout: Duration,
    ) -> io::Result<Served> {
        let (mut client, server) = serve_one(scram, false, LONG_READ_TIMEOUT, auth_timeout);
        client.write_all(&startup_message(user))?;
        assert_eq!(read_message_type(&mut client)?, b'R');
        Ok((client, server))
    }

    /// パスワードの受信にも効き、利用者の有無で変わらない。
    #[test]
    fn authentication_deadline_applies_to_the_password() {
        for user in ["alice", "nobody"] {
            let (client, server) = prepared(|t| serve_until_auth_request(false, user, t));
            let err = assert_closed_at_the_deadline(client, server, long_message(Some(b'p'), 3000));
            assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{user}");
        }
    }

    /// SASL の 2 通目（client-final）を待つ間にも効き、利用者の有無で変わらない。
    #[test]
    fn authentication_deadline_applies_to_the_final_sasl_message() {
        let first = b"n,,n=,r=clientnonce0123456789";
        let mut body = b"SCRAM-SHA-256\0".to_vec();
        body.extend_from_slice(&(first.len() as i32).to_be_bytes());
        body.extend_from_slice(first);
        for user in ["alice", "nobody"] {
            let (client, server) = prepared(|t| {
                let (mut client, server) = serve_until_auth_request(true, user, t)?;
                client.write_all(&typed_message(b'p', &body))?;
                // AuthenticationSASLContinue。
                let head = read_exact_n(&mut client, 9)?;
                assert_eq!((head[0], head[8]), (b'R', 11));
                let len = i32::from_be_bytes([head[1], head[2], head[3], head[4]]);
                read_exact_n(&mut client, len as usize - 8)?;
                Ok((client, server))
            });
            let wire = long_message(Some(b'p'), MAX_SASL_MESSAGE_LEN - 4);
            let err = assert_closed_at_the_deadline(client, server, wire);
            assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{user}");
        }
    }

    /// SASL のやり取りにも効き、利用者の有無で変わらない。
    #[test]
    fn authentication_deadline_applies_to_the_sasl_exchange() {
        for user in ["alice", "nobody"] {
            let (client, server) = prepared(|t| serve_until_auth_request(true, user, t));
            let wire = long_message(Some(b'p'), MAX_SASL_MESSAGE_LEN - 4);
            let err = assert_closed_at_the_deadline(client, server, wire);
            assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{user}");
        }
    }

    /// TLS ハンドシェイクの途中にも効く。
    #[test]
    fn authentication_deadline_applies_to_the_tls_handshake() {
        let (client, server) = prepared(|t| serve_after_ssl_request(true, t));
        let mut hello = vec![0x16, 0x03, 0x01, 0x0b, 0xb8];
        hello.extend(std::iter::repeat_n(0u8, 3000));
        assert_closed_at_the_deadline(client, server, hello);
    }

    /// 平文を TLS のレコードにしたバイト列へ変える処理。
    type Seal = Box<dyn FnMut(&[u8]) -> Vec<u8>>;

    /// TLS ハンドシェイクを終えた接続と、平文をレコードにする処理を返す。
    fn serve_over_tls(auth_timeout: Duration) -> io::Result<(Served, Seal)> {
        use crate::tls::client_handshake::{perform_client_handshake, PinnedServerCertificate};
        use crate::tls::record::RecordKind;

        let (mut client, server) = serve_after_ssl_request(true, auth_timeout)?;
        let pin = PinnedServerCertificate::from_leaf_der(
            crate::tls_opt::tests::tls_client_test_helpers::ed25519_leaf_der(),
            1_600_000_000,
        )
        .expect("pin");
        let mut session = perform_client_handshake(&mut client, &pin)
            .map_err(|e| io::Error::other(format!("{e:?}")))?;
        let seal = move |payload: &[u8]| {
            let mut out = Vec::new();
            for r in session.seal_application_data(payload).expect("seal") {
                r.serialize_into(&mut out, RecordKind::Ciphertext)
                    .expect("serialize");
            }
            out
        };
        Ok(((client, server), Box::new(seal)))
    }

    /// 切断の通知（`close_notify`）のレコード 1 つ分の長さ。見出し 5・警報 2・内側の型 1・認証タグ 16。
    const CLOSE_NOTIFY_LEN: usize = 5 + 2 + 1 + 16;

    /// TLS の上の StartupMessage にも効く。
    #[test]
    fn authentication_deadline_applies_to_the_startup_message_over_tls() {
        let ((client, server), mut seal) = prepared(serve_over_tls);
        let wire = seal(&long_message(None, 3000));
        let err = assert_closed_with_at_most(client, server, wire, CLOSE_NOTIFY_LEN);
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    /// TLS の上のパスワードにも効く。
    #[test]
    fn authentication_deadline_applies_to_the_password_over_tls() {
        let ((client, server), mut seal) = prepared(|t| {
            let ((mut client, server), mut seal) = serve_over_tls(t)?;
            client.write_all(&seal(&startup_message("alice")))?;
            // AuthenticationCleartextPassword（9 バイト）を運ぶ 1 レコード。
            read_exact_n(&mut client, 5 + 9 + 1 + 16)?;
            Ok(((client, server), seal))
        });
        let wire = seal(&long_message(Some(b'p'), 3000));
        let err = assert_closed_with_at_most(client, server, wire, CLOSE_NOTIFY_LEN);
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    /// 読み取りタイムアウトが先に来れば、今までどおりそちらで切れる。
    #[test]
    fn read_timeout_still_applies_before_the_authentication_deadline() {
        let (client, server) =
            serve_one(false, false, Duration::from_millis(100), LONG_READ_TIMEOUT);
        let err = server
            .join()
            .expect("server thread")
            .expect_err("timed out");
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ),
            "{err:?}"
        );
        drop(client);
    }

    /// 認証の期限は、認証が終わった接続には残らない。
    #[test]
    fn authentication_deadline_does_not_outlive_authentication() {
        let (mut client, server, auth_timeout) = prepared(|t| {
            let (mut client, server) = serve_until_auth_request(false, "alice", t)?;
            client.write_all(&typed_message(b'p', b"correct-horse\0"))?;
            loop {
                match read_message_type(&mut client)? {
                    b'E' => panic!("authentication must succeed"),
                    b'Z' => return Ok((client, server, t)),
                    _ => {}
                }
            }
        });
        // 接続の受付から認証の期限を過ぎるまで、何も送らずに待つ。
        client
            .set_read_timeout(Some(auth_timeout + Duration::from_millis(200)))
            .expect("timeout");
        client
            .read(&mut [0u8; 1])
            .expect_err("the connection must stay open");
        client
            .set_read_timeout(Some(LONG_READ_TIMEOUT))
            .expect("timeout");
        write_length_prefixed_message(&mut client, b'Q', b"SELECT 1\0");
        assert_eq!(read_exact_n(&mut client, 1).expect("response"), b"E");
        drop(client);
        let _ = server.join().expect("server thread");
    }

    fn dummy_policy_context() -> engine::policy::PolicyContext {
        engine::policy::PolicyContext::new("tenant-a").expect("valid tenant id")
    }

    /// 簡易クエリ（'Q'）の body が空（終端 NUL すら
    /// 無い）場合は fail-closed で拒否すること。
    #[test]
    fn post_auth_loop_rejects_empty_query_body() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let ctx = dummy_policy_context();

        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut stream = crate::liveness::SideBufTcp::new(stream).expect("wrap");
            let result = post_auth_loop(
                &mut stream,
                &ctx,
                None,
                &mut engine::sql::mode::SessionState::default(),
                &mut None,
                &mut crate::extended_query::ExtendedQueryState::new(),
            );
            assert!(result.is_err(), "empty query body must be rejected");
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        write_length_prefixed_message(&mut client, b'Q', b"");

        server.join().expect("server thread must not panic");
    }

    /// 簡易クエリの body に末尾以外の埋め込み NUL が
    /// あれば fail-closed で拒否すること。
    #[test]
    fn post_auth_loop_rejects_query_with_embedded_nul() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let ctx = dummy_policy_context();

        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut stream = crate::liveness::SideBufTcp::new(stream).expect("wrap");
            let result = post_auth_loop(
                &mut stream,
                &ctx,
                None,
                &mut engine::sql::mode::SessionState::default(),
                &mut None,
                &mut crate::extended_query::ExtendedQueryState::new(),
            );
            assert!(result.is_err(), "embedded NUL in query must be rejected");
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        write_length_prefixed_message(&mut client, b'Q', b"select\0 1\0");

        server.join().expect("server thread must not panic");
    }

    /// Terminate（'X'）は length=4（body 厳密に空）以外を
    /// fail-closed で拒否すること。
    #[test]
    fn post_auth_loop_rejects_terminate_with_nonempty_body() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let ctx = dummy_policy_context();

        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut stream = crate::liveness::SideBufTcp::new(stream).expect("wrap");
            let result = post_auth_loop(
                &mut stream,
                &ctx,
                None,
                &mut engine::sql::mode::SessionState::default(),
                &mut None,
                &mut crate::extended_query::ExtendedQueryState::new(),
            );
            assert!(
                result.is_err(),
                "Terminate with a non-empty body must be rejected"
            );
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        write_length_prefixed_message(&mut client, b'X', b"unexpected");

        server.join().expect("server thread must not panic");
    }

    /// 正常系の対照確認: length=4・body 厳密に空の Terminate は正常終了すること。
    #[test]
    fn post_auth_loop_accepts_well_formed_terminate() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let ctx = dummy_policy_context();

        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut stream = crate::liveness::SideBufTcp::new(stream).expect("wrap");
            let result = post_auth_loop(
                &mut stream,
                &ctx,
                None,
                &mut engine::sql::mode::SessionState::default(),
                &mut None,
                &mut crate::extended_query::ExtendedQueryState::new(),
            );
            assert!(result.is_ok(), "well-formed Terminate must succeed");
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        write_length_prefixed_message(&mut client, b'X', b"");

        server.join().expect("server thread must not panic");
    }

    /// レビュー指摘の再現ケース: 未対応メッセージ（例: Parse 'P'）であっても、
    /// 宣言長が `MIN_TYPED_MESSAGE_LEN`（4）未満の malformed frame は
    /// `0A000`（未対応機能）としてではなく、既存の `FrameError` 経路
    /// （`08P01` 相当）で fail-closed に拒否されること（`post_auth_loop` は
    /// `Err` を返し、呼び出し元の `respond_and_close` が応答を分岐する）。
    // intentional: docs/design/wire-extended-query-parse-describe.md
    #[test]
    fn post_auth_loop_rejects_unsupported_message_with_length_below_minimum() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let ctx = dummy_policy_context();

        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut stream = crate::liveness::SideBufTcp::new(stream).expect("wrap");
            let result = post_auth_loop(
                &mut stream,
                &ctx,
                None,
                &mut engine::sql::mode::SessionState::default(),
                &mut None,
                &mut crate::extended_query::ExtendedQueryState::new(),
            );
            match result {
                Err(HandshakeError::Frame(_)) => {}
                other => panic!(
                    "malformed length prefix on an unsupported message must surface as a                      FrameError, got {other:?}"
                ),
            }
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        // 型バイト 'P'（Parse・未対応）の直後に、body を含めない宣言長 3
        // （MIN_TYPED_MESSAGE_LEN=4 未満）だけを送る。
        client.write_all(b"P").expect("send type byte");
        client
            .write_all(&3i32.to_be_bytes())
            .expect("send malformed length");

        server.join().expect("server thread must not panic");
    }

    /// レビュー指摘の再現ケース: 未対応メッセージの宣言長が `MAX_MESSAGE_LEN` を
    /// 超える場合も同様に `FrameError`（`TooLarge`・`54000` 相当）経路へ送られ、
    /// `0A000` を返さないこと。
    // intentional: docs/design/wire-extended-query-parse-describe.md
    #[test]
    fn post_auth_loop_rejects_unsupported_message_with_length_too_large() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let ctx = dummy_policy_context();

        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut stream = crate::liveness::SideBufTcp::new(stream).expect("wrap");
            let result = post_auth_loop(
                &mut stream,
                &ctx,
                None,
                &mut engine::sql::mode::SessionState::default(),
                &mut None,
                &mut crate::extended_query::ExtendedQueryState::new(),
            );
            match result {
                Err(HandshakeError::Frame(FrameError::TooLarge { .. })) => {}
                other => panic!(
                    "oversized length prefix on an unsupported message must surface as                      FrameError::TooLarge, got {other:?}"
                ),
            }
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        let declared = (framing::MAX_MESSAGE_LEN + 1) as i32;
        client.write_all(b"P").expect("send type byte");
        client
            .write_all(&declared.to_be_bytes())
            .expect("send oversized length");

        server.join().expect("server thread must not panic");
    }

    /// 正常系の対照確認: 未対応メッセージでも宣言長が妥当な範囲内であれば、
    /// 従来どおり `reject_and_close`（`0A000` 応答＋切断）へ到達し、
    /// `post_auth_loop` は `Ok(())` を返すこと。
    // intentional: docs/design/wire-extended-query-parse-describe.md
    #[test]
    fn post_auth_loop_accepts_well_formed_unsupported_message_length() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let ctx = dummy_policy_context();

        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut stream = crate::liveness::SideBufTcp::new(stream).expect("wrap");
            let result = post_auth_loop(
                &mut stream,
                &ctx,
                None,
                &mut engine::sql::mode::SessionState::default(),
                &mut None,
                &mut crate::extended_query::ExtendedQueryState::new(),
            );
            assert!(
                result.is_ok(),
                "well-formed length prefix on an unsupported message must still be rejected                  via 0A000 and return Ok(())"
            );
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        // 型バイト 'P'（Parse・未対応）+ 妥当な宣言長のみ（body は付けない。
        // `reject_and_close` 側は body を読まず lingering close で読み捨てる）。
        write_length_prefixed_message(&mut client, b'P', b"");

        let mut resp_type = [0u8; 1];
        client
            .read_exact(&mut resp_type)
            .expect("read response type");
        assert_eq!(resp_type[0], b'E', "expected ErrorResponse ('E')");

        server.join().expect("server thread must not panic");
    }

    /// 旧名・旧 3 引数シグネチャの [`handle_connection`]（deprecated）を呼んでも panic せず、
    /// 新実装（[`handle_connection_bounded`]）へ委譲されること。無効な StartupMessage（負の長さ）を
    /// 送り、応答なしで正常にクローズすることまで確認する（`post_auth_idle_timeout` は無視される
    /// 契約のため、値そのものは検証しない）。
    #[test]
    #[allow(deprecated)]
    fn handle_connection_compat_wrapper_delegates_without_panic() {
        let seq = FIXTURE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "wire-server-handshake-test-legacy-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock")
                .as_nanos(),
            seq
        ));
        // `create_dir`（既存なら `Err`）で衝突を黙って吸収せず顕在化させる
        // （Issue #172）。
        std::fs::create_dir(&dir).expect("create unique fixture dir");
        let _dir_cleanup = DirCleanup(dir.clone());
        let path = dir.join("users.txt");
        std::fs::write(&path, "").expect("write empty user store");
        let store = UserStore::load_from_file(&path).expect("valid empty store");

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            // 旧名・旧シグネチャをそのまま呼ぶ（互換性の実体はここで検証する）。
            let result = handle_connection(stream, &store, Duration::from_secs(300));
            assert!(
                result.is_ok(),
                "malformed startup must close without I/O error"
            );
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        let mut msg = Vec::new();
        msg.extend_from_slice(&(-1i32).to_be_bytes());
        client
            .write_all(&msg)
            .expect("send negative-length startup");

        let mut extra = [0u8; 1];
        let n = client.read(&mut extra).unwrap_or(0);
        // ErrorResponse の 'E' か、応答なし EOF のいずれか（フレーミング拒否経路の
        // 詳細は本テストの関心事ではない）。ここでは委譲先が呼ばれて panic せずに
        // クローズすることのみを確認する。
        let _ = n;

        server.join().expect("server thread must not panic");
        let _ = std::fs::remove_file(&path);
    }
}
