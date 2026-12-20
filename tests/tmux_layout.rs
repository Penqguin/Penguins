use penguins::tmux::layout::{LaunchTarget, RegisteredProject, TmuxLayout, resolve_launch_target};
use penguins::tmux::shell::{list_active_shell_jobs, posix_quote, shell_command};
use penguins::tmux::{TmuxOutput, TmuxRunner};
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Default)]
struct FakeTmux {
    calls: Mutex<Vec<Vec<String>>>,
    interactive_calls: Mutex<Vec<Vec<String>>>,
    panes_stdout: Mutex<String>,
    promoted_threads: Mutex<Vec<String>>,
}

impl TmuxRunner for FakeTmux {
    fn run(&self, args: &[&str]) -> Result<TmuxOutput, String> {
        self.calls
            .lock()
            .unwrap()
            .push(args.iter().map(|s| s.to_string()).collect());
        let stdout = match args.first().copied() {
            Some("new-session" | "new-window" | "split-window") if args.contains(&"-P") => {
                if args.iter().any(|s| s.contains("#{window_id}")) {
                    "@7\t%42".to_owned()
                } else {
                    "%42".to_owned()
                }
            }
            Some("list-windows") => {
                if args.iter().any(|s| s.contains("#{window_id}")) {
                    self.promoted_threads
                        .lock()
                        .unwrap()
                        .iter()
                        .enumerate()
                        .map(|(i, tid)| format!("@{}\t{tid}", i + 10))
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    self.promoted_threads.lock().unwrap().join("\n")
                }
            }
            Some("list-panes") => self.panes_stdout.lock().unwrap().clone(),
            _ => String::new(),
        };
        Ok(TmuxOutput {
            stdout,
            stderr: String::new(),
            success: args.first() != Some(&"has-session"),
        })
    }

    fn run_interactive(&self, args: &[&str]) -> Result<(), String> {
        self.interactive_calls
            .lock()
            .unwrap()
            .push(args.iter().map(|s| s.to_string()).collect());
        Ok(())
    }
}

#[test]
fn visual_options_are_session_scoped_with_exact_target_and_never_bind_globally() {
    let tmux = FakeTmux::default();
    let layout = TmuxLayout::new(&tmux, "penguins");
    layout.ensure_session().unwrap();
    let calls = tmux.calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .any(|c| c.first().map(String::as_str) == Some("set-option")
                && c.iter().any(|s| s == "-t")
                && c.iter().any(|s| s == "=penguins:"))
    );
    assert!(
        !calls
            .iter()
            .any(|c| c.first().map(String::as_str) == Some("bind-key"))
    );
}

#[test]
fn attach_uses_switch_inside_tmux_and_interactive_attach_outside() {
    let tmux = FakeTmux::default();
    let layout = TmuxLayout::new(&tmux, "penguins");
    layout.attach(true).unwrap();
    layout.attach(false).unwrap();
    let calls = tmux.calls.lock().unwrap();
    let interactive = tmux.interactive_calls.lock().unwrap();
    assert!(calls.iter().any(|c| {
        c.first().map(String::as_str) == Some("switch-client") && c.iter().any(|s| s == "=penguins")
    }));
    assert!(interactive.iter().any(|c| {
        c.first().map(String::as_str) == Some("attach-session")
            && c.iter().any(|s| s == "=penguins")
    }));
}

#[test]
fn browse_window_resizes_captured_pane_id_instead_of_hardcoded_index_zero() {
    let tmux = FakeTmux::default();
    let layout = TmuxLayout::new(&tmux, "penguins");
    layout
        .ensure_browse_window(
            &PathBuf::from("/tmp"),
            "penguins __sidebar",
            "penguins __thread",
            32,
        )
        .unwrap();
    let calls = tmux.calls.lock().unwrap();
    assert!(calls.iter().any(|c| {
        c.first().map(String::as_str) == Some("resize-pane")
            && c.iter().any(|s| s == "%42")
            && c.iter().any(|s| s == "32")
    }));
    assert!(!calls.iter().any(|c| c.iter().any(|s| s.ends_with(".0"))));
}

