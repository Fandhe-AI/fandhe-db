//! 実行中の文のためのクライアント切断検出（Issue #1798。設計記録:
//! `docs/design/statement-interrupt.md`）。
//!
//! 役割: `handshake::post_auth_loop` が `'Q'`／`'E'` の処理に入るたびに、接続ソケットの複製を
//! probe する poll を engine の中断スコープ（`engine::interrupt`）へ積む。engine の走査ループが
//! 一定間隔で poll を呼び、切断を検出したら `57014` で走査を止める（切断後の空回りで接続スロット
//! と CPU を占有し続けないための資源保護）。
//!
//! 未読バイトがあると `MSG_PEEK` は FIN 到達後も同じバイトを返し続け、切断を判別できない
//! （Execute と Sync を続けて送って FIN で閉じる通常の拡張クエリで起きる）。そこで probe は
//! 読めるバイトを上限つきの side buffer（[`SideBuf`]）へ実際に読み取り、その後の read が 0 を
//! 返したら FIN と判定する。接続の受信経路は [`SideBufTcp`] で、次の読み取りの前にまず
//! side buffer を消費するため、バイトは欠けず順序も崩れない。side buffer が上限に達したら
//! 切断判定はせず生存扱いにする（クライアントがまだ送信している状態。無制限確保の禁止）。
//!
//! PostgreSQL 17 との差: PG は既定（`client_connection_check_interval = 0`）では実行中の切断を
//! 検出しない。本実装は安全側で常に検出する。書き込み側だけ閉じた（半閉じ）クライアントも
//! 切断として扱う。

use std::cell::RefCell;
use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::rc::Rc;
use std::time::{Duration, Instant};

use engine::interrupt::{InterruptGuard, InterruptReason, InterruptScope};

use crate::limits::MAX_RESPONSE_BUFFER_BYTES;
use crate::{receive_deadline, send_deadline};

/// ソケット probe の最小間隔。engine 側の poll 頻度（`CHECK_STRIDE` 行ごと）が高くても、
/// システムコールはこの間隔に 1 回へ抑える。スコープ導入後の初回は必ず probe する。
pub(crate) const PROBE_INTERVAL: Duration = Duration::from_millis(250);

/// side buffer の上限バイト数。untrusted な受信データの先読み量を有界にする。
/// 1 回の probe で読むのもこの残量までで、満杯の間は切断判定をしない（生存扱い）。
pub(crate) const SIDE_BUF_CAP: usize = 64 * 1024;

/// 期限の直前の読み書きで設定する待ちの最小値（ソケットのタイムアウトは 0 を受け付けない）。
const MIN_WAIT: Duration = Duration::from_millis(1);

/// probe が先読みした未消費バイトの退避先。`SideBufTcp::read` が先頭から消費する。
#[derive(Debug, Default)]
pub(crate) struct SideBuf {
    buf: Vec<u8>,
    pos: usize,
}

impl SideBuf {
    /// 未消費バイト数。
    fn pending(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    /// 消費済み領域を詰める。追記前に必ず呼び、保持量（`buf.len()`・確保量）を未消費分で抑える。
    fn compact(&mut self) {
        if self.pos > 0 {
            self.buf.drain(..self.pos.min(self.buf.len()));
            self.pos = 0;
        }
    }

    /// 先頭から最大 `out.len()` バイトを `out` へ移して件数を返す。
    fn drain_into(&mut self, out: &mut [u8]) -> usize {
        let src = self.buf.get(self.pos..).unwrap_or(&[]);
        let n = src.len().min(out.len());
        if let (Some(dst), Some(s)) = (out.get_mut(..n), src.get(..n)) {
            dst.copy_from_slice(s);
        }
        self.pos = self.pos.saturating_add(n);
        if self.pos >= self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        }
        n
    }
}

/// 切断検出用の複製ソケットと、受信経路と共有する side buffer の組。
pub struct LivenessProbe {
    sock: TcpStream,
    side: Rc<RefCell<SideBuf>>,
}

