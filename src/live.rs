use crate::models::{self, ContextTracker, ContextUsage, ModelChoice};
use crate::requests::{Request, RequestSnapshot, Requests, Response};
use crate::skills::{Skill, merge_skills};
use crate::t3::{Project, ReadSession, Result};
use crate::{one_line, terminal_text};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivityItem {
    pub id: String,
    pub run_id: String,
    pub ordinal: i64,
    pub status: String,
    pub kind: ActivityKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActivityKind {
    Command {
        command: String,
        exit_code: Option<i64>,
    },
    FileChange {
        verb: String,
        paths: Vec<String>,
    },
    Reasoning {
        text: String,
    },
    WebSearch {
        query: String,
    },
    Tool {
        name: String,
    },
    Subagent {
        title: String,
        progress: Option<String>,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum LiveEvent {
    AssistantText {
        text: String,
        fresh: bool,
        finished: bool,
    },
    Activity {
        item: ActivityItem,
        is_active_run: bool,
    },
    Failure(String),
    ContextUsage(Option<ContextUsage>),
    SelectedModel(String),
}

#[derive(Debug)]
pub(crate) enum DispatchError {
    BeforeSend(Box<dyn std::error::Error>),
    Rejected(String),
    Unconfirmed(Box<dyn std::error::Error>),
}

impl fmt::Display for DispatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BeforeSend(error) => error.fmt(formatter),
            Self::Rejected(message) => formatter.write_str(message),
            Self::Unconfirmed(error) => write!(
                formatter,
                "T3 Code did not confirm the command. Check the thread before trying again. {error}"
            ),
        }
    }
}

impl std::error::Error for DispatchError {}

impl LiveConnection {
    pub fn open() -> Result<Self> {
        let endpoint = local_endpoint()?;
        let auth = ReadSession::issue()?;
        let socket = connect(&endpoint, &auth)?;
        Ok(Self {
            endpoint,
            auth,
            auth_created: Instant::now(),
            first_socket: Some(socket),
        })
    }

    pub fn respond(
        thread_id: &str,
        request_id: &str,
        response: Response,
    ) -> std::result::Result<(), DispatchError> {
        let mut command = json!({
            "type": "runtime-request.respond",
            "threadId": thread_id,
            "requestId": request_id,
        });
        match response {
            Response::Decision(decision) => command["decision"] = json!(decision),
            Response::Answers(answers) => command["answers"] = Value::Object(answers),
        }
        Self::dispatch(command)
    }

    pub fn stop(thread_id: &str, run_id: &str) -> Result<()> {
        Self::dispatch(json!({
            "type": "run.interrupt",
            "threadId": thread_id,
            "runId": run_id,
            "holdQueue": true,
        }))?;
        Ok(())
    }

    pub fn set_model(thread_id: &str, model: &ModelChoice) -> Result<()> {
        Self::dispatch(json!({
            "type": "thread.model-selection.set",
            "threadId": thread_id,
            "modelSelection": { "instanceId": model.instance_id, "model": model.slug },
        }))?;
        Ok(())
    }

    pub fn models() -> Result<Vec<ModelChoice>> {
        Ok(models::catalog(&Self::server_config()?))
    }

    pub fn thread_usage(thread_id: &str) -> Result<Option<ContextUsage>> {
        let snapshot = Self::thread_snapshot(thread_id, true)?;
        Ok(ContextTracker::default().observe(&snapshot).flatten())
    }

