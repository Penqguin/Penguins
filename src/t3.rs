use crate::models::ModelChoice;
use serde::Deserialize;
use std::io::{self, Write};
use std::process::{Command, Output, Stdio};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Thread {
    pub thread_id: String,
    pub title: String,
    pub status: String,
    pub active_run_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub provider_instance_id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub runtime_mode: Option<String>,
    #[serde(default)]
    pub interaction_mode: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: String,
    pub title: String,
    pub workspace_root: String,
    #[serde(default)]
    pub archived_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub role: String,
    pub text: String,
    pub run_id: Option<String>,
}

impl Message {
    pub fn is_reply_to(&self, run_id: &str) -> bool {
        self.role == "assistant" && self.run_id.as_deref() == Some(run_id)
    }
}

#[derive(Deserialize)]
pub struct Transcript {
    pub thread: Thread,
    pub messages: Vec<Message>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Turn {
    pub thread_id: String,
    pub status: String,
    pub reply: Option<String>,
    pub error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Submission {
    pub thread_id: String,
    pub run_id: Option<String>,
    pub delivery: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadSession {
    pub token: String,
    pub session_id: String,
}

pub fn list(project: &str) -> Result<Vec<Thread>> {
    validate_project(project)?;
    decode_success(run(
        &["thread", "list", "--json", "--project", project],
        None,
    )?)
}

pub fn show(thread_id: &str) -> Result<Transcript> {
    show_with_history(thread_id, "20")
}

pub fn active_run(thread_id: &str) -> Result<Option<String>> {
    Ok(thread_details(thread_id)?.active_run_id)
}

pub fn thread_details(thread_id: &str) -> Result<Thread> {
    Ok(show_with_history(thread_id, "0")?.thread)
}

fn show_with_history(thread_id: &str, messages: &str) -> Result<Transcript> {
    decode_success(run(
        &[
            "thread",
            "show",
            "--json",
            "--messages",
            messages,
            "--",
            thread_id,
        ],
        None,
    )?)
}

pub fn add_project(path: &str) -> Result<()> {
    validate_project(path)?;
    let output = run(&["project", "add", "--", path], None)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(command_error(&output))
    }
}

pub fn message(
    project: &str,
    thread_id: Option<&str>,
    message: &str,
    model: Option<&ModelChoice>,
) -> Result<Turn> {
    decode_turn(send(project, thread_id, message, model, true)?)
}

pub fn submit(
    project: &str,
    thread_id: Option<&str>,
    message: &str,
    model: Option<&ModelChoice>,
) -> Result<Submission> {
    decode_success(send(project, thread_id, message, model, false)?)
}

fn send(
    project: &str,
    thread_id: Option<&str>,
    message: &str,
    model: Option<&ModelChoice>,
    wait: bool,
) -> Result<Output> {
    validate_project(project)?;
    let (action, destination) = thread_id.map_or(("start", project), |id| ("send", id));
    let mut args = vec!["thread", action, "--json"];
    if wait {
        args.push("--wait");
    }
    if thread_id.is_none()
        && let Some(model) = model
    {
        args.extend([
            "--provider",
            model.instance_id.as_str(),
            "--model",
            model.slug.as_str(),
        ]);
    }
    args.extend(["--", destination, "-"]);
    run(&args, Some(message))
}

impl ReadSession {
    pub fn issue() -> Result<Self> {
        Self::issue_for("orchestration:read", "1h")
    }

    pub fn issue_for(scope: &str, ttl: &str) -> Result<Self> {
        let output = run(
            &[
                "auth", "session", "issue", "--scope", scope, "--ttl", ttl, "--label", "Penguins",
                "--json",
            ],
            None,
        )?;
        if !output.status.success() {
            return Err("Could not authenticate the Penguins stream with T3 Code.".into());
        }
        Ok(serde_json::from_slice(&output.stdout)
            .map_err(|_| "T3 Code returned an invalid stream session.")?)
    }
}

pub fn command_id() -> Result<String> {
    let output = Command::new("uuidgen").output()?;
    if !output.status.success() {
        return Err("Could not create a T3 Code command ID.".into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

impl Drop for ReadSession {
    fn drop(&mut self) {
        let _ = run(&["auth", "session", "revoke", "--", &self.session_id], None);
    }
}

fn decode_turn(output: Output) -> Result<Turn> {
    // T3 can exit unsuccessfully after accepting the prompt. Its JSON still
    // identifies the thread and tells us whether it needs input or failed.
    match serde_json::from_slice(&output.stdout) {
        Ok(turn) => Ok(turn),
        Err(_) if !output.status.success() => Err(command_error(&output)),
        Err(error) => Err(format!("Unexpected T3 Code reply: {error}").into()),
    }
}

fn validate_project(project: &str) -> Result<()> {
    if project.is_empty() || project.starts_with('-') {
        return Err("Use a project ID or a path such as ./my-project.".into());
    }
    Ok(())
}

fn run(args: &[&str], prompt: Option<&str>) -> Result<Output> {
    let mut child = Command::new("t3")
        .args(args)
        .stdin(if prompt.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                "The T3 Code CLI (t3) was not found on PATH.".to_owned()
            } else {
                format!("Could not start the T3 Code CLI: {error}")
            }
        })?;

    let write_result = prompt.map_or(Ok(()), |prompt| {
        let mut stdin = child.stdin.take().expect("prompt input was piped");
        stdin.write_all(prompt.as_bytes())
    });
    let output = child.wait_with_output()?;
    if output.status.success() {
        write_result?;
    }
    Ok(output)
}

fn decode_success<T: serde::de::DeserializeOwned>(output: Output) -> Result<T> {
    if !output.status.success() {
        return Err(command_error(&output));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("Unexpected T3 Code response: {error}").into())
}

fn command_error(output: &Output) -> Box<dyn std::error::Error> {
    let message = String::from_utf8_lossy(&output.stderr);
    let message = message.trim();
    if message.is_empty() {
        format!("T3 Code exited with {}.", output.status).into()
    } else {
        message.to_owned().into()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    #[test]
    fn accepted_message_keeps_its_thread_id_when_t3_needs_input() {
        let output = Output {
            status: ExitStatus::from_raw(2 << 8),
            stdout: br#"{"threadId":"example","status":"waiting","reply":null,"error":null}"#
                .to_vec(),
            stderr: b"Thread is waiting for input".to_vec(),
        };
        let turn = decode_turn(output).unwrap();
        assert_eq!(turn.thread_id, "example");
        assert_eq!(turn.status, "waiting");
    }
}
