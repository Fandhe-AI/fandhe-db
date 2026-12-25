#!/usr/bin/env python3
"""Issue #3698（SQL-80・TASK-349 のポインタ。親 #3533）の PostgreSQL 17 照合用 pg wire ドライバ。

`scripts/pg17_compare.sh` が起動した使い捨ての `postgres:17` と wire-server の両方へ、同じシナリオ
ファイルを流し、正規化した記録（transcript）を標準出力へ出す。2 つの記録を `diff` するのが照合の本体で、
このファイルは「シナリオの解釈・メッセージ枠の組み立て・応答の正規化」だけを担う。標準ライブラリのみ
（外部クライアント・依存を増やさない）。

記録に出すのはコマンドタグ・結果行の値・ErrorResponse の SQLSTATE・ReadyForQuery の Tx 状態・
Describe の引数 OID と列名・型 OID だけで、エラー文言は出さない（PG と本実装で異なるのが既定のため）。

シナリオの指示子（1 行 1 命令。`#` で始まる行は注釈）:
- `Q <sql>`: 簡易クエリ。`Q! <sql>`: 行・列を記録せず、タグと SQLSTATE だけを出す（EXPLAIN 用）。
- `QN <sql>`: `Q` と同じで、NoticeResponse も `NOTICE <重大度> <SQLSTATE> <文言>[ DETAIL <詳細>]` の 1 行で記録する
  （CASCADE の連鎖の通知を照合する Issue #4413 用。通知の文言は opt-in の指示子でだけ出し、既存のシナリオの記録は変えない）。
- `QP <sql>`: `Q` と同じで、`TimeZone` の ParameterStatus も `PARAM TimeZone <値>` で記録する。`SP`: 同じく記録する `S`
  （Issue #4554。PG は本実装が通知しない設定も通知するため `TimeZone` だけ）。
- `P <stmt> <sql>` / `B <portal> <stmt> [params...]` / `D S|P <name>` / `E <portal> [maxrows]` /
  `C S|P <name>`: 拡張クエリのメッセージ。`S`（Sync）まで送らず溜め、応答は Sync で読んで出す。
  param の `\\N` は NULL。ファイル末尾に溜まりが残れば Sync を自動で足す。
- `Q2 <sql>`: 2 本目の接続（別接続）で簡易クエリを流す。主接続の拡張命令は Sync しない。読み取り専用で使う
  （書き込みが主接続の行ロックと衝突すると受信タイムアウトまで待つ）。直前の拡張命令の後に `H` が要る。
  応答の行頭は `[2] `。`H`: Flush を送り、その時点で返る応答（送った拡張命令 1 通につき完了 1 つ）を読む。
- `QI <sql>`: 主接続で Sync を足さずに簡易クエリを流し、ReadyForQuery まで読む（同じ Sync サイクルへの割り込み。
  後続の `D`・`S` は同じ区間。Issue #4574）。直前の拡張命令の後に `H` が要る。区間がエラーで止まった後は使えない
  （サーバーが Sync まで読み捨てる）。
- `P`・`B`・`D`・`C`・`E` の名前の `""` は無名（空の名前）。
- `@pg` / `@fandhe`: 次の 1 行をそのターゲットだけで実行する（他方では飛ばす）。対象にできるのは `Q`・`Q!`・`QN` だけ
  （`S`・`H`・`Q2` と P/B/D/E/C は両側のシナリオ解析で拒否する）。片側だけの準備なので、その SQL・応答は比較用の記録
  （標準出力）に出さず、`--diag` で指定した診断用ファイルにだけ書く。共通の拡張命令が Sync 待ちで溜まっている間は、
  Sync の位置がずれるため片側の `Q`・`Q!` も拒否する（`S` の後に置く）。

受信は untrusted として扱う: メッセージ長に上限を設け（負値・過小値は拒否）、受信にタイムアウトを
かけ、未知のメッセージ種別・未対応の認証方式では記録を打ち切って非 0 で終了する（fail-closed）。

終了コード: 0 正常、2 使用法・接続・認証の失敗、3 プロトコル違反。
"""

