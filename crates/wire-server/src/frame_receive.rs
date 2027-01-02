//! 認証の後の 1 通の受信と、受信中に来るトランザクションの時間の上限（SQL-31）。
//!
//! 上限に達したら、その場でトランザクションを破棄してライタを放す。受信中の 1 通（`COPY` では残りの
//! 全体）の続きは [`TRANSACTION_LIMIT_GRACE`] の間だけ読む。読み切れば呼び出し元が `54000` を返して
//! 接続を続け、読み切れなければ [`close_over_limit`] で閉じる。

use std::io::{self, Read};
use std::time::{Duration, Instant};

use engine::error_format::ErrorClass;
use engine::sql::transaction::{transaction_limit_exceeded_error, SessionTransaction};

use crate::framing::{self, FrameError};
use crate::limits::{REJECT_WRITE_TIMEOUT, TRANSACTION_LIMIT_GRACE};
use crate::receive_deadline::FrameDeadlineGuard;
use crate::wire_stream::WireStream;

/// 型バイトに続く部分の受け取り方。長さは、どれも確保・読み捨ての前に検証する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Expect {
    /// 本文を受け取る。値は、長さフィールドの最小値と最大値。
    Body(usize, usize),
    /// 本文を読み捨てる。
    Discard,
    /// 本文を読み捨て、C 文字列の形かどうかだけを調べる。
    DiscardCString,
    /// 長さだけを検証する。本文は、呼び出し元が接続を閉じるか [`read_rest`] で読む。
    LengthOnly,
}

/// [`read_frame`] が受け取ったもの。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Frame {
    Body(Vec<u8>),
    /// 読み捨てた本文の長さと、形が正しかったか（[`Expect::Discard`] では常に真）。
    Discarded {
        len: usize,
        valid: bool,
    },
    /// まだ読んでいない本文の長さ。
    LengthOnly(usize),
}

/// 型バイトに続く長さと本文を `expect` のとおりに受け取る。
pub(crate) fn read_frame<R: Read>(reader: &mut R, expect: Expect) -> Result<Frame, FrameError> {
    if let Expect::Body(min, max) = expect {
        return framing::read_length_prefixed_body(reader, min, max).map(Frame::Body);
    }
    let len = framing::validate_typed_message_length_prefix(
        reader,
        framing::MIN_TYPED_MESSAGE_LEN,
        framing::MAX_MESSAGE_LEN,
    )?
    .checked_sub(4)
    .ok_or(FrameError::Malformed("message length below header size"))?;
    match expect {
        Expect::Discard => {
            framing::discard_body(reader, len)?;
            Ok(Frame::Discarded { len, valid: true })
        }
        Expect::DiscardCString => {
            let valid = framing::discard_c_string_body(reader, len)?;
            Ok(Frame::Discarded { len, valid })
        }
        Expect::Body(..) | Expect::LengthOnly => Ok(Frame::LengthOnly(len)),
    }
}

/// [`Frame::LengthOnly`] の続きの本文（`len` バイト）を `expect` のとおりに受け取る。長さも検証し直す。
pub(crate) fn read_rest<R: Read>(
    reader: &mut R,
    len: usize,
    expect: Expect,
) -> Result<Frame, FrameError> {
    let total = len
        .checked_add(4)
        .and_then(|total| i32::try_from(total).ok())
        .ok_or(FrameError::Malformed("message length out of bounds"))?
        .to_be_bytes();
    read_frame(&mut total.as_slice().chain(reader), expect)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// 上限に達していない（上限の無い状態を含む）。
    Open,
    /// 上限に達してトランザクションを破棄した。この時刻まで続きを読む。
    Grace(Instant),
    /// 猶予の間に読み切れなかった。
    GaveUp,
}