    fn dispatch(mut command: Value) -> std::result::Result<(), DispatchError> {
        command["commandId"] = json!(crate::t3::command_id().map_err(DispatchError::BeforeSend)?);
        let endpoint = local_endpoint().map_err(DispatchError::BeforeSend)?;
        let auth = ReadSession::issue_for("orchestration:operate", "5m")
            .map_err(DispatchError::BeforeSend)?;
        let mut socket = connect(&endpoint, &auth).map_err(DispatchError::BeforeSend)?;
        send(
            &mut socket,
            json!({
                "_tag": "Request",
                "id": "1",
                "tag": "orchestration.dispatchCommand",
                "payload": command,
                "headers": [],
            }),
        )
        .map_err(DispatchError::Unconfirmed)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let message = match socket.read() {
                Err(Error::Io(error)) if is_timeout(&error) => continue,
                result => result.map_err(|error| DispatchError::Unconfirmed(error.into()))?,
            };
            let Message::Text(text) = message else {
                continue;
            };
            let decoded: Value = serde_json::from_str(&text)
                .map_err(|error| DispatchError::Unconfirmed(error.into()))?;
            for frame in frames(&decoded) {
                if frame["requestId"] != "1" || frame["_tag"] != "Exit" {
                    continue;
                }
                return dispatch_confirmation(&frame["exit"]);
            }
        }
        Err(DispatchError::Unconfirmed("Confirmation timed out.".into()))
    }

    pub fn pending_requests(thread_id: &str) -> Result<RequestSnapshot> {
        Requests::snapshot(&Self::thread_snapshot(thread_id, false)?)
    }

    pub fn thread_activity(thread_id: &str) -> Result<Vec<ActivityItem>> {
        let snapshot = Self::thread_snapshot(thread_id, true)?;
        let mut items: Vec<ActivityItem> = snapshot["projection"]["turnItems"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(parse_activity_item)
            .collect();
        items.sort_by_key(|item| item.ordinal);
        Ok(items)
    }

    fn thread_snapshot(thread_id: &str, accept_bounded_snapshot: bool) -> Result<Value> {
        let mut connection = Self::open()?;
        let socket = connection.first_socket.as_mut().unwrap();
        subscribe(socket, thread_id, accept_bounded_snapshot)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let message = match socket.read() {
                Err(Error::Io(error)) if is_timeout(&error) => continue,
                result => result?,
            };
            let Message::Text(text) = message else {
                continue;
            };
            let decoded: Value = serde_json::from_str(&text)?;
            for frame in frames(&decoded) {
                if frame["requestId"] != "1" {
                    continue;
                }
                if frame["_tag"] == "Exit" {
                    return Err("T3 Code ended the thread snapshot lookup.".into());
                }
                if let Some(items) = frame["values"].as_array() {
                    send(socket, json!({"_tag":"Ack", "requestId":"1"}))?;
                    if let Some(snapshot) = items.iter().find(|item| item["kind"] == "snapshot") {
                        return Ok(snapshot.clone());
                    }
                }
            }
        }
        Err("Timed out reading thread snapshot from T3 Code.".into())
    }

    pub fn list_projects() -> Result<Vec<Project>> {
        let mut connection = Self::open()?;
        let socket = connection.first_socket.as_mut().unwrap();
        send(
            socket,
            json!({
                "_tag": "Request",
                "id": "1",
                "tag": "orchestration.subscribeShell",
                "payload": {},
                "headers": [],
            }),
        )?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let message = match socket.read() {
                Err(Error::Io(error)) if is_timeout(&error) => continue,
                result => result?,
            };
            let Message::Text(text) = message else {
                continue;
            };
            let decoded: Value = serde_json::from_str(&text)?;
            for frame in frames(&decoded) {
                if frame["requestId"] != "1" {
                    continue;
                }
                if frame["_tag"] == "Exit" {
                    return Err("T3 Code ended the project lookup.".into());
                }
                if let Some(items) = frame["values"].as_array() {
                    send(socket, json!({"_tag":"Ack", "requestId":"1"}))?;
                    let mut by_id: BTreeMap<String, Project> = BTreeMap::new();
                    for item in items.iter().filter(|item| item["kind"] == "snapshot") {
                        let projects_val = &item["snapshot"]["projects"];
                        if let Ok(projects) =
                            serde_json::from_value::<Vec<Project>>(projects_val.clone())
                        {
                            for project in projects {
                                if project.archived_at.is_none() {
                                    by_id.insert(project.id.clone(), project);
                                }
                            }
                        }
                    }
                    if !by_id.is_empty()
                        || items.iter().any(|item| {
                            item["kind"] == "snapshot" && item["snapshot"]["projects"].is_array()
                        })
                    {
                        let mut projects: Vec<Project> = by_id.into_values().collect();
                        projects.sort_by(|a, b| a.title.cmp(&b.title));
                        return Ok(projects);
                    }
                }
            }
        }
        Err("Timed out listing T3 Code projects.".into())
    }

    pub fn list_skills(
        project_root: &str,
        provider_instance_id: Option<&str>,
    ) -> Result<Vec<Skill>> {
        Ok(extract_server_skills(
            &Self::server_config()?,
            project_root,
            provider_instance_id,
        ))
    }

    fn server_config() -> Result<Value> {
        let mut connection = Self::open()?;
        let socket = connection.first_socket.as_mut().unwrap();
        send(
            socket,
            json!({
                "_tag": "Request",
                "id": "1",
                "tag": "server.getConfig",
                "payload": {},
                "headers": [],
            }),
        )?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let message = match socket.read() {
                Err(Error::Io(error)) if is_timeout(&error) => continue,
                result => result?,
            };
            let Message::Text(text) = message else {
                continue;
            };
            let decoded: Value = serde_json::from_str(&text)?;
            for frame in frames(&decoded) {
                if frame["requestId"] != "1" || frame["_tag"] != "Exit" {
                    continue;
                }
                if frame["exit"]["_tag"] == "Success" {
                    return Ok(frame["exit"]["value"].clone());
                }
                return Err("T3 Code rejected server.getConfig.".into());
            }
        }
        Err("Timed out reading T3 Code server configuration.".into())
    }
}

