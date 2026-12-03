use crate::t3::{ReadSession, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tungstenite::client::{IntoClientRequest, client};
use tungstenite::error::ProtocolError;
use tungstenite::http::{Uri, header::AUTHORIZATION};
use tungstenite::{Error, Message, WebSocket};

pub struct LiveConnection {
    endpoint: Uri,
    auth: ReadSession,
    auth_created: Instant,
    first_socket: Option<WebSocket<TcpStream>>,
}

#[derive(Deserialize)]
struct Runtime {
    origin: String,
}

impl LiveConnection {
    pub fn open() -> Result<Self> {
        let base_dir = std::env::var_os("T3CODE_HOME")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|path| path.join(".t3")))
            .ok_or("Could not locate T3 Code's data directory.")?;
        let runtime: Runtime = serde_json::from_slice(&std::fs::read(
            base_dir.join("userdata/server-runtime.json"),
        )?)?;
        let endpoint: Uri = runtime.origin.parse()?;
        loopback_address(&endpoint)?;
        let auth = ReadSession::issue()?;
        let socket = connect(&endpoint, &auth)?;
        Ok(Self {
            endpoint,
            auth,
            auth_created: Instant::now(),
            first_socket: Some(socket),
        })
    }

    pub fn wait(&mut self, thread_id: &str, run_id: &str) -> Result<String> {
        let mut output = io::stdout().lock();
        self.follow(
            thread_id,
            run_id,
            &AtomicBool::new(false),
            |status| Ok(status == "waiting"),
            |text, _| {
                output.write_all(text.as_bytes())?;
                output.flush()
            },
        )?
        .ok_or_else(|| "Live replies stopped.".into())
    }

    pub fn follow(
        &mut self,
        thread_id: &str,
        run_id: &str,
        cancelled: &AtomicBool,
        mut pause: impl FnMut(&str) -> Result<bool>,
        output: impl FnMut(&str, bool) -> io::Result<()>,
    ) -> Result<Option<String>> {
        let mut turn = Reply::new(run_id, output);
        let mut socket = match self.first_socket.take() {
            Some(socket) => socket,
            None => self.connect()?,
        };
        let result =
            read_turn(&mut socket, thread_id, &mut turn, cancelled, &mut pause).or_else(|error| {
                if !error.downcast_ref::<Error>().is_some_and(|error| {
                    matches!(
                        error,
                        Error::Io(_)
                            | Error::ConnectionClosed
                            | Error::AlreadyClosed
                            | Error::Protocol(ProtocolError::ResetWithoutClosingHandshake)
                    )
                }) {
                    return Err(error);
                }
                // The fresh snapshot includes anything sent while the socket was down.
                // Reply retains the printed prefixes and suppresses replayed text.
                if cancelled.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                let mut socket = self.connect()?;
                read_turn(&mut socket, thread_id, &mut turn, cancelled, &mut pause)
            });
        turn.finish()?;
        if result
            .as_ref()
            .is_ok_and(|status| matches!(status.as_deref(), Some(status) if status != "completed" && status != "waiting"))
            && let Some(error) = &turn.failure
        {
            (turn.output)(&format!("\nerror\n{}\n", crate::terminal_text(error)), true)?;
        }
        result
    }

    fn connect(&mut self) -> Result<WebSocket<TcpStream>> {
        if self.auth_created.elapsed() >= Duration::from_secs(55 * 60) {
            self.auth = ReadSession::issue()?;
            self.auth_created = Instant::now();
        }
        connect(&self.endpoint, &self.auth)
    }
}

fn loopback_address(origin: &Uri) -> Result<SocketAddr> {
    let ip: IpAddr = match origin.host() {
        Some("localhost") => "127.0.0.1".parse()?,
        Some(host) => host.trim_matches(['[', ']']).parse()?,
        None => return Err("T3 Code runtime has no host.".into()),
    };
    if origin.scheme_str() != Some("http")
        || origin
            .path_and_query()
            .is_some_and(|path| path.as_str() != "/")
        || !ip.is_loopback()
    {
        return Err("Live replies require a local T3 Code server.".into());
    }
    Ok(SocketAddr::new(ip, origin.port_u16().unwrap_or(80)))
}

fn connect(origin: &Uri, auth: &ReadSession) -> Result<WebSocket<TcpStream>> {
    let address = loopback_address(origin)?;
    let timeout = Duration::from_secs(5);
    let tcp = TcpStream::connect_timeout(&address, timeout)?;
    tcp.set_read_timeout(Some(timeout))?;
    tcp.set_write_timeout(Some(timeout))?;
    let url = format!("ws://{address}/ws?orchestrationProtocol=2");
    let mut request = url.into_client_request()?;
    request.headers_mut().insert(
        AUTHORIZATION,
        format!("Bearer {}", auth.token)
            .parse()
            .map_err(|_| "T3 Code returned an invalid bearer token.")?,
    );
    let (socket, _) =
        client(request, tcp).map_err(|_| "T3 Code rejected the live WebSocket connection.")?;
    socket
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(250)))?;
    Ok(socket)
}