import argparse
import io
import os
import socket
import struct
import sys

MAX_MSG_LEN = 64 * 1024 * 1024
RECV_TIMEOUT_SECS = 30
# Flush の応答で拡張命令 1 通ごとに 1 つ返る完了メッセージ（P→1・B→2・C→3・E→C/I/s・D→T/n）
FLUSH_DONE = frozenset((b"1", b"2", b"3", b"C", b"I", b"s", b"T", b"n"))


class ProtocolError(Exception):
    """受信データが想定外（長さ不正・未知の種別・未対応の認証）。記録を打ち切る。"""


class ScenarioError(Exception):
    """シナリオの行が不正。"""


def frame(tag, body):
    """型バイト + 長さ（自身を含む）+ 本体のメッセージ枠を作る。"""
    return tag + struct.pack("!I", len(body) + 4) + body


def parse_scenario(text, target):
    """シナリオ本文を `(命令, 引数文字列, 片側のみか)` のリストへ解析する。`@pg`/`@fandhe` を target で振り分ける。

    片側のみ（`@pg`/`@fandhe` で選ばれた行）の命令は第 3 要素が True で、`run` が比較用の記録から外す。"""
    cmds = []
    only = None
    pending = False
    unflushed = False
    for lineno, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if line in ("@pg", "@fandhe"):
            if only is not None:
                raise ScenarioError("line %d: consecutive target directives" % lineno)
            only = line[1:]
            continue
        head, _, rest = line.partition(" ")
        if head not in ("Q", "Q!", "QN", "QP", "QI", "P", "B", "D", "E", "C", "S", "SP", "H", "Q2"):
            raise ScenarioError("line %d: unknown directive %r" % (lineno, head))
        if head not in ("S", "SP", "E", "H") and not rest.strip():
            raise ScenarioError("line %d: directive %s needs arguments" % (lineno, head))
        if only is not None and head not in ("Q", "Q!", "QN"):
            raise ScenarioError("line %d: target directive applies to Q, Q! or QN only, not %s" % (lineno, head))
        if only is not None and pending:
            # 片側の Q が溜まった共通バッチを Sync すると両側で Sync の位置がずれる。両ターゲットで同じく拒否する
            raise ScenarioError("line %d: one-sided %s while a common extended batch is pending" % (lineno, head))
        if head in ("Q2", "QI"):
            # QI は Sync を送らないので `pending` は下ろさない
            if unflushed:
                raise ScenarioError("line %d: %s needs H after the last extended command" % (lineno, head))
        elif head in ("Q", "Q!", "QN", "QP", "S", "SP"):
            pending = False
            unflushed = False
        elif head == "H":
            unflushed = False
        else:
            pending = True
            unflushed = True
        keep = only is None or only == target
        one_sided = only is not None
        only = None
        if keep:
            cmds.append((head, rest.strip(), one_sided))
    if only is not None:
        raise ScenarioError("dangling target directive at end of file")
    return cmds


def escape_value(value):
    """行の値を 1 行・タブ区切りに収める。NULL は `\\N`。"""
    if value is None:
        return "\\N"
    return value.replace("\\", "\\\\").replace("\t", "\\t").replace("\n", "\\n").replace("\r", "\\r")


def parse_error_fields(payload, what):
    """ErrorResponse・NoticeResponse の本体を `{種別: 値}` へ。`(種別 1 バイト + NUL 終端文字列)` の繰り返しと
    末尾の終端 0 バイトに完全一致しなければ ProtocolError。"""
    fields = {}
    off = 0
    while True:
        if off >= len(payload):
            raise ProtocolError("unterminated %s" % what)
        kind = payload[off : off + 1]
        off += 1
        if kind == b"\0":
            break
        end = payload.find(b"\0", off)
        if end < 0:
            raise ProtocolError("unterminated field in %s" % what)
        fields[kind] = decode_strict(payload[off:end], what)
        off = end + 1
    if off != len(payload):
        raise ProtocolError("trailing bytes in %s" % what)
    return fields