fn dispatch_confirmation(exit: &Value) -> std::result::Result<(), DispatchError> {
    if exit["_tag"] == "Success" {
        return Ok(());
    }
    if exit["_tag"] == "Failure"
        && let Some(cause) = exit["cause"].as_array()
        && !cause.is_empty()
        && cause.iter().all(|item| item["_tag"] == "Fail")
    {
        let message = cause
            .iter()
            .find_map(|item| item["error"]["message"].as_str())
            .unwrap_or("T3 Code rejected the command.");
        return Err(DispatchError::Rejected(message.to_owned()));
    }
    Err(DispatchError::Unconfirmed(
        "T3 Code returned no definitive command result.".into(),
    ))
}

pub fn extract_server_skills(
    config: &Value,
    project_root: &str,
    provider_instance_id: Option<&str>,
) -> Vec<Skill> {
    let Some(providers) = config["providers"].as_array() else {
        return Vec::new();
    };
    let mut collected = Vec::new();
    if let Some(target_id) = provider_instance_id
        && let Some(provider) = providers.iter().find(|p| {
            p["instanceId"].as_str() == Some(target_id) || p["provider"].as_str() == Some(target_id)
        })
    {
        collect_provider_skills(provider, project_root, &mut collected);
    }
    if collected.is_empty() {
        for provider in providers {
            collect_provider_skills(provider, project_root, &mut collected);
        }
    }
    merge_skills(collected)
}

fn collect_provider_skills(provider: &Value, project_root: &str, out: &mut Vec<Skill>) {
    if let Some(snapshots) = provider["workspaceSnapshots"].as_array() {
        for snap in snapshots {
            if snap["cwd"].as_str() == Some(project_root)
                && let Some(skills) = snap["skills"].as_array()
            {
                for item in skills {
                    if let Some(skill) = parse_server_skill(item, "repo") {
                        out.push(skill);
                    }
                }
            }
        }
    }
    if let Some(skills) = provider["skills"].as_array() {
        for item in skills {
            if let Some(skill) = parse_server_skill(item, "user") {
                out.push(skill);
            }
        }
    }
}

fn parse_server_skill(value: &Value, default_scope: &str) -> Option<Skill> {
    if value["enabled"].as_bool() == Some(false) || value["userInvocable"].as_bool() == Some(false)
    {
        return None;
    }
    let name = value["name"]
        .as_str()
        .map(one_line)
        .filter(|s| !s.is_empty())?;
    let description = value["shortDescription"]
        .as_str()
        .or_else(|| value["description"].as_str())
        .map(one_line)
        .unwrap_or_default();
    let scope = value["scope"]
        .as_str()
        .map(one_line)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_scope.to_owned());
    let path = value["path"].as_str().unwrap_or("").to_owned();
    Some(Skill {
        name,
        description,
        scope,
        path,
    })
}