fn read_turn(
    socket: &mut WebSocket<TcpStream>,
    thread_id: &str,
    turn: &mut Reply<'_, impl FnMut(&str, bool) -> io::Result<()>>,
    cancelled: &AtomicBool,
    pause: &mut impl FnMut(&str) -> Result<bool>,
) -> Result<Option<String>> {
    send(
        socket,
        json!({
            "_tag": "Request",
            "id": "1",
            "tag": "orchestration.subscribeThread",
            "payload": { "threadId": thread_id, "acceptBoundedSnapshot": true },
            "headers": [],
        }),
    )?;

    let mut last_frame = Instant::now();
    let mut ping_outstanding = false;
    while !cancelled.load(Ordering::Relaxed) {
        let frame = match socket.read() {
            Ok(Message::Close(_)) => return Err(Error::ConnectionClosed.into()),
            Ok(frame) => {
                last_frame = Instant::now();
                ping_outstanding = false;
                frame
            }
            Err(Error::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                if last_frame.elapsed() >= Duration::from_secs(30) {
                    return Err(Error::Io(error).into());
                }
                if !ping_outstanding && last_frame.elapsed() >= Duration::from_secs(15) {
                    socket.send(Message::Ping("penguins".into()))?;
                    ping_outstanding = true;
                }
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let Message::Text(text) = frame else { continue };
        let decoded: Value = serde_json::from_str(&text)?;
        let frames = decoded
            .as_array()
            .map_or(std::slice::from_ref(&decoded), Vec::as_slice);
        let mut status = None;
        for frame in frames {
            if frame["requestId"] != "1" {
                continue;
            }
            match frame["_tag"].as_str() {
                Some("Chunk") => {
                    send(socket, json!({"_tag":"Ack", "requestId":"1"}))?;
                    let items = frame["values"]
                        .as_array()
                        .ok_or("Invalid T3 Code stream chunk.")?;
                    for item in items {
                        status = turn.update(item)?.or(status);
                    }
                }
                Some("Exit") => return Err("T3 Code ended the live subscription.".into()),
                _ => {}
            }
        }
        if let Some(status) = status
            && (pause(&status)?
                || matches!(
                    status.as_str(),
                    "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
                ))
        {
            return Ok(Some(status));
        }
    }
    Ok(None)
}

fn send(socket: &mut WebSocket<TcpStream>, value: Value) -> Result<()> {
    Ok(socket.send(Message::Text(value.to_string().into()))?)
}

struct Reply<'a, W> {
    run_id: &'a str,
    output: W,
    printed: HashMap<String, String>,
    open_message: Option<String>,
    failure: Option<String>,
}

impl<'a, W: FnMut(&str, bool) -> io::Result<()>> Reply<'a, W> {
    fn new(run_id: &'a str, output: W) -> Self {
        Self {
            run_id,
            output,
            printed: HashMap::new(),
            open_message: None,
            failure: None,
        }
    }

    fn update(&mut self, item: &Value) -> Result<Option<String>> {
        let run = match item["kind"].as_str() {
            Some("snapshot") => {
                let projection = &item["projection"];
                if let Some(messages) = projection["messages"].as_array() {
                    for message in messages {
                        self.message(message)?;
                    }
                }
                if let Some(items) = projection["turnItems"].as_array() {
                    for item in items {
                        self.record_failure(item);
                    }
                }
                projection["runs"]
                    .as_array()
                    .and_then(|runs| runs.iter().find(|run| run["id"] == self.run_id))
            }
            Some("event") => {
                let event = &item["event"];
                let payload = &event["payload"];
                match event["type"].as_str() {
                    Some("message.updated") => {
                        self.message(payload)?;
                        None
                    }
                    Some("turn-item.updated") => {
                        self.record_failure(payload);
                        None
                    }
                    Some("run.created" | "run.updated") if payload["id"] == self.run_id => {
                        Some(payload)
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        Ok(run
            .and_then(|run| run["status"].as_str())
            .map(str::to_owned))
    }

    fn record_failure(&mut self, item: &Value) {
        if item["type"] == "error"
            && item["runId"] == self.run_id
            && let Some(message) = item["failure"]["message"].as_str()
        {
            self.failure = Some(message.to_owned());
        }
    }

    fn message(&mut self, message: &Value) -> io::Result<()> {
        if message["role"] != "assistant" || message["runId"] != self.run_id {
            return Ok(());
        }
        let (Some(id), Some(text)) = (message["id"].as_str(), message["text"].as_str()) else {
            return Ok(());
        };
        let text = crate::terminal_text(text);
        let previous = self.printed.entry(id.to_owned()).or_default();
        let tail = text.strip_prefix(previous.as_str());
        let fresh_line = self.open_message.as_deref() != Some(id) || tail.is_none();
        let addition = tail.unwrap_or(&text);
        if !addition.is_empty() {
            if fresh_line {
                (self.output)("\n\nassistant\n", false)?;
                self.open_message = Some(id.to_owned());
            }
            (self.output)(addition, false)?;
        }
        if message["streaming"] == false && self.open_message.as_deref() == Some(id) {
            (self.output)("", true)?;
        }
        *previous = text;
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        if self.open_message.is_some() {
            (self.output)("\n\n", true)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_reply_appends_changes_and_ignores_replayed_text() {
        let mut output = Vec::new();
        let mut reply = Reply::new("current", |text: &str, _| {
            output.extend_from_slice(text.as_bytes());
            Ok(())
        });
        let message = |run: &str, text: &str| json!({"id":"msg", "role":"assistant", "runId":run, "text":text});
        let event = |payload| json!({"kind":"event", "event":{"type":"message.updated", "payload":payload}});
        reply.update(&event(message("old", "Other reply"))).unwrap();
        reply.update(&event(message("current", "Hello"))).unwrap();
        let status = reply
            .update(&json!({
                "kind": "snapshot",
                "projection": {
                    "messages": [message("current", "Hello")],
                    "runs": [{"id":"current", "status":"running"}],
                }
            }))
            .unwrap();
        assert_eq!(status.as_deref(), Some("running"));
        reply
            .update(&event(message("current", "Hello again\u{001b}")))
            .unwrap();
        reply.finish().unwrap();
        assert_eq!(output, b"\n\nassistant\nHello again\n\n");
    }
}