/// 接続の受信経路になる `TcpStream` ラッパー（`handshake` が接続の受付の直後に包む。
/// TLS 接続では `TlsStream` の下層になるため、side buffer は TLS レコード復号より前の生バイト列
/// で順序が保たれる）。読み取りは side buffer を先に消費する。
///
/// 読み取りは [`crate::receive_deadline`] の期限を越えて待たない。そのためにソケットのタイムアウトを
/// 短くすることがあるので、呼び出し元が設定した値は別に持つ。書き込みは [`crate::send_deadline`] に従い、
/// 一度失敗したら以後もすべて失敗する（書きかけの応答の後に、別の応答を続けないため）。
pub(crate) struct SideBufTcp {
    sock: TcpStream,
    side: Rc<RefCell<SideBuf>>,
    /// 呼び出し元が設定した読み取りタイムアウト。
    read_timeout: Option<Duration>,
    /// いまソケットに設定してある読み取りタイムアウト。
    applied_timeout: Option<Duration>,
    /// 呼び出し元が設定した書き込みタイムアウト。
    write_timeout: Option<Duration>,
    /// いまソケットに設定してある書き込みタイムアウト。
    applied_write_timeout: Option<Duration>,
    /// 送信の期限を過ぎてから書いたバイト数。
    sent_past_deadline: usize,
    send_failed: bool,
}

impl SideBufTcp {
    /// 空の side buffer を持つラッパーを作る。読み取りタイムアウトはソケットの現在の値を引き継ぐ。
    pub(crate) fn new(sock: TcpStream) -> io::Result<Self> {
        let read_timeout = sock.read_timeout()?;
        let write_timeout = sock.write_timeout()?;
        Ok(Self {
            sock,
            side: Rc::new(RefCell::new(SideBuf::default())),
            read_timeout,
            applied_timeout: read_timeout,
            write_timeout,
            applied_write_timeout: write_timeout,
            sent_past_deadline: 0,
            send_failed: false,
        })
    }

    /// 呼び出し元が設定した読み取りタイムアウト。
    pub(crate) fn read_timeout(&self) -> Option<Duration> {
        self.read_timeout
    }