fn local_endpoint() -> Result<Uri> {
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
    Ok(endpoint)
}

impl LiveConnection {
    pub fn wait(&mut self, thread_id: &str, run_id: &str) -> Result<String> {
        let mut output = io::stdout().lock();
        let mut wrote_text = false;
        let status = self
            .follow(
                thread_id,
                run_id,
                &AtomicBool::new(false),
                |status| Ok(status == "waiting"),
                |event| {
                    match event {
                        LiveEvent::AssistantText {
                            text,
                            fresh,
                            finished,
                        } => {
                            if fresh && wrote_text {
                                output.write_all(b"\n")?;
                            }
                            if !text.is_empty() {
                                output.write_all(text.as_bytes())?;
                                wrote_text = true;
                            }
                            if finished && wrote_text {
                                output.write_all(b"\n")?;
                            }
                            output.flush()?;
                        }
                        LiveEvent::Failure(message) => {
                            writeln!(output, "\nerror\n{}", terminal_text(&message))?;
                            output.flush()?;
                        }
                        LiveEvent::Activity { .. }
                        | LiveEvent::ContextUsage(_)
                        | LiveEvent::SelectedModel(_) => {}
                    }
                    Ok(())
                },
                |_| Ok(()),
            )?
            .ok_or("Live replies stopped.")?;
        Ok(status)
    }