/// 受信に掛ける期限の状態。1 通ごとに作る（`COPY` は 1 つを最後まで使い、猶予は全体で 1 回になる）。
#[derive(Debug)]
pub(crate) struct TxnReceive {
    phase: Phase,
    grace: Duration,
    /// 接続の読み取りタイムアウト（WIRE-5）。
    base_timeout: Option<Duration>,
    /// いまの 1 通の受信の合計の期限（[`Self::begin`]）。
    frame_until: Option<Instant>,
}

impl TxnReceive {
    pub(crate) fn new(base_timeout: Option<Duration>) -> Self {
        Self {
            phase: Phase::Open,
            grace: TRANSACTION_LIMIT_GRACE,
            base_timeout,
            frame_until: None,
        }
    }

    /// 次の 1 通（または次の 1 通の待ち）を始める。猶予は延びない。
    pub(crate) fn begin(&mut self, txn: Option<&SessionTransaction<'_>>) {
        self.frame_until = txn
            .and_then(SessionTransaction::remaining_duration)
            .and(self.base_timeout)
            .map(|base| deadline_after(Instant::now(), base));
    }

    /// 期限を守って `stream` を読む [`Read`]。
    pub(crate) fn reader<'a, 'e, S: Read>(
        &'a mut self,
        stream: &'a mut S,
        txn: Option<&'a mut SessionTransaction<'e>>,
    ) -> LimitedReader<'a, 'e, S> {
        LimitedReader {
            state: self,
            stream,
            txn,
        }
    }

    /// 受信中に上限に達し、トランザクションを破棄したか。
    pub(crate) fn limit_reached(&self) -> bool {
        self.phase != Phase::Open
    }

    /// 猶予の間に読み切れなかったか。真なら [`close_over_limit`] で閉じる。
    pub(crate) fn gave_up(&self) -> bool {
        self.phase == Phase::GaveUp
    }

    /// 残りを読むのをやめる。
    pub(crate) fn give_up(&mut self) {
        self.phase = Phase::GaveUp;
    }
}

/// [`TxnReceive::reader`]。
///
/// - 上限に達したら、次に読む前にトランザクションを破棄する（読んだ分は失わない）。
/// - エラー: 読み取りタイムアウトか猶予を過ぎたら `TimedOut`（後者は [`TxnReceive::gave_up`] が真）。
pub(crate) struct LimitedReader<'a, 'e, S> {
    state: &'a mut TxnReceive,
    stream: &'a mut S,
    txn: Option<&'a mut SessionTransaction<'e>>,
}

impl<S: Read> LimitedReader<'_, '_, S> {
    /// いまの期限。上限に達していれば、先にトランザクションを破棄して猶予へ移る。`None` は期限なし。
    fn deadline(&mut self) -> io::Result<Option<Instant>> {
        loop {
            let now = Instant::now();
            match self.state.phase {
                Phase::GaveUp => return Err(timed_out("transaction time limit reached")),
                Phase::Grace(until) if now >= until => self.state.give_up(),
                Phase::Grace(until) => return Ok(Some(until)),
                Phase::Open => {
                    let Some(txn) = self.txn.as_deref_mut() else {
                        return Ok(None);
                    };
                    let Some(rest) = txn.remaining_duration() else {
                        return Ok(None);
                    };
                    if self.state.frame_until.is_some_and(|until| now >= until) {
                        return Err(timed_out("frame receive deadline exceeded"));
                    }
                    if !rest.is_zero() {
                        let limit = deadline_after(now, rest);
                        return Ok(Some(self.state.frame_until.map_or(limit, |b| b.min(limit))));
                    }
                    if txn.release_if_expired() {
                        let until = deadline_after(Instant::now(), self.state.grace);
                        self.state.phase =
                            Phase::Grace(self.state.frame_until.map_or(until, |b| b.min(until)));
                    } else {
                        // 残り 0 は「上限ちょうど」を含む。破棄できるのは過ぎてから。
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        }
    }
}

impl<S: Read> Read for LimitedReader<'_, '_, S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let Some(deadline) = self.deadline()? else {
                return self.stream.read(buf);
            };
            let _deadline = FrameDeadlineGuard::set(deadline);
            match self.stream.read(buf) {
                // 期限が来たか、期限より短いソケットのタイムアウト。先頭で期限を確かめ直す。
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                result => return result,
            }
        }
    }
}