    /// 読み取りタイムアウトを設定する。
    pub(crate) fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.sock.set_read_timeout(timeout)?;
        self.read_timeout = timeout;
        self.applied_timeout = timeout;
        Ok(())
    }

    /// ソケットの読み取りタイムアウトを `want` に合わせる。
    fn apply_timeout(&mut self, want: Option<Duration>) -> io::Result<()> {
        if self.applied_timeout != want {
            self.sock.set_read_timeout(want)?;
            self.applied_timeout = want;
        }
        Ok(())
    }

    /// 書き込みタイムアウトを設定する。
    pub(crate) fn set_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.sock.set_write_timeout(timeout)?;
        self.write_timeout = timeout;
        self.applied_write_timeout = timeout;
        Ok(())
    }

    /// ソケットの書き込みタイムアウトを `want` に合わせる。
    fn apply_write_timeout(&mut self, want: Option<Duration>) -> io::Result<()> {
        if self.applied_write_timeout != want {
            self.sock.set_write_timeout(want)?;
            self.applied_write_timeout = want;
        }
        Ok(())
    }

    /// 送信の期限（書き込みの占有を持つ間の、トランザクションの時間の上限）を越えて待たずに書く。
    fn write_within_deadline(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            let Some(deadline) = send_deadline::deadline() else {
                self.sent_past_deadline = 0;
                self.apply_write_timeout(self.write_timeout)?;
                return self.sock.write(buf);
            };
            let rest = deadline.saturating_duration_since(Instant::now());
            if rest.is_zero() {
                return self.write_past_deadline(buf);
            }
            self.sent_past_deadline = 0;
            let rest = rest.max(MIN_WAIT);
            let cut_short = self.write_timeout.is_none_or(|own| rest < own);
            self.apply_write_timeout(if cut_short {
                Some(rest)
            } else {
                self.write_timeout
            })?;
            let started = Instant::now();
            match self.sock.write(buf) {
                // 期限に合わせて短くした待ちが明けた。先頭で期限を確かめ直す。
                Err(e)
                    if cut_short
                        && matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
                        && started.elapsed() >= rest / 2 => {}
                result => return result,
            }
        }
    }

    /// 期限を過ぎた後の書き込み。待たずに書ける分だけを、応答のバッファ 1 つ分まで通す
    /// （上限の間際に終わった文の、短い応答を届けるため）。
    fn write_past_deadline(&mut self, buf: &[u8]) -> io::Result<usize> {
        let allowed = MAX_RESPONSE_BUFFER_BYTES.saturating_sub(self.sent_past_deadline);
        let limit = || {
            io::Error::new(
                ErrorKind::TimedOut,
                "transaction time limit reached while sending a response",
            )
        };
        let part = match buf.get(..buf.len().min(allowed)) {
            Some(part) if !part.is_empty() => part,
            _ => return Err(limit()),
        };
        self.sock.set_nonblocking(true)?;
        let result = self.sock.write(part);
        self.sock.set_nonblocking(false)?;
        match result {
            Ok(n) => {
                self.sent_past_deadline = self.sent_past_deadline.saturating_add(n);
                Ok(n)
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => Err(limit()),
            Err(e) => Err(e),
        }
    }

    /// 包みを外してソケットを返す（TLS ハンドシェイクへ渡すため）。読み取りタイムアウトは呼び出し元の
    /// 設定値へ戻す。先読みした分が残っていれば失わせずにエラーにする。
    pub(crate) fn into_socket(mut self) -> io::Result<TcpStream> {
        if self.side.borrow().pending() > 0 {
            return Err(io::Error::other("unread bytes before the TLS handshake"));
        }
        self.apply_timeout(self.read_timeout)?;
        Ok(self.sock)
    }

    /// 下層の `TcpStream`（タイムアウト設定・shutdown・複製用）。
    pub(crate) fn socket(&self) -> &TcpStream {
        &self.sock
    }

    /// 切断検出用の probe を作る（ソケット複製が取れなければ `None`）。
    pub(crate) fn probe(&self) -> Option<LivenessProbe> {
        Some(LivenessProbe {
            sock: self.sock.try_clone().ok()?,
            side: Rc::clone(&self.side),
        })
    }
}

impl Read for SideBufTcp {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            // 期限はデータの有無より先に確かめる（続けて届く間も期限で戻るため）。
            let remaining = match receive_deadline::effective() {
                Some(deadline) => {
                    let rest = deadline.saturating_duration_since(Instant::now());
                    if rest.is_zero() {
                        return Err(io::Error::new(
                            ErrorKind::TimedOut,
                            "receive deadline exceeded",
                        ));
                    }
                    Some(rest.max(MIN_WAIT))
                }
                None => None,
            };
            {
                let mut side = self.side.borrow_mut();
                if side.pending() > 0 {
                    return Ok(side.drain_into(buf));
                }
            }
            let cut_short = match (remaining, self.read_timeout) {
                (Some(rest), Some(own)) => rest < own,
                (Some(_), None) => true,
                (None, _) => false,
            };
            self.apply_timeout(if cut_short {
                remaining
            } else {
                self.read_timeout
            })?;
            let started = Instant::now();
            match self.sock.read(buf) {
                // 期限に合わせて短くした待ちが明けた。先頭で期限を確かめ直す。待たずに戻ったとき
                // （非ブロッキングのソケット）は、繰り返さずにエラーを返す。
                Err(e)
                    if cut_short
                        && matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
                        && remaining.is_some_and(|r| started.elapsed() >= r / 2) => {}
                result => return result,
            }
        }
    }
}