def render_notice(fields):
    """NoticeResponse のフィールドを `NOTICE <V（無ければ S）> <C> <M>[ DETAIL <D>]` の 1 行へ（値は 1 行化）。"""
    sev = fields.get(b"V", fields.get(b"S", "?"))
    line = "NOTICE %s %s %s" % (
        escape_value(sev),
        escape_value(fields.get(b"C", "?????")),
        escape_value(fields.get(b"M", "")),
    )
    if b"D" in fields:
        line += " DETAIL " + escape_value(fields[b"D"])
    return line


def error_sqlstate(payload):
    """ErrorResponse の `C`（SQLSTATE）を取り出す。形が不正なら ProtocolError、`C` が無ければ `?????`。"""
    return parse_error_fields(payload, "ErrorResponse").get(b"C", "?????")


def parse_ready_for_query(payload):
    """ReadyForQuery の Tx 状態。長さ 1 で I/T/E のいずれかだけを許す。"""
    if len(payload) != 1 or payload not in (b"I", b"T", b"E"):
        raise ProtocolError("bad ReadyForQuery")
    return payload.decode()


def parse_command_complete(payload):
    """CommandComplete のタグ。NUL はちょうど 1 つで末尾にあること。"""
    if not payload.endswith(b"\0") or b"\0" in payload[:-1]:
        raise ProtocolError("bad CommandComplete terminator")
    return decode_strict(payload[:-1], "CommandComplete")


def expect_empty(payload, what):
    """本来空のペイロードのメッセージ。余剰バイトは ProtocolError。"""
    if payload:
        raise ProtocolError("unexpected payload in %s" % what)


def check_parameter_status(payload):
    """ParameterStatus は NUL 終端の文字列 2 つちょうど。`(名前, 値)` を返す。"""
    parts = payload.split(b"\0")
    if len(parts) != 3 or parts[2] != b"":
        raise ProtocolError("bad ParameterStatus")
    name, value = (decode_strict(part, "ParameterStatus") for part in parts[:2])
    return name, value


def check_backend_key_data(payload):
    """BackendKeyData は PID とキーの 4 バイト整数 2 つ（8 バイト）ちょうど。"""
    if len(payload) != 8:
        raise ProtocolError("bad BackendKeyData")


def decode_strict(raw, what):
    """UTF-8 として厳密に復号する。不正なバイト列は U+FFFD と同じ記録になり差を隠すため ProtocolError。"""
    try:
        return raw.decode("utf-8")
    except UnicodeDecodeError:
        raise ProtocolError("invalid UTF-8 in %s" % what)


def parse_row_description(payload):
    """RowDescription を `列名:型OID` の列へ。長さは検証する。"""
    if len(payload) < 2:
        raise ProtocolError("short RowDescription")
    (n,) = struct.unpack("!H", payload[:2])
    off = 2
    out = []
    for _ in range(n):
        end = payload.find(b"\0", off)
        if end < 0 or end + 19 > len(payload):
            raise ProtocolError("bad RowDescription")
        name = decode_strict(payload[off:end], "RowDescription")
        (type_oid,) = struct.unpack("!I", payload[end + 7 : end + 11])
        out.append("%s:%d" % (name, type_oid))
        off = end + 19
    if off != len(payload):
        raise ProtocolError("trailing bytes in RowDescription")
    return out


def parse_data_row(payload):
    """DataRow を文字列（NULL は None）の列へ。"""
    if len(payload) < 2:
        raise ProtocolError("short DataRow")
    (n,) = struct.unpack("!H", payload[:2])
    off = 2
    row = []
    for _ in range(n):
        if off + 4 > len(payload):
            raise ProtocolError("bad DataRow")
        (ln,) = struct.unpack("!i", payload[off : off + 4])
        off += 4
        if ln == -1:
            row.append(None)
            continue
        if ln < 0:
            # -1 だけが NULL。それ以外の負値は不正な長さとして記録を打ち切る（fail-closed）
            raise ProtocolError("bad DataRow length %d" % ln)
        if off + ln > len(payload):
            raise ProtocolError("bad DataRow length")
        row.append(decode_strict(payload[off : off + ln], "DataRow"))
        off += ln
    if off != len(payload):
        raise ProtocolError("trailing bytes in DataRow")
    return row