    pub fn follow(
        &mut self,
        thread_id: &str,
        run_id: &str,
        cancelled: &AtomicBool,
        mut pause: impl FnMut(&str) -> Result<bool>,
        mut output: impl FnMut(LiveEvent) -> io::Result<()>,
        mut requests: impl FnMut(Vec<Request>) -> io::Result<()>,
    ) -> Result<Option<String>> {
        let mut turn = Reply::new(run_id, &mut output);
        let mut socket = match self.first_socket.take() {
            Some(socket) => socket,
            None => self.connect()?,
        };
        let result = read_turn(
            &mut socket,
            thread_id,
            &mut turn,
            cancelled,
            &mut pause,
            &mut requests,
        )
        .or_else(|error| {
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
            read_turn(
                &mut socket,
                thread_id,
                &mut turn,
                cancelled,
                &mut pause,
                &mut requests,
            )
        });
        turn.finish()?;
        let failure = turn.failure;
        if result
            .as_ref()
            .is_ok_and(|status| matches!(status.as_deref(), Some(status) if status != "completed" && status != "waiting"))
            && let Some(error) = failure
        {
            output(LiveEvent::Failure(error))?;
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

fn read_turn<W: FnMut(LiveEvent) -> io::Result<()>>(
    socket: &mut WebSocket<TcpStream>,
    thread_id: &str,
    turn: &mut Reply<'_, W>,
    cancelled: &AtomicBool,
    pause: &mut impl FnMut(&str) -> Result<bool>,
    requests: &mut impl FnMut(Vec<Request>) -> io::Result<()>,
) -> Result<Option<String>> {
    subscribe(socket, thread_id, true)?;

    let mut last_frame = Instant::now();
    let mut ping_outstanding = false;
    let mut pending = Requests::default();
    while !cancelled.load(Ordering::Relaxed) {
        let frame = match socket.read() {
            Ok(Message::Close(_)) => return Err(Error::ConnectionClosed.into()),
            Ok(frame) => {
                last_frame = Instant::now();
                ping_outstanding = false;
                frame
            }
            Err(Error::Io(error)) if is_timeout(&error) => {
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
        let mut status = None;
        for frame in frames(&decoded) {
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
                        if let Some(current) = pending.update(item) {
                            requests(current)?;
                        }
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

fn subscribe(
    socket: &mut WebSocket<TcpStream>,
    thread_id: &str,
    accept_bounded_snapshot: bool,
) -> Result<()> {
    send(
        socket,
        json!({
            "_tag": "Request",
            "id": "1",
            "tag": "orchestration.subscribeThread",
            "payload": { "threadId": thread_id, "acceptBoundedSnapshot": accept_bounded_snapshot },
            "headers": [],
        }),
    )
}

fn frames(decoded: &Value) -> &[Value] {
    decoded
        .as_array()
        .map_or(std::slice::from_ref(decoded), Vec::as_slice)
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    )
}

fn send(socket: &mut WebSocket<TcpStream>, value: Value) -> Result<()> {
    Ok(socket.send(Message::Text(value.to_string().into()))?)
}

pub fn parse_activity_item(item: &Value) -> Option<ActivityItem> {
    let kind_str = item["type"].as_str()?;
    let id = item["id"].as_str().unwrap_or("").to_owned();
    let run_id = item["runId"].as_str().unwrap_or("").to_owned();
    let ordinal = item["ordinal"].as_i64().unwrap_or(0);
    let status = item["status"].as_str().unwrap_or("completed").to_owned();

    let kind = match kind_str {
        "command_execution" => {
            if id.contains("workspace-preparation") {
                return None;
            }
            let raw = item["input"].as_str()?;
            let command = clean_shell_command(raw);
            if command.is_empty() {
                return None;
            }
            ActivityKind::Command {
                command,
                exit_code: item["exitCode"].as_i64(),
            }
        }
        "file_change" => {
            let changes = item["changes"].as_array();
            let op = changes
                .and_then(|arr| arr.first())
                .and_then(|c| c["operation"].as_str())
                .unwrap_or("update");
            let verb = match op {
                "create" | "add" => "Created",
                "delete" | "remove" => "Deleted",
                _ => "Edited",
            }
            .to_owned();
            let mut paths: Vec<String> = changes
                .into_iter()
                .flatten()
                .filter_map(|c| c["path"].as_str().map(terminal_text))
                .filter(|p| !p.is_empty())
                .collect();
            if paths.is_empty()
                && let Some(file_name) = item["fileName"].as_str()
                && !file_name.is_empty()
            {
                paths.push(terminal_text(file_name));
            }
            if paths.is_empty() {
                return None;
            }
            ActivityKind::FileChange { verb, paths }
        }
        "reasoning" => {
            let text = item["text"].as_str().map(one_line).unwrap_or_default();
            let text = text.trim_matches('*').trim().to_owned();
            if text.is_empty() {
                return None;
            }
            ActivityKind::Reasoning { text }
        }
        "web_search" => {
            let query = item["patterns"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(|v| v.as_str())
                .map(one_line)
                .unwrap_or_else(|| "web".to_owned());
            ActivityKind::WebSearch { query }
        }
        "dynamic_tool" => {
            let name = item["toolName"].as_str().map(one_line)?;
            ActivityKind::Tool { name }
        }
        "subagent" => {
            let title = item["title"]
                .as_str()
                .map(one_line)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "subagent".to_owned());
            let progress = item["progress"]
                .as_str()
                .map(one_line)
                .filter(|s| !s.is_empty());
            ActivityKind::Subagent { title, progress }
        }
        "error" => {
            let message = item["failure"]["message"]
                .as_str()
                .map(terminal_text)
                .filter(|s| !s.is_empty())?;
            ActivityKind::Error { message }
        }
        _ => return None,
    };

    Some(ActivityItem {
        id,
        run_id,
        ordinal,
        status,
        kind,
    })
}

fn clean_shell_command(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("/bin/zsh -lc ")
        .or_else(|| trimmed.strip_prefix("/bin/bash -lc "))
        .or_else(|| trimmed.strip_prefix("/bin/sh -c "))
        .unwrap_or(trimmed)
        .trim();
    let unquoted =
        if (stripped.starts_with('\'') && stripped.ends_with('\'') && stripped.len() >= 2)
            || (stripped.starts_with('"') && stripped.ends_with('"') && stripped.len() >= 2)
        {
            &stripped[1..stripped.len() - 1]
        } else {
            stripped
        };
    one_line(unquoted)
}

struct Reply<'a, W> {
    run_id: &'a str,
    output: W,
    printed: HashMap<String, String>,
    open_message: Option<String>,
    failure: Option<String>,
    context: ContextTracker,
}

impl<'a, W: FnMut(LiveEvent) -> io::Result<()>> Reply<'a, W> {
    fn new(run_id: &'a str, output: W) -> Self {
        Self {
            run_id,
            output,
            printed: HashMap::new(),
            open_message: None,
            failure: None,
            context: ContextTracker::default(),
        }
    }

    fn update(&mut self, item: &Value) -> Result<Option<String>> {
        if let Some(usage) = self.context.observe(item) {
            (self.output)(LiveEvent::ContextUsage(usage))?;
        }
        let run = match item["kind"].as_str() {
            Some("snapshot") => {
                let projection = &item["projection"];
                self.record_selection(&projection["thread"])?;
                if let Some(messages) = projection["messages"].as_array() {
                    for message in messages {
                        self.message(message)?;
                    }
                }
                if let Some(items) = projection["turnItems"].as_array() {
                    for item in items {
                        self.record_turn_item(item)?;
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
                    Some("thread.model-selection-updated" | "thread.provider-switched") => {
                        self.record_selection(payload)?;
                        None
                    }
                    Some("message.updated") => {
                        self.message(payload)?;
                        None
                    }
                    Some("turn-item.updated") => {
                        self.record_turn_item(payload)?;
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

    fn record_selection(&mut self, thread: &Value) -> io::Result<()> {
        if let Some(model) = thread["modelSelection"]["model"].as_str() {
            (self.output)(LiveEvent::SelectedModel(crate::one_line(model)))?;
        }
        Ok(())
    }

    fn record_turn_item(&mut self, item: &Value) -> io::Result<()> {
        if item["type"] == "error"
            && item["runId"] == self.run_id
            && let Some(message) = item["failure"]["message"].as_str()
        {
            self.failure = Some(message.to_owned());
        }
        if let Some(activity) = parse_activity_item(item) {
            let is_active_run = activity.run_id == self.run_id;
            (self.output)(LiveEvent::Activity {
                item: activity,
                is_active_run,
            })?;
        }
        Ok(())
    }

    fn message(&mut self, message: &Value) -> io::Result<()> {
        if message["role"] != "assistant" || message["runId"] != self.run_id {
            return Ok(());
        }
        let (Some(id), Some(text)) = (message["id"].as_str(), message["text"].as_str()) else {
            return Ok(());
        };
        let text = terminal_text(text);
        let previous = self.printed.entry(id.to_owned()).or_default();
        let tail = text.strip_prefix(previous.as_str());
        let fresh = self.open_message.as_deref() != Some(id) || tail.is_none();
        let addition = tail.unwrap_or(&text);
        let finished = message["streaming"] == false;
        if !addition.is_empty() {
            self.open_message = Some(id.to_owned());
            (self.output)(LiveEvent::AssistantText {
                text: addition.to_owned(),
                fresh,
                finished,
            })?;
        } else if finished && self.open_message.as_deref() == Some(id) {
            (self.output)(LiveEvent::AssistantText {
                text: String::new(),
                fresh: false,
                finished: true,
            })?;
        }
        *previous = text;
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        if self.open_message.take().is_some() {
            (self.output)(LiveEvent::AssistantText {
                text: String::new(),
                fresh: false,
                finished: true,
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_dispatch_is_unconfirmed_but_typed_rejection_is_definitive() {
        let interrupted = json!({"_tag": "Failure", "cause": [{"_tag": "Interrupt"}]});
        assert!(matches!(
            dispatch_confirmation(&interrupted),
            Err(DispatchError::Unconfirmed(_))
        ));
        let rejected = json!({
            "_tag": "Failure",
            "cause": [{"_tag": "Fail", "error": {"message": "The request is already resolved."}}]
        });
        assert!(
            matches!(dispatch_confirmation(&rejected), Err(DispatchError::Rejected(reason)) if reason == "The request is already resolved.")
        );
        assert!(
            dispatch_confirmation(&json!({"_tag": "Success", "value": {"sequence": 4}})).is_ok()
        );
    }

    #[test]
    fn live_reply_appends_changes_and_ignores_replayed_text() {
        let mut combined = String::new();
        let mut fresh_count = 0;
        let mut finished_count = 0;
        let mut reply = Reply::new("current", |event| {
            if let LiveEvent::AssistantText {
                text,
                fresh,
                finished,
            } = event
            {
                if fresh {
                    fresh_count += 1;
                }
                if finished {
                    finished_count += 1;
                }
                combined.push_str(&text);
            }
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
        assert_eq!(combined, "Hello again");
        assert_eq!(fresh_count, 1);
        assert_eq!(finished_count, 1);
    }

    #[test]
    fn parses_command_file_change_reasoning_and_tool_turn_items() {
        let cmd = parse_activity_item(&json!({
            "id": "cmd-1",
            "runId": "r1",
            "ordinal": 10,
            "status": "completed",
            "type": "command_execution",
            "input": "/bin/zsh -lc 'cargo test --locked'",
            "exitCode": 0
        }))
        .unwrap();
        assert_eq!(
            cmd.kind,
            ActivityKind::Command {
                command: "cargo test --locked".into(),
                exit_code: Some(0)
            }
        );

        let prep = parse_activity_item(&json!({
            "id": "turn-item:provider:codex:native-item:workspace-preparation%3Ar1",
            "runId": "r1",
            "ordinal": 1,
            "status": "completed",
            "type": "command_execution",
            "input": "git status"
        }));
        assert!(prep.is_none());

        let edit = parse_activity_item(&json!({
            "id": "fc-1",
            "runId": "r1",
            "ordinal": 20,
            "status": "completed",
            "type": "file_change",
            "fileName": "/tmp/a.rs",
            "changes": [{"operation": "update", "path": "/tmp/a.rs"}]
        }))
        .unwrap();
        assert_eq!(
            edit.kind,
            ActivityKind::FileChange {
                verb: "Edited".into(),
                paths: vec!["/tmp/a.rs".into()]
            }
        );

        let reasoning = parse_activity_item(&json!({
            "id": "rs-1",
            "runId": "r1",
            "ordinal": 30,
            "status": "completed",
            "type": "reasoning",
            "text": "**Inspecting TUI layout**"
        }))
        .unwrap();
        assert_eq!(
            reasoning.kind,
            ActivityKind::Reasoning {
                text: "Inspecting TUI layout".into()
            }
        );

        let tool = parse_activity_item(&json!({
            "id": "dt-1",
            "runId": "r1",
            "ordinal": 40,
            "status": "completed",
            "type": "dynamic_tool",
            "toolName": "read_file"
        }))
        .unwrap();
        assert_eq!(
            tool.kind,
            ActivityKind::Tool {
                name: "read_file".into()
            }
        );
    }

    #[test]
    fn extracts_enabled_user_invocable_skills_with_provider_fallback() {
        let cfg = json!({
            "providers": [
                {
                    "provider": "codex",
                    "skills": [
                        {"name": "plan", "description": "Plan work", "scope": "user", "enabled": true, "path": "/u/plan/SKILL.md"},
                        {"name": "disabled-skill", "description": "Off", "enabled": false, "path": "/u/off/SKILL.md"},
                        {"name": "agent-only", "description": "Hidden", "enabled": true, "userInvocable": false, "path": "/u/hidden/SKILL.md"}
                    ],
                    "workspaceSnapshots": [
                        {
                            "cwd": "/repo",
                            "skills": [
                                {"name": "plan", "shortDescription": "Repo plan", "scope": "repo", "enabled": true, "path": "/repo/.agents/skills/plan/SKILL.md"}
                            ]
                        }
                    ]
                },
                {
                    "provider": "antigravity",
                    "skills": [],
                    "workspaceSnapshots": []
                }
            ]
        });

        let codex_skills = extract_server_skills(&cfg, "/repo", Some("codex"));
        assert_eq!(codex_skills.len(), 1);
        assert_eq!(codex_skills[0].name, "plan");
        assert_eq!(codex_skills[0].description, "Repo plan");
        assert_eq!(codex_skills[0].scope, "repo");

        // When matched provider has 0 skills, falls back across providers
        let fallback_skills = extract_server_skills(&cfg, "/repo", Some("antigravity"));
        assert_eq!(fallback_skills.len(), 1);
        assert_eq!(fallback_skills[0].name, "plan");
    }
}