/// 時間の上限を過ぎて受信を打ち切った接続を、FATAL `54000` を送ってから閉じる。
///
/// 前提: トランザクションは破棄済み（[`TxnReceive::gave_up`]）。送信の失敗は無視する（閉じるだけ）。
pub(crate) fn close_over_limit<S: WireStream>(stream: &mut S) {
    engine::log_stderr!("wire-server: transaction time limit reached while receiving a message");
    let _ = stream.set_write_timeout(Some(REJECT_WRITE_TIMEOUT));
    let message = transaction_limit_exceeded_error().client_message();
    if let Ok(body) = crate::error_response::encode_fatal(ErrorClass::PayloadTooLarge, &message) {
        let _ = stream.write_all(&body).and_then(|()| stream.flush());
    }
    crate::protocol_dispatch::drain_and_close(
        stream,
        crate::protocol_dispatch::LINGER_DRAIN_TIMEOUT,
        crate::protocol_dispatch::LINGER_DRAIN_MAX_BYTES,
    );
}

/// `start` から `budget` 後の時刻。表せなければ `start`（すぐに期限切れ。fail-closed）。
pub(crate) fn deadline_after(start: Instant, budget: Duration) -> Instant {
    start.checked_add(budget).unwrap_or(start)
}

fn timed_out(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receive_deadline;
    use engine::core::EngineCore;
    use engine::sql::mode::SessionState;
    use engine::sql::transaction::{TransactionLimits, TransactionStatus};
    use engine::sql::writer_hold::WriterHold;
    use std::collections::VecDeque;

    const LONG: Duration = Duration::from_secs(60);
    const SHORT: Duration = Duration::from_millis(100);

    enum Step {
        Bytes(&'static [u8]),
        /// トランザクションが破棄されるまで、何も届かない。
        UntilReleased,
        /// いまの期限まで、何も届かない。
        UntilDeadline,
        /// `SHORT` の半分だけ待って 1 バイト届く。
        Slowly(u8),
    }

    /// 台本どおりに届くストリーム。上限の後の読み取りでは、占有を持っていないことを確かめる。
    struct Script {
        steps: VecDeque<Step>,
        hold: WriterHold,
        released: bool,
    }

    impl Script {
        fn time_out() -> io::Result<usize> {
            let until = receive_deadline::effective().expect("a deadline is set");
            std::thread::sleep(until.saturating_duration_since(Instant::now()));
            Err(timed_out("script"))
        }
    }

    impl Read for Script {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.released {
                assert_eq!(
                    self.hold.deadline(),
                    None,
                    "the writer is held after the limit"
                );
            }
            match self.steps.pop_front() {
                None => Ok(0),
                Some(Step::Bytes(bytes)) => {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    if n < bytes.len() {
                        self.steps.push_front(Step::Bytes(&bytes[n..]));
                    }
                    Ok(n)
                }
                Some(Step::UntilReleased) => {
                    if self.hold.deadline().is_none() {
                        self.released = true;
                        return self.read(buf);
                    }
                    self.steps.push_front(Step::UntilReleased);
                    Self::time_out()
                }
                Some(Step::UntilDeadline) => Self::time_out(),
                Some(Step::Slowly(byte)) => {
                    std::thread::sleep(SHORT / 2);
                    buf[0] = byte;
                    Ok(1)
                }
            }
        }
    }

    /// 書き込みをした明示トランザクション（上限 `limit`）で `body` を動かす。準備が上限に間に合わなければ、
    /// 上限を延ばしてやり直す。
    fn with_write_txn(
        label: &str,
        limit: Duration,
        body: impl Fn(&mut SessionTransaction<'_>, WriterHold),
    ) {
        let ready = [1, 10, 50]
            .into_iter()
            .any(|factor| try_with_write_txn(label, limit * factor, &body));
        assert!(ready, "the setup did not finish within the limit");
    }

    /// 準備が上限に間に合えば `body` を動かし、真を返す。
    fn try_with_write_txn(
        label: &str,
        limit: Duration,
        body: impl Fn(&mut SessionTransaction<'_>, WriterHold),
    ) -> bool {
        use engine::catalog::{ColumnDef, ColumnType, TableSchema};
        let path = std::env::temp_dir().join(format!(
            "frame-receive-{label}-{}-{}-{:?}.redb",
            limit.as_millis(),
            std::process::id(),
            std::thread::current().id()
        ));
        let storage = engine::storage::Storage::open(&path).expect("open storage");
        storage
            .create_table(&TableSchema::new(
                "documents",
                vec![
                    ColumnDef::new("embedding", ColumnType::Vector(3), false),
                    ColumnDef::new("body", ColumnType::Text, false),
                ],
            ))
            .expect("create table");
        let core = EngineCore::from_storage(storage, Box::new(engine::kernel::CpuScalarProvider));
        let ctx = engine::policy::PolicyContext::new("tenant-a").expect("ctx");
        let mut session = SessionState::default();
        let mut txn = SessionTransaction::new(TransactionLimits {
            max_duration: limit,
            max_statements: 100,
        });
        let hold = txn.writer_hold();
        let insert =
            "INSERT INTO documents (id, embedding, body) VALUES (1, '[0.1,0.2,0.3]', 'row') \
                      USING OPERATION_ID 'op-frame-receive'";
        let failed = ["BEGIN", insert].into_iter().find_map(|sql| {
            core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
                .err()
        });
        if let Some(e) = &failed {
            assert_eq!(e.wire_code(), "54000", "{e:?}");
        } else {
            assert_eq!(txn.status(), TransactionStatus::InTransaction);
            body(&mut txn, hold);
        }
        drop(txn);
        drop(core);
        let _ = std::fs::remove_file(&path);
        failed.is_none()
    }

    fn script(hold: WriterHold, steps: impl Into<VecDeque<Step>>) -> Script {
        Script {
            steps: steps.into(),
            hold,
            released: false,
        }
    }

    fn receive(grace: Duration, base: Option<Duration>) -> TxnReceive {
        TxnReceive {
            grace,
            ..TxnReceive::new(base)
        }
    }

    /// 長さ 9（本文 `hello`）。
    const LENGTH: &[u8] = &[0, 0, 0, 9];

    #[test]
    fn message_completes_after_the_limit() {
        for expect in [Expect::Body(4, 64), Expect::Discard, Expect::DiscardCString] {
            with_write_txn("completes", SHORT, |txn, hold| {
                let mut stream = script(
                    hold,
                    [
                        Step::Bytes(LENGTH),
                        Step::Bytes(b"he"),
                        Step::UntilReleased,
                        Step::Bytes(b"ll"),
                        Step::Slowly(b'o'),
                    ],
                );
                let mut state = receive(LONG, None);
                state.begin(Some(txn));
                let frame = read_frame(&mut state.reader(&mut stream, Some(txn)), expect);
                let want = match expect {
                    Expect::Body(..) => Frame::Body(b"hello".to_vec()),
                    // `hello` は NUL で終わらない。
                    _ => Frame::Discarded {
                        len: 5,
                        valid: expect == Expect::Discard,
                    },
                };
                assert_eq!(frame.expect("complete"), want);
                assert!(state.limit_reached() && !state.gave_up());
                assert_eq!(txn.status(), TransactionStatus::Failed);
                assert_eq!(txn.take_failed_error().wire_code(), "54000");
            });
        }
    }

    /// 猶予は、バイトが届いても次の 1 通が始まっても延びない。
    #[test]
    fn grace_is_not_extended() {
        with_write_txn("grace", SHORT, |txn, hold| {
            let mut steps = VecDeque::from([Step::UntilReleased]);
            steps.extend((0..40).map(|_| Step::Slowly(0)));
            let mut stream = script(hold, steps);
            let mut state = receive(SHORT * 4, None);
            let mut received = 0;
            let err = loop {
                state.begin(Some(txn));
                match read_frame(
                    &mut state.reader(&mut stream, Some(txn)),
                    Expect::LengthOnly,
                ) {
                    // 長さ 0 は不正なので、4 バイトごとに 1 通ぶんの失敗になる。
                    Err(FrameError::Malformed(_)) => received += 1,
                    other => break other.expect_err("the script has no valid frame"),
                }
            };
            assert!(matches!(&err, FrameError::Io(e) if e.kind() == io::ErrorKind::TimedOut));
            assert!(state.gave_up());
            assert!(received <= 2, "{received}");
        });
    }

    #[test]
    fn reading_stops_when_the_grace_ends() {
        with_write_txn("stops", SHORT, |txn, hold| {
            let steps = [
                Step::Bytes(LENGTH),
                Step::UntilReleased,
                Step::UntilDeadline,
                Step::Bytes(b"hello"),
            ];
            let mut stream = script(hold, steps);
            let mut state = receive(SHORT, None);
            state.begin(Some(txn));
            let mut reader = state.reader(&mut stream, Some(txn));
            assert!(read_frame(&mut reader, Expect::Body(4, 64)).is_err());
            // 打ち切った後は、届いていても読まない。
            assert!(reader.read(&mut [0u8; 1]).is_err());
            assert!(state.gave_up());
        });
    }

    /// 読み取りタイムアウトが先に来たら、猶予は無く、トランザクションにも触れない。
    #[test]
    fn read_timeout_comes_first() {
        with_write_txn("base", LONG, |txn, hold| {
            let mut stream = script(hold.clone(), [Step::Bytes(LENGTH), Step::UntilDeadline]);
            let mut state = receive(LONG, Some(SHORT));
            state.begin(Some(txn));
            let err = read_frame(
                &mut state.reader(&mut stream, Some(txn)),
                Expect::Body(4, 64),
            )
            .expect_err("timed out");
            assert!(matches!(&err, FrameError::Io(e) if e.kind() == io::ErrorKind::TimedOut));
            assert!(!state.limit_reached());
            assert!(hold.deadline().is_some());
        });
    }

    /// 上限の後に始まった 1 通には、猶予を掛けない。
    #[test]
    fn no_grace_for_a_message_that_starts_after_the_limit() {
        struct Waiting;
        impl Read for Waiting {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                assert_eq!(receive_deadline::effective(), None);
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            }
        }
        with_write_txn("after", SHORT, |txn, _| {
            while txn.status() == TransactionStatus::InTransaction {
                std::thread::sleep(Duration::from_millis(5));
                txn.release_if_expired();
            }
            let mut state = receive(SHORT, Some(LONG));
            state.begin(Some(txn));
            let err = read_frame(
                &mut state.reader(&mut Waiting, Some(txn)),
                Expect::Body(4, 64),
            )
            .expect_err("the socket timeout is returned as is");
            assert!(matches!(&err, FrameError::Io(e) if e.kind() == io::ErrorKind::WouldBlock));
            assert!(!state.limit_reached());
        });
    }

    /// 長さの検証は、猶予の間も本文の確保より先に行う。
    #[test]
    fn length_is_validated_during_the_grace() {
        with_write_txn("length", SHORT, |txn, hold| {
            let mut stream = script(
                hold,
                [
                    Step::Bytes(&[0x7f]),
                    Step::UntilReleased,
                    Step::Bytes(&[0xff, 0xff, 0xff]),
                ],
            );
            let mut state = receive(LONG, None);
            state.begin(Some(txn));
            let got = read_frame(
                &mut state.reader(&mut stream, Some(txn)),
                Expect::Body(4, framing::MAX_MESSAGE_LEN),
            );
            assert!(matches!(got, Err(FrameError::TooLarge { .. })), "{got:?}");
        });
    }
}