def parse_param_description(payload):
    """ParameterDescription を OID の列へ。"""
    if len(payload) < 2:
        raise ProtocolError("short ParameterDescription")
    (n,) = struct.unpack("!H", payload[:2])
    if len(payload) != 2 + 4 * n:
        raise ProtocolError("bad ParameterDescription length")
    return [str(struct.unpack("!I", payload[2 + 4 * i : 6 + 4 * i])[0]) for i in range(n)]


class Conn:
    """1 本の pg wire 接続。cleartext/trust 認証と、本ドライバが使うメッセージだけを扱う。"""

    def __init__(self, host, port, user, dbname, password):
        self.sock = socket.create_connection((host, port), timeout=RECV_TIMEOUT_SECS)
        self.sock.settimeout(RECV_TIMEOUT_SECS)
        params = b"user\0" + user.encode() + b"\0database\0" + dbname.encode() + b"\0\0"
        body = struct.pack("!I", 196608) + params
        self.sock.sendall(struct.pack("!I", len(body) + 4) + body)
        while True:
            ty, payload = self.read_msg()
            if ty == b"R":
                if len(payload) < 4:
                    raise ProtocolError("short Authentication")
                (code,) = struct.unpack("!I", payload[:4])
                if code in (0, 3) and len(payload) != 4:
                    raise ProtocolError("bad Authentication length")
                if code == 3:
                    pw = password.encode() + b"\0"
                    self.sock.sendall(frame(b"p", pw))
                elif code != 0:
                    raise ProtocolError("unsupported authentication method %d" % code)
            elif ty == b"E":
                raise ProtocolError("authentication failed (%s)" % error_sqlstate(payload))
            elif ty == b"Z":
                parse_ready_for_query(payload)
                return
            elif ty == b"S":
                check_parameter_status(payload)
            elif ty == b"K":
                check_backend_key_data(payload)
            elif ty == b"N":
                parse_error_fields(payload, "NoticeResponse")
            else:
                raise ProtocolError("unexpected message %r during startup" % ty)

    def recv_exact(self, n):
        buf = b""
        while len(buf) < n:
            chunk = self.sock.recv(n - len(buf))
            if not chunk:
                raise ProtocolError("connection closed")
            buf += chunk
        return buf

    def read_msg(self):
        head = self.recv_exact(5)
        (length,) = struct.unpack("!I", head[1:])
        if length < 4 or length > MAX_MSG_LEN:
            raise ProtocolError("bad message length %d" % length)
        return head[:1], self.recv_exact(length - 4)

    def send(self, data):
        self.sock.sendall(data)

    def render_msg(self, ty, p, quiet, notices=False, params=False):
        """Z 以外の 1 メッセージを検証して記録行（0 または 1 行）へ。未知の種別は ProtocolError（fail-closed）。

        N は notices のときだけ、S（`TimeZone` のみ）は params のときだけ記録する（既定は形の検証のみ）。K は形だけ検証する。
        quiet は行・列を出さないだけで、解析・検証は常に行う。"""
        if ty == b"N":
            f = parse_error_fields(p, "NoticeResponse")
            if notices:
                return [render_notice(f)]
        elif ty == b"S":
            name, value = check_parameter_status(p)
            if params and name == "TimeZone":
                return ["PARAM %s %s" % (name, escape_value(value))]
        elif ty == b"K":
            check_backend_key_data(p)
        elif ty == b"T":
            cols = parse_row_description(p)
            if not quiet:
                return ["COLS " + ",".join(cols)]
        elif ty == b"D":
            row = parse_data_row(p)
            if not quiet:
                return ["ROW " + "\t".join(escape_value(v) for v in row)]
        elif ty == b"C":
            return ["TAG " + parse_command_complete(p)]
        elif ty == b"I":
            expect_empty(p, "EmptyQueryResponse")
            return ["TAG (empty)"]
        elif ty == b"E":
            return ["ERR " + error_sqlstate(p)]
        elif ty == b"1":
            expect_empty(p, "ParseComplete")
            return ["PARSE_OK"]
        elif ty == b"2":
            expect_empty(p, "BindComplete")
            return ["BIND_OK"]
        elif ty == b"3":
            expect_empty(p, "CloseComplete")
            return ["CLOSE_OK"]
        elif ty == b"n":
            expect_empty(p, "NoData")
            return ["NODATA"]
        elif ty == b"s":
            expect_empty(p, "PortalSuspended")
            return ["SUSPENDED"]
        elif ty == b"t":
            return ["PARAMS " + ",".join(parse_param_description(p))]
        else:
            raise ProtocolError("unknown message type %r" % ty)
        return []

    def collect_until_ready(self, quiet, notices=False, params=False):
        """ReadyForQuery まで読み、記録行を返す。`quiet` は行・列を出さない（Q! 用）。`notices`（QN 用）・`params`（QP・SP 用）は記録を足す。"""
        lines = []
        while True:
            ty, p = self.read_msg()
            if ty == b"Z":
                lines.append("RFQ %s" % parse_ready_for_query(p))
                return lines
            lines.extend(self.render_msg(ty, p, quiet, notices, params))

    def collect_flushed(self, expected):
        """Flush の応答を読む。拡張命令 1 通につき完了メッセージ 1 つ（`FLUSH_DONE`）を数え、`expected` 個で止まる。

        戻り値は `(記録行, エラーで止まったか)`。ErrorResponse を受けたらサーバーは Sync まで読み捨てるため即停止する。
        Z が来るのは想定外で ProtocolError。"""
        lines = []
        while expected > 0:
            ty, p = self.read_msg()
            if ty == b"Z":
                raise ProtocolError("unexpected ReadyForQuery after Flush")
            lines.extend(self.render_msg(ty, p, False))
            if ty == b"E":
                return lines, True
            if ty in FLUSH_DONE:
                expected -= 1
        return lines, False


