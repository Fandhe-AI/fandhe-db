//! TLS 1.3 サーバー側自作実装（TASK-228・WIRE-9・HTTP-10 ポインタ）の入口。
//! PostgreSQL wire（SSLRequest）・NoSQL 表層（HTTPS）いずれのサーバー側実装も外部 TLS
//! クレートへ依存せず自作する。各モジュールの詳細はそれぞれの `//!` を参照する。
//! 接続への組み込みは [`stream`]（pg wire）と `crate::http::tls_transport`（HTTPS 終端）。
//!
//! - 暗号原始操作: [`aes`]（AES-128・暗号化方向のみ）・[`aes_gcm`]（AEAD）・
//!   [`field25519`]（`pub(crate)`。X25519 と Ed25519 で共有）・[`x25519`]・[`sha512`]・
//!   [`ed25519`]・[`hkdf`]（HMAC-SHA-256・HKDF）
//! - 鍵・保護: [`key_schedule`]（RFC 8446 §7.1）・[`record_protection`]（§5.2〜§5.5。
//!   [`record_protection::Sealer`]／[`record_protection::Opener`]）・
//!   [`transcript`]（§4.4.1）・[`finished`]（§4.4.4）
//! - メッセージ・証明書: [`record`]（§5.1）・[`handshake`]（§4）・[`client_hello`]
//!   （拡張の意味解釈・HRR 構築。fail-closed な純粋関数層）・[`alert`]（§6）・
//!   [`certificate_verify`]（§4.4.3）・[`pem`]（RFC 7468）・[`pkcs8`]（RFC 8410 §7。
//!   Ed25519 のみ）・[`der`]（`pub(crate)`）・[`x509`]（最小パース・validity 検査）
//! - 接続: [`server_handshake`]（サーバー側状態機械。alert の実送出・読み取りタイムアウト）・
//!   [`stream`]（`'S'` 応答後の pg wire ストリーム [`stream::TlsStream`]。`WouldBlock`／
//!   `TimedOut` 読み直し契約〔SQL-31・TASK-221〕と両立する push 型の読み取り）・
//!   [`channel_binding`]（RFC 5929 §4。SCRAM-SHA-256-PLUS 用）・[`client_handshake`]
//!   （レプリケーション受信側がプライマリへ接続する経路。ピン留め検証）

pub mod aes;
pub mod aes_gcm;
pub mod alert;
pub mod certificate_verify;
pub mod channel_binding;
pub mod client_handshake;
pub mod client_hello;
pub(crate) mod der;
pub mod ed25519;
pub(crate) mod field25519;
pub mod finished;
pub mod handshake;
pub mod hkdf;
pub mod key_schedule;
pub mod pem;
pub mod pkcs8;
pub mod record;
pub mod record_protection;
pub mod server_handshake;
pub mod sha512;
pub mod stream;
pub mod transcript;
pub mod x25519;
pub mod x509;
