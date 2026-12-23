use super::super::EnvironmentError;
use super::super::remote::{REMOTE_TLS_DEFAULT_OPT_IN, check_remote_tls_gate};
use super::super::rpc::RpcTracker;
use crate::t3::ReadSession;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::time::Duration;
use tungstenite::client::{IntoClientRequest, client};
use tungstenite::http::header::AUTHORIZATION;
use tungstenite::{Message, WebSocket};

pub(super) type Socket = WebSocket<TcpStream>;

pub(super) const RPC_DEADLINE: Duration = Duration::from_secs(10);
pub(super) const SHELL_SUB_KEY: &str = "shell";
pub(super) const SCOPES: [&str; 6] = [
    "orchestration:read",
    "orchestration:operate",
    "source-control:write",
    "providers:manage",
    "settings:write",
    "filesystem:read",
];

#[derive(Deserialize)]
pub(super) struct RuntimeFile {
    pub(super) origin: String,
}

pub(super) enum AuthKind {
    /// Locally issued session revoked automatically on Drop and rotated before TTL expiry.
    ManagedLocal(ReadSession),
    /// Caller-supplied static bearer token (tests or paired remote Environment).
    Provided(String),
}

impl AuthKind {
    pub(super) fn token(&self) -> &str {
        match self {
            Self::ManagedLocal(session) => &session.token,
            Self::Provided(token) => token,
        }
    }

    pub(super) fn is_managed_local(&self) -> bool {
        matches!(self, Self::ManagedLocal(_))
    }

    pub(super) fn clear_token(&mut self) {
        if let Self::Provided(token) = self {
            token.clear();
        }
    }
}

pub(super) fn thread_sub_key(thread_id: &str) -> String {
    format!("thread:{thread_id}")
}

pub(super) fn shell_subscription() -> (&'static str, Value) {
    ("orchestration.subscribeShell", json!({}))
}

pub(super) fn thread_subscription(
    thread_id: &str,
    accept_bounded_snapshot: bool,
) -> (&'static str, Value) {
    (
        "orchestration.subscribeThread",
        json!({"threadId": thread_id, "acceptBoundedSnapshot": accept_bounded_snapshot}),
    )
}

pub(super) fn resubscribe_socket(
    socket: &mut Socket,
    tracker: &mut RpcTracker,
    shell_subscribed: bool,
    tracked_threads: &BTreeSet<String>,
) -> Result<(), EnvironmentError> {
    if shell_subscribed {
        let (tag, payload) = shell_subscription();
        let (_, frame) = tracker.subscribe(SHELL_SUB_KEY, tag, payload);
        write_frame(socket, frame)?;
    }
    for tid in tracked_threads {
        let (tag, payload) = thread_subscription(tid, true);
        let (_, frame) = tracker.subscribe(thread_sub_key(tid), tag, payload);
        write_frame(socket, frame)?;
    }
    Ok(())
}

pub(super) fn validate_destination(
    origin: &str,
    require_loopback: bool,
) -> Result<SocketAddr, EnvironmentError> {
    if let Some((raw_scheme, _)) = origin.split_once("://")
        && !raw_scheme.is_empty()
        && raw_scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        let lower_scheme = raw_scheme.to_ascii_lowercase();
        if !matches!(lower_scheme.as_str(), "http" | "ws") {
            check_remote_tls_gate(&lower_scheme, REMOTE_TLS_DEFAULT_OPT_IN)?;
            return Err(EnvironmentError::Unsupported(format!(
                "TLS transport (`{lower_scheme}://`) is not wired into the WebSocket dialer; refusing plaintext downgrade."
            )));
        }
    }
    let parsed: tungstenite::http::Uri = origin.parse().map_err(transport)?;
    let scheme = parsed.scheme_str().unwrap_or_default().to_ascii_lowercase();
    let host = parsed
        .host()
        .ok_or_else(|| EnvironmentError::Unavailable("T3 origin has no host.".into()))?;
    let host_unbracketed = host.trim_matches(['[', ']']);
    let ip_opt: Option<IpAddr> = if host_unbracketed.eq_ignore_ascii_case("localhost") {
        Some("127.0.0.1".parse().unwrap())
    } else {
        host_unbracketed.parse().ok()
    };
    let is_loopback = ip_opt.is_some_and(|ip| ip.is_loopback());

    if require_loopback && !is_loopback {
        return Err(EnvironmentError::Auth(
            "Local T3 credentials may only be sent to a loopback origin.".into(),
        ));
    }
    if !is_loopback && matches!(scheme.as_str(), "http" | "ws") {
        return Err(EnvironmentError::Auth(
            "Refusing to send remote bearer credentials over plaintext http/ws; use https:// or wss:// (TLS is unavailable until a TLS backend is approved and compiled in).".into(),
        ));
    }
    if !matches!(scheme.as_str(), "http" | "ws") {
        check_remote_tls_gate(&scheme, REMOTE_TLS_DEFAULT_OPT_IN)?;
        return Err(EnvironmentError::Unsupported(format!(
            "TLS transport (`{scheme}://`) is not wired into the WebSocket dialer; refusing plaintext downgrade."
        )));
    }
    let ip = ip_opt.ok_or_else(|| {
        EnvironmentError::Unavailable(
            "Local WebSocket origin must resolve to a loopback IP.".into(),
        )
    })?;
    Ok(SocketAddr::new(ip, parsed.port_u16().unwrap_or(80)))
}

pub(super) fn connect(
    origin: &str,
    token: &str,
    require_loopback: bool,
) -> Result<Socket, EnvironmentError> {
    connect_with_timeout(origin, token, require_loopback, Duration::from_secs(5))
}

pub(super) fn connect_with_timeout(
    origin: &str,
    token: &str,
    require_loopback: bool,
    connect_timeout: Duration,
) -> Result<Socket, EnvironmentError> {
    let address = validate_destination(origin, require_loopback)?;
    let tcp = TcpStream::connect_timeout(&address, connect_timeout).map_err(unavailable)?;
    tcp.set_read_timeout(Some(connect_timeout.min(Duration::from_millis(250))))
        .map_err(transport)?;
    tcp.set_write_timeout(Some(connect_timeout))
        .map_err(transport)?;
    let mut request = format!("ws://{address}/ws?orchestrationProtocol=2")
        .into_client_request()
        .map_err(transport)?;
    request.headers_mut().insert(
        AUTHORIZATION,
        format!("Bearer {token}")
            .parse()
            .map_err(|_| EnvironmentError::Auth("Invalid bearer authorization header.".into()))?,
    );
    let (socket, _) = client(request, tcp).map_err(|err| {
        if let tungstenite::HandshakeError::Failure(tungstenite::Error::Http(ref resp)) = err
            && matches!(resp.status().as_u16(), 401 | 403)
        {
            return EnvironmentError::Auth(format!(
                "WebSocket handshake rejected with HTTP {}.",
                resp.status().as_u16()
            ));
        }
        transport(err)
    })?;
    Ok(socket)
}

pub(super) fn write_frame(socket: &mut Socket, value: Value) -> Result<(), EnvironmentError> {
    socket
        .send(Message::Text(value.to_string().into()))
        .map_err(transport)
}

pub(super) fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

pub(super) fn unavailable(e: impl std::fmt::Display) -> EnvironmentError {
    EnvironmentError::Unavailable(e.to_string())
}

pub(super) fn transport(e: impl std::fmt::Display) -> EnvironmentError {
    EnvironmentError::Transport(e.to_string())
}