def cstr(s):
    return s.encode() + b"\0"


def ext_name(token):
    """シナリオ上の名前を送出する名前へ。`""` は無名（空の名前）。"""
    return "" if token == '""' else token


def build_ext(cmd, args):
    """拡張クエリの命令を 1 メッセージへ。不正な引数は ScenarioError。"""
    parts = args.split(" ")
    if cmd == "P":
        name, _, sql = args.partition(" ")
        if not sql.strip():
            raise ScenarioError("P needs <stmt> <sql>")
        return frame(b"P", cstr(ext_name(name)) + cstr(sql.strip()) + struct.pack("!H", 0))
    if cmd == "B":
        if len(parts) < 2:
            raise ScenarioError("B needs <portal> <stmt>")
        portal, stmt, params = ext_name(parts[0]), ext_name(parts[1]), parts[2:]
        body = cstr(portal) + cstr(stmt) + struct.pack("!H", 0) + struct.pack("!H", len(params))
        for prm in params:
            if prm == "\\N":
                body += struct.pack("!i", -1)
            else:
                raw = prm.encode()
                body += struct.pack("!i", len(raw)) + raw
        return frame(b"B", body + struct.pack("!H", 0))
    if cmd in ("D", "C"):
        if len(parts) != 2 or parts[0] not in ("S", "P"):
            raise ScenarioError("%s needs S|P <name>" % cmd)
        return frame(cmd.encode(), parts[0].encode() + cstr(ext_name(parts[1])))
    if cmd == "E":
        try:
            maxrows = int(parts[1]) if len(parts) > 1 else 0
        except ValueError:
            raise ScenarioError("E maxrows must be an integer")
        if len(parts) > 2 or maxrows < 0:
            raise ScenarioError("E needs <portal> [maxrows]")
        return frame(b"E", cstr(ext_name(parts[0])) + struct.pack("!i", maxrows))
    raise ScenarioError("unsupported extended command %s" % cmd)