#[test]
fn ssh_shell_command_terminates_options_and_quotes_remote_shell() {
    let command = shell_command(Some("devbox"), &PathBuf::from("/work/it's safe")).unwrap();
    let full = command.join(" ");
    assert!(full.contains("ssh -t -- 'devbox'"));
    assert!(full.contains("/work/it"));
    assert!(full.contains("s safe"));
    assert!(full.contains("&& exec \"$SHELL\" -l"));
    assert_eq!(posix_quote("a'b"), "'a'\\''b'");
    assert!(
        shell_command(None, &PathBuf::from("/work"))
            .unwrap()
            .contains(&"-c".to_owned())
    );
}

#[test]
fn active_shell_jobs_ignore_penguins_and_idle_shells_but_flag_cargo_and_ssh() {
    let tmux = FakeTmux::default();
    *tmux.promoted_threads.lock().unwrap() = vec!["t1".into()];
    *tmux.panes_stdout.lock().unwrap() = "penguins\npenguins\nzsh\ncargo\nssh\n".into();
    let jobs = list_active_shell_jobs(&tmux, "penguins", "t1").unwrap();
    assert_eq!(jobs, vec!["cargo", "ssh"]);
    let calls = tmux.calls.lock().unwrap();
    assert!(calls.iter().any(|c| {
        c.first().map(String::as_str) == Some("list-panes") && c.iter().any(|s| s == "@10")
    }));
}

#[test]
fn window_and_pane_operations_use_exact_session_and_window_targets() {
    let tmux = FakeTmux::default();
    let layout = TmuxLayout::new(&tmux, "penguins");
    layout
        .promote_thread(
            "t1",
            "thread-1",
            &PathBuf::from("/tmp"),
            "penguins __sidebar",
            "penguins __thread",
            32,
        )
        .unwrap();
    layout.focus_window("thread-t1").unwrap();
    layout.focus_thread_pane().unwrap();
    *tmux.promoted_threads.lock().unwrap() = vec!["t1".into()];
    layout.close_thread_window("t1").unwrap();

    let calls = tmux.calls.lock().unwrap();
    assert!(calls.iter().any(|c| {
        c.first().map(String::as_str) == Some("new-window") && c.iter().any(|s| s == "=penguins:")
    }));
    assert!(calls.iter().any(|c| {
        c.first().map(String::as_str) == Some("select-window")
            && c.iter().any(|s| s == "=penguins:=thread-t1")
    }));
    assert!(calls.iter().any(|c| {
        c.first().map(String::as_str) == Some("select-pane") && c.iter().any(|s| s == "=penguins:")
    }));
    assert!(calls.iter().any(|c| {
        c.first().map(String::as_str) == Some("kill-window") && c.iter().any(|s| s == "@10")
    }));
}

#[test]
fn recreate_browse_window_in_existing_session_uses_exact_session_window_target() {
    struct ExistingSessionTmux(Mutex<Vec<Vec<String>>>);
    impl TmuxRunner for ExistingSessionTmux {
        fn run(&self, args: &[&str]) -> Result<TmuxOutput, String> {
            self.0
                .lock()
                .unwrap()
                .push(args.iter().map(|s| (*s).to_owned()).collect());
            let stdout = match args.first().copied() {
                Some("new-window") if args.contains(&"-P") => "%77".to_owned(),
                _ => String::new(),
            };
            Ok(TmuxOutput {
                stdout,
                stderr: String::new(),
                success: true, // has-session succeeds, list-windows returns empty (no browse)
            })
        }
    }

    let tmux = ExistingSessionTmux(Mutex::new(Vec::new()));
    let layout = TmuxLayout::new(&tmux, "penguins");
    layout
        .ensure_browse_window(
            &PathBuf::from("/tmp"),
            "penguins __sidebar",
            "penguins __thread",
            32,
        )
        .unwrap();
    let calls = tmux.0.lock().unwrap();
    assert!(calls.iter().any(|c| {
        c.first().map(String::as_str) == Some("new-window") && c.iter().any(|s| s == "=penguins:")
    }));
}

#[test]
fn launch_resolves_registered_project_and_resume_flag() {
    let root = std::env::current_dir().unwrap();
    let projects = vec![RegisteredProject {
        id: "repo".into(),
        root: root.clone(),
    }];
    assert_eq!(
        resolve_launch_target(&root, None, false, &projects),
        LaunchTarget::Project("repo".into())
    );
    assert_eq!(
        resolve_launch_target(&root, None, true, &projects),
        LaunchTarget::Resume
    );
}