impl Write for SideBufTcp {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.send_failed {
            return Err(io::Error::new(
                ErrorKind::BrokenPipe,
                "an earlier write on this connection failed",
            ));
        }
        let result = self.write_within_deadline(buf);
        if matches!(&result, Err(e) if e.kind() != ErrorKind::Interrupted) {
            self.send_failed = true;
        }
        result
    }

    fn flush(&mut self) -> io::Result<()> {
        self.sock.flush()
    }
}

/// ソケットが切断されたかを 1 回判定する。読めるバイトは side buffer へ退避する（失わない）。
///
/// 非ブロッキング化は複製と元ソケットで共有されるため、必ず blocking へ戻す。戻せなかった場合は
/// 接続を閉じる側（切断扱い）へ倒す。呼び出しは接続スレッド上で、他の読み書きと並行しない。
pub(crate) fn peer_is_gone(probe: &LivenessProbe) -> bool {
    if probe.sock.set_nonblocking(true).is_err() {
        return true;
    }
    let gone = drain_to_side(probe);
    if probe.sock.set_nonblocking(false).is_err() {
        return true;
    }
    gone
}

/// 非ブロッキングの `probe.sock` から side buffer の残量まで読み取り、FIN／エラーなら真。
fn drain_to_side(probe: &LivenessProbe) -> bool {
    let mut side = probe.side.borrow_mut();
    side.compact();
    let mut chunk = [0u8; 4096];
    loop {
        let room = SIDE_BUF_CAP.saturating_sub(side.pending());
        if room == 0 {
            // 上限に達した: クライアントはまだ送信中とみなし、切断判定はしない。
            return false;
        }
        let want = room.min(chunk.len());
        let Some(dst) = chunk.get_mut(..want) else {
            return true;
        };
        match (&probe.sock).read(dst) {
            // FIN 受信済み（相手が閉じた、または書き込み側を閉じた）。
            Ok(0) => return true,
            Ok(n) => {
                if let Some(got) = chunk.get(..n) {
                    side.buf.extend_from_slice(got);
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => return false,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            // ECONNRESET 等。
            Err(_) => return true,
        }
    }
}

/// `sock` の切断検出を現在のスレッドの中断スコープとして導入する。`sock` が `None`
/// （検出手段のない接続）なら何も導入しない。返ったガードの drop で外れる。
pub(crate) fn install(sock: Option<&Rc<LivenessProbe>>) -> Option<InterruptGuard> {
    let sock = Rc::clone(sock?);
    let mut last_probe: Option<Instant> = None;
    Some(InterruptScope::install(Box::new(move || {
        let now = Instant::now();
        if let Some(prev) = last_probe {
            if now.saturating_duration_since(prev) < PROBE_INTERVAL {
                return None;
            }
        }
        last_probe = Some(now);
        peer_is_gone(&sock).then_some(InterruptReason::ClientGone)
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receive_deadline::FrameDeadlineGuard;
    use std::net::TcpListener;

    fn pair() -> (SideBufTcp, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let c = TcpStream::connect(l.local_addr().expect("addr")).expect("connect");
        let (s, _) = l.accept().expect("accept");
        (SideBufTcp::new(s).expect("wrap"), c)
    }

    fn probe_of(server: &SideBufTcp) -> LivenessProbe {
        server.probe().expect("probe")
    }

    #[test]
    fn idle_peer_is_alive() {
        let (server, _client) = pair();
        assert!(!peer_is_gone(&probe_of(&server)));
    }

    #[test]
    fn closed_peer_is_gone() {
        let (server, client) = pair();
        drop(client);
        // FIN の到達を待つ。
        std::thread::sleep(Duration::from_millis(50));
        assert!(peer_is_gone(&probe_of(&server)));
    }

    /// 未読バイトが残ったままの FIN を検出する（MSG_PEEK では判別できなかったケース）。
    #[test]
    fn unread_bytes_then_fin_is_gone() {
        let (server, mut client) = pair();
        client.write_all(b"ES").expect("write");
        drop(client);
        std::thread::sleep(Duration::from_millis(50));
        assert!(peer_is_gone(&probe_of(&server)));
    }

    /// FIN 前の未読バイトは生存扱いで、side buffer へ退避されて後続の read で欠けず順に読める。
    #[test]
    fn unread_bytes_are_alive_and_read_back_in_order() {
        let (mut server, mut client) = pair();
        let probe = probe_of(&server);
        client.write_all(b"abc").expect("write");
        std::thread::sleep(Duration::from_millis(50));
        assert!(!peer_is_gone(&probe));
        // 退避後に届いたバイトも順序どおり後ろへ続く。
        client.write_all(b"def").expect("write");
        std::thread::sleep(Duration::from_millis(50));
        assert!(!peer_is_gone(&probe));
        let mut got = [0u8; 6];
        server.read_exact(&mut got).expect("read back");
        assert_eq!(&got, b"abcdef");
        // 退避分を読み切ったあとは通常どおりソケットから読む。
        client.write_all(b"g").expect("write");
        let mut b = [0u8; 1];
        server.read_exact(&mut b).expect("read live");
        assert_eq!(&b, b"g");
    }

    /// 小さい `buf` での読み取りでも side buffer を分割して順に返す。
    #[test]
    fn side_buffer_drains_in_small_reads() {
        let (mut server, mut client) = pair();
        client.write_all(b"wxyz").expect("write");
        std::thread::sleep(Duration::from_millis(50));
        assert!(!peer_is_gone(&probe_of(&server)));
        let mut one = [0u8; 1];
        let mut out = Vec::new();
        for _ in 0..4 {
            server.read_exact(&mut one).expect("read");
            out.extend_from_slice(&one);
        }
        assert_eq!(out, b"wxyz");
    }

    /// 退避後に FIN が来ても、退避済みバイトは切断判定後も読み出せる。
    #[test]
    fn buffered_bytes_survive_fin() {
        let (mut server, mut client) = pair();
        let probe = probe_of(&server);
        client.write_all(b"ES").expect("write");
        drop(client);
        std::thread::sleep(Duration::from_millis(50));
        assert!(peer_is_gone(&probe));
        let mut got = [0u8; 2];
        server.read_exact(&mut got).expect("buffered bytes kept");
        assert_eq!(&got, b"ES");
        assert_eq!(server.read(&mut got).expect("eof"), 0);
    }

    /// side buffer が上限に達したら切断判定はせず生存扱いにし、確保量も上限を超えない。
    #[test]
    fn full_side_buffer_is_alive_and_bounded() {
        let (mut server, mut client) = pair();
        let probe = probe_of(&server);
        let payload = vec![7u8; SIDE_BUF_CAP + 4096];
        let writer = std::thread::spawn(move || {
            client.write_all(&payload).expect("write");
            client
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(!peer_is_gone(&probe));
        assert!(probe.side.borrow().pending() <= SIDE_BUF_CAP);
        // 全量が欠けず読める。
        let mut all = vec![0u8; SIDE_BUF_CAP + 4096];
        server.read_exact(&mut all).expect("read all");
        assert!(all.iter().all(|&b| b == 7));
        drop(writer.join().expect("join"));
    }

    /// 未消費データを常に残したまま probe と部分 read を繰り返しても、保持量（len・capacity）が
    /// 上限内に収まる（消費済み領域を詰めずに追記し続けるとメモリが増え続けた）。
    #[test]
    fn repeated_probe_and_partial_read_keeps_memory_bounded() {
        let (mut server, mut client) = pair();
        let probe = probe_of(&server);
        for _ in 0..2000 {
            client.write_all(&[1u8; 100]).expect("write");
            std::thread::sleep(Duration::from_millis(1));
            assert!(!peer_is_gone(&probe));
            // 常に未消費データを残すため、書いた量より少なく読む。
            let mut small = [0u8; 90];
            server.read_exact(&mut small).expect("partial read");
            let side = probe.side.borrow();
            assert!(side.buf.len() <= SIDE_BUF_CAP, "len {}", side.buf.len());
            assert!(
                side.buf.capacity() <= 2 * SIDE_BUF_CAP,
                "cap {}",
                side.buf.capacity()
            );
        }
    }

    #[test]
    fn socket_is_blocking_again_after_probe() {
        let (mut server, mut client) = pair();
        assert!(!peer_is_gone(&probe_of(&server)));
        server
            .socket()
            .set_read_timeout(Some(Duration::from_millis(100)))
            .expect("timeout");
        // blocking に戻っていれば、データ無しの read はタイムアウトまで待機する。
        let t = Instant::now();
        let mut b = [0u8; 1];
        let err = server.read(&mut b).expect_err("no data");
        assert!(matches!(
            err.kind(),
            ErrorKind::WouldBlock | ErrorKind::TimedOut
        ));
        assert!(t.elapsed() >= Duration::from_millis(80), "read must block");
        client.write_all(b"y").expect("write");
        server.read_exact(&mut b).expect("read after probe");
        assert_eq!(&b, b"y");
    }

    #[test]
    fn install_without_socket_is_none() {
        assert!(install(None).is_none());
    }

    fn is_timeout(e: &io::Error) -> bool {
        matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
    }

    /// 期限があっても、先に来る読み取りタイムアウトはそのまま効く。
    #[test]
    fn own_timeout_applies_when_it_comes_before_the_deadline() {
        let (mut server, _client) = pair();
        server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("timeout");
        let _deadline = FrameDeadlineGuard::set(Instant::now() + Duration::from_secs(60));
        let started = Instant::now();
        let err = server.read(&mut [0u8; 1]).expect_err("no data");
        assert!(is_timeout(&err), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    /// 期限で戻った後は、呼び出し元の読み取りタイムアウトへ戻り、続きを読める。
    #[test]
    fn deadline_bounds_the_wait_and_leaves_the_own_timeout() {
        let (mut server, mut client) = pair();
        server
            .set_read_timeout(Some(Duration::from_secs(60)))
            .expect("timeout");
        {
            let _deadline = FrameDeadlineGuard::set(Instant::now() + Duration::from_millis(50));
            let err = server.read(&mut [0u8; 1]).expect_err("deadline");
            assert_eq!(err.kind(), ErrorKind::TimedOut);
            // 期限を過ぎていれば、届いているデータも返さない。
            client.write_all(b"x").expect("write");
            let err = server.read(&mut [0u8; 1]).expect_err("deadline");
            assert_eq!(err.kind(), ErrorKind::TimedOut);
        }
        assert_eq!(server.read_timeout(), Some(Duration::from_secs(60)));
        let mut b = [0u8; 1];
        server.read_exact(&mut b).expect("read after the deadline");
        assert_eq!(&b, b"x");
        assert_eq!(server.applied_timeout, Some(Duration::from_secs(60)));
    }

    /// 包みを外したソケットには、期限のために短くした値でなく呼び出し元の設定値が残る。
    #[test]
    fn into_socket_restores_the_own_timeout() {
        let (mut server, _client) = pair();
        let own = Some(Duration::from_secs(60));
        server.set_read_timeout(own).expect("timeout");
        {
            let _deadline = FrameDeadlineGuard::set(Instant::now() + Duration::from_millis(20));
            server.read(&mut [0u8; 1]).expect_err("deadline");
        }
        assert_ne!(server.applied_timeout, own);
        let sock = server.into_socket().expect("no unread bytes");
        assert_eq!(sock.read_timeout().expect("timeout"), own);

        let (server, _client) = pair();
        server.side.borrow_mut().buf.push(b'x');
        assert!(server.into_socket().is_err());
    }

    /// 非ブロッキングのソケットでは、期限まで繰り返さずに `WouldBlock` を返す。
    #[test]
    fn nonblocking_socket_returns_would_block_before_the_deadline() {
        let (mut server, _client) = pair();
        server.sock.set_nonblocking(true).expect("nonblocking");
        let _deadline = FrameDeadlineGuard::set(Instant::now() + Duration::from_secs(60));
        let started = Instant::now();
        let err = server.read(&mut [0u8; 1]).expect_err("no data");
        assert_eq!(err.kind(), ErrorKind::WouldBlock);
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    /// 送信の期限が来たら待つのをやめ、その後の書き込みもすべて失敗する。
    #[test]
    fn write_waits_no_longer_than_the_send_deadline() {
        let (mut server, mut client) = pair();
        let own = Some(Duration::from_secs(60));
        server.set_write_timeout(own).expect("timeout");
        let hold = send_deadline::fix_for_test(Instant::now() + Duration::from_millis(200));
        let started = Instant::now();
        let err = server
            .write_all(&vec![0u8; 64 << 20])
            .expect_err("past the deadline");
        assert_eq!(err.kind(), ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(30));
        drop(hold);
        let mut buf = vec![0u8; 1 << 20];
        client.read_exact(&mut buf).expect("read");
        let err = server.write(b"x").expect_err("the connection has failed");
        assert_eq!(err.kind(), ErrorKind::BrokenPipe);
    }

    /// 期限を過ぎていても、待たずに書ける短い応答は届く。応答のバッファ 1 つ分を超えたら失敗する。
    #[test]
    fn short_response_is_sent_after_the_send_deadline() {
        let (mut server, mut client) = pair();
        let _hold = send_deadline::fix_for_test(Instant::now());
        server.write_all(b"ok").expect("short response");
        let mut buf = [0u8; 2];
        client.read_exact(&mut buf).expect("read");
        assert_eq!(&buf, b"ok");

        let reader = std::thread::spawn(move || {
            let mut rest = Vec::new();
            let _ = client.read_to_end(&mut rest);
            rest.len()
        });
        let err = server
            .write_all(&vec![0u8; MAX_RESPONSE_BUFFER_BYTES])
            .expect_err("more than one buffer");
        assert_eq!(err.kind(), ErrorKind::TimedOut);
        drop(server);
        assert!(reader.join().expect("join") < MAX_RESPONSE_BUFFER_BYTES);
    }

    /// 占有を持たなければ、呼び出し元の書き込みタイムアウトへ戻る。
    #[test]
    fn write_restores_the_own_timeout_without_a_hold() {
        let (mut server, mut client) = pair();
        let own = Some(Duration::from_secs(60));
        server.set_write_timeout(own).expect("timeout");
        {
            let _hold = send_deadline::fix_for_test(Instant::now() + Duration::from_secs(10));
            server.write_all(b"a").expect("write");
            assert_ne!(server.applied_write_timeout, own);
        }
        server.write_all(b"b").expect("write");
        assert_eq!(server.sock.write_timeout().expect("timeout"), own);
        let mut buf = [0u8; 2];
        client.read_exact(&mut buf).expect("read");
        assert_eq!(&buf, b"ab");
    }

    /// 先読みした分にも期限が効き、外れた後に欠けず読める。
    #[test]
    fn deadline_applies_to_the_side_buffer() {
        let (mut server, _client) = pair();
        server.side.borrow_mut().buf.extend_from_slice(b"ab");
        {
            let _deadline = FrameDeadlineGuard::set(Instant::now());
            let err = server.read(&mut [0u8; 2]).expect_err("deadline");
            assert_eq!(err.kind(), ErrorKind::TimedOut);
        }
        let mut got = [0u8; 2];
        server.read_exact(&mut got).expect("read");
        assert_eq!(&got, b"ab");
    }
}