def run(conn, cmds, out, diag=None, aux_factory=None):
    """命令列を流して比較用の記録を out へ書く。片側のみの命令の記録は diag（None なら捨てる）へ書く。

    `aux_factory` は `Q2` 用の別接続を張る関数（最初の `Q2` で 1 回だけ呼ぶ）。"""
    pending = False
    unread = 0  # 前回の読み取り後に送った、まだ応答を読んでいない拡張命令の数
    errored = False  # 区間が ErrorResponse で止まった（Sync まで後続は読み捨てられる）
    aux = None
    sink = diag if diag is not None else io.StringIO()

    def sync(params=False):
        nonlocal pending, unread, errored
        conn.send(frame(b"S", b""))
        out.write("== SYNC\n")
        for ln in conn.collect_until_ready(False, params=params):
            out.write(ln + "\n")
        pending = False
        unread = 0
        errored = False

    for cmd, args, one_sided in cmds:
        dst = sink if one_sided else out
        if cmd in ("Q", "Q!", "QN", "QP"):
            if pending:
                sync()
            dst.write("-- %s %s\n" % (cmd, args))
            conn.send(frame(b"Q", cstr(args)))
            for ln in conn.collect_until_ready(cmd == "Q!", cmd == "QN", cmd == "QP"):
                dst.write(ln + "\n")
        elif cmd == "Q2":
            if aux is None:
                if aux_factory is None:
                    raise ScenarioError("Q2 needs a second connection")
                aux = aux_factory()
            out.write("-- Q2 %s\n" % args)
            aux.send(frame(b"Q", cstr(args)))
            for ln in aux.collect_until_ready(False):
                out.write("[2] " + ln + "\n")
        elif cmd == "QI":
            if errored:
                # サーバーは Sync まで Q を読み捨てるため、応答を待つと受信タイムアウトになる
                raise ScenarioError("QI after an error in the same Sync cycle")
            out.write("-- QI %s\n" % args)
            conn.send(frame(b"Q", cstr(args)))
            for ln in conn.collect_until_ready(False):
                out.write(ln + "\n")
        elif cmd == "H":
            conn.send(frame(b"H", b""))
            out.write("== FLUSH\n")
            if not errored:
                lines, errored = conn.collect_flushed(unread)
                unread = 0
                for ln in lines:
                    out.write(ln + "\n")
        elif cmd in ("S", "SP"):
            sync(cmd == "SP")
        else:
            out.write("-- %s %s\n" % (cmd, args))
            conn.send(build_ext(cmd, args))
            pending = True
            if not errored:
                unread += 1
    if pending:
        sync()
    conn.send(frame(b"X", b""))
    if aux is not None:
        aux.send(frame(b"X", b""))


def main(argv):
    ap = argparse.ArgumentParser()
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, required=True)
    ap.add_argument("--user", required=True)
    ap.add_argument("--dbname", required=True)
    ap.add_argument("--scenario", required=True)
    ap.add_argument("--target", choices=("pg", "fandhe"), required=True)
    ap.add_argument("--password-env", default="")
    ap.add_argument("--diag", default="", help="片側のみの命令の記録の保存先（任意。比較には使わない）")
    a = ap.parse_args(argv)
    password = os.environ.get(a.password_env, "") if a.password_env else ""
    try:
        with open(a.scenario, encoding="utf-8") as f:
            cmds = parse_scenario(f.read(), a.target)
    except (OSError, ScenarioError) as e:
        print("ERROR: scenario: %s" % e, file=sys.stderr)
        return 2
    try:
        conn = Conn(a.host, a.port, a.user, a.dbname, password)
    except (OSError, ProtocolError) as e:
        print("ERROR: connect: %s" % e, file=sys.stderr)
        return 2
    def aux_factory():
        return Conn(a.host, a.port, a.user, a.dbname, password)

    try:
        if a.diag:
            with open(a.diag, "w", encoding="utf-8") as diag:
                run(conn, cmds, sys.stdout, diag, aux_factory)
        else:
            run(conn, cmds, sys.stdout, None, aux_factory)
    except ScenarioError as e:
        print("ERROR: scenario: %s" % e, file=sys.stderr)
        return 2
    except (OSError, ProtocolError) as e:
        sys.stdout.flush()
        print("ERROR: protocol: %s" % e, file=sys.stderr)
        return 3
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
