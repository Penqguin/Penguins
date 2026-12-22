use penguins::config::Config;
use penguins::protocol::{
    AttentionState, HubClient, HubEvent, HubRequest, HubResponse, InteractionMode, RuntimeMode,
    ThreadAttention, ThreadLineage, ThreadMeta, ThreadSnapshotData,
};
use penguins::state::WorkspaceState;
use penguins::theme::Theme;
use penguins::tui::ThreadPane;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::fs;
use std::path::Path;
use std::time::Duration;

const SPINNER_CHARS: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
const BLOCK_ART_CHARS: &[char] = &['▄', '▀', '█', '▐', '▌'];

struct DummyClient;

impl HubClient for DummyClient {
    fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
        match req {
            HubRequest::SubscribeThread { .. } => Ok(HubResponse::Thread(None)),
            HubRequest::GetSidebarSnapshot => Ok(HubResponse::Sidebar(Default::default())),
            HubRequest::ListModels { .. } => Ok(HubResponse::Models(Vec::new())),
            _ => Ok(HubResponse::Ok),
        }
    }

    fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
        Ok(None)
    }
}

fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn render_pane(pane: &mut ThreadPane, width: u16, height: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
    term.draw(|frame| pane.render(frame, frame.area())).unwrap();
    buffer_text(&term)
}

fn contains_pixel_art(text: &str) -> bool {
    text.chars().any(|ch| BLOCK_ART_CHARS.contains(&ch))
}

fn working_snapshot(state: AttentionState) -> ThreadSnapshotData {
    ThreadSnapshotData {
        meta: ThreadMeta {
            env_id: "local".into(),
            thread_id: "t1".into(),
            project_id: "p1".into(),
            title: "Build status check".into(),
            status: "running".into(),
            active_run_id: Some("r1".into()),
            parent_thread_id: None,
            lineage: ThreadLineage::default(),
            worktree_path: None,
            branch: Some("main".into()),
            model: None,
            runtime_mode: RuntimeMode::FullAccess,
            interaction_mode: InteractionMode::Default,
            settled: false,
            updated_at: Some("2026-12-22T00:00:00.000Z".into()),
        },
        project_root: "/tmp/project".into(),
        messages: Vec::new(),
        activity: Vec::new(),
        pending_requests: Vec::new(),
        queued_messages: Vec::new(),
        context_usage: None,
        attention: ThreadAttention {
            state,
            ..ThreadAttention::default()
        },
    }
}

#[test]
fn working_header_uses_default_braille_spinner_at_all_widths() {
    let cfg = Config::default();
    let penguin = char::from_u32(0x1F427).unwrap();

    for color in [true, false] {
        for (w, h) in [(100u16, 28u16), (64u16, 20u16), (52u16, 20u16)] {
            let mut pane = ThreadPane::new_with_state(
                "pane".into(),
                "local".into(),
                Some("t1".into()),
                Some("p1".into()),
                &cfg,
                WorkspaceState::in_memory(),
            );
            pane.theme = Theme { color };
            pane.apply_snapshot(working_snapshot(AttentionState::Working));

            let text = render_pane(&mut pane, w, h);
            let first_line = text.lines().next().unwrap_or("");
            assert!(
                !text.contains(penguin),
                "header must not contain penguin emoji at {w}x{h} (color={color}):\n{first_line}"
            );
            assert!(
                SPINNER_CHARS
                    .iter()
                    .any(|ch| first_line.contains(&format!("[{ch} working]"))),
                "expected compact braille spinner badge at {w}x{h} (color={color}), got:\n{first_line}"
            );
        }
    }
}

#[test]
fn welcome_and_thread_headers_contain_no_penguin_emoji() {
    let cfg = Config::default();
    let penguin = char::from_u32(0x1F427).unwrap();

    let mut startup = ThreadPane::new_with_state(
        "pane".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &cfg,
        WorkspaceState::in_memory(),
    );
    startup.theme = Theme { color: true };
    let welcome_text = render_pane(&mut startup, 100, 30);
    assert!(welcome_text.contains("Welcome to Penguins"));
    assert!(!welcome_text.contains(penguin));

    for state in [
        AttentionState::Idle,
        AttentionState::Working,
        AttentionState::DoneUnread,
        AttentionState::Failed,
        AttentionState::Blocked,
    ] {
        let mut pane = ThreadPane::new_with_state(
            "pane".into(),
            "local".into(),
            Some("t1".into()),
            Some("p1".into()),
            &cfg,
            WorkspaceState::in_memory(),
        );
        pane.theme = Theme { color: false };
        pane.apply_snapshot(working_snapshot(state));
        let text = render_pane(&mut pane, 100, 28);
        assert!(
            !text.contains(penguin),
            "thread state {state:?} must not render penguin emoji:\n{text}"
        );
    }
}

#[test]
fn pixel_art_renders_only_on_initial_startup_welcome() {
    let cfg = Config::default();
    let mut client = DummyClient;

    for color in [true, false] {
        let mut pane = ThreadPane::new_with_state(
            "pane".into(),
            "local".into(),
            None,
            Some("p1".into()),
            &cfg,
            WorkspaceState::in_memory(),
        );
        pane.theme = Theme { color };

        let initial = render_pane(&mut pane, 100, 30);
        assert!(
            contains_pixel_art(&initial),
            "startup welcome should retain pixel art (color={color}):\n{initial}"
        );

        // Resizing while still on startup retains the startup art when space returns.
        let narrow = render_pane(&mut pane, 52, 20);
        assert!(!contains_pixel_art(&narrow));
        let widened = render_pane(&mut pane, 100, 30);
        assert!(
            contains_pixel_art(&widened),
            "widening back during startup should retain pixel art (color={color}):\n{widened}"
        );

        // Opening a fresh chat via /new or Sidebar `n` clears startup art.
        pane.switch_thread("local".into(), None, Some("p1".into()), &mut client)
            .unwrap();
        let after_new = render_pane(&mut pane, 100, 30);
        assert!(after_new.contains("Welcome to Penguins"));
        assert!(
            !contains_pixel_art(&after_new),
            "subsequent New chat after startup must not show pixel art (color={color}):\n{after_new}"
        );
    }

    // Startup on an existing thread followed by switching to New chat must not show pixel art.
    let mut resumed = ThreadPane::new_with_state(
        "pane".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &cfg,
        WorkspaceState::in_memory(),
    );
    resumed.theme = Theme { color: true };
    resumed.apply_snapshot(working_snapshot(AttentionState::Idle));
    assert!(!contains_pixel_art(&render_pane(&mut resumed, 100, 30)));

    resumed
        .switch_thread("local".into(), None, Some("p1".into()), &mut client)
        .unwrap();
    let new_after_resume = render_pane(&mut resumed, 100, 30);
    assert!(new_after_resume.contains("Welcome to Penguins"));
    assert!(
        !contains_pixel_art(&new_after_resume),
        "New chat opened from a resumed thread must not show pixel art:\n{new_after_resume}"
    );
}

#[test]
fn slash_new_and_legacy_switch_event_clear_startup_art() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let cfg = Config::default();
    let mut client = DummyClient;

    let mut pane = ThreadPane::new_with_state(
        "pane".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &cfg,
        WorkspaceState::in_memory(),
    );
    pane.theme = Theme { color: true };
    assert!(contains_pixel_art(&render_pane(&mut pane, 100, 30)));

    for ch in "/new".chars() {
        pane.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &mut client,
        )
        .unwrap();
    }
    pane.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut client,
    )
    .unwrap();
    let after_slash_new = render_pane(&mut pane, 100, 30);
    assert!(after_slash_new.contains("Welcome to Penguins"));
    assert!(
        !contains_pixel_art(&after_slash_new),
        "/new slash command must clear startup pixel art:\n{after_slash_new}"
    );

    // Wire events without the optional startup flag must default to ordinary New chat (no art).
    let mut startup = ThreadPane::new_with_state(
        "pane".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &cfg,
        WorkspaceState::in_memory(),
    );
    startup.theme = Theme { color: true };
    assert!(contains_pixel_art(&render_pane(&mut startup, 100, 30)));

    let legacy_event: HubEvent = serde_json::from_str(
        r#"{"event":"switch_pane_target","data":{"env_id":"local","thread_id":null,"project_id":"p1"}}"#,
    )
    .unwrap();
    startup.apply_hub_event(legacy_event, &mut client).unwrap();
    let after_legacy = render_pane(&mut startup, 100, 30);
    assert!(after_legacy.contains("Welcome to Penguins"));
    assert!(
        !contains_pixel_art(&after_legacy),
        "legacy SwitchPaneTarget without startup flag must clear startup pixel art:\n{after_legacy}"
    );

    // Even if a SwitchPaneTarget targeting an existing thread sets show_startup_art, art stays off.
    let mut thread_pane = ThreadPane::new_with_state(
        "pane".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &cfg,
        WorkspaceState::in_memory(),
    );
    thread_pane.theme = Theme { color: true };
    assert!(contains_pixel_art(&render_pane(&mut thread_pane, 100, 30)));
    thread_pane
        .apply_hub_event(
            HubEvent::SwitchPaneTarget {
                env_id: "local".into(),
                thread_id: Some("t1".into()),
                project_id: Some("p1".into()),
                side_chat_id: None,
                open_new_side_chat: false,
                show_startup_art: true,
            },
            &mut client,
        )
        .unwrap();
    let after_thread = render_pane(&mut thread_pane, 100, 30);
    assert!(
        !contains_pixel_art(&after_thread),
        "SwitchPaneTarget with thread_id=Some(_) must never show startup pixel art:\n{after_thread}"
    );
}

#[test]
fn startup_to_thread_and_back_to_new_chat_hides_pixel_art() {
    let cfg = Config::default();
    let mut client = DummyClient;
    let mut pane = ThreadPane::new_with_state(
        "pane".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &cfg,
        WorkspaceState::in_memory(),
    );
    pane.theme = Theme { color: true };
    assert!(contains_pixel_art(&render_pane(&mut pane, 100, 30)));

    pane.switch_thread(
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &mut client,
    )
    .unwrap();
    pane.apply_snapshot(working_snapshot(AttentionState::Idle));
    assert!(!contains_pixel_art(&render_pane(&mut pane, 100, 30)));

    pane.switch_thread("local".into(), None, Some("p1".into()), &mut client)
        .unwrap();
    let back_to_new = render_pane(&mut pane, 100, 30);
    assert!(back_to_new.contains("Welcome to Penguins"));
    assert!(
        !contains_pixel_art(&back_to_new),
        "returning to New chat after visiting a thread must not show pixel art:\n{back_to_new}"
    );
}

fn scan_dir_for_penguin_emoji(dir: &Path, hits: &mut Vec<String>) {
    let penguin = char::from_u32(0x1F427).unwrap();
    let encoded = concat!("8J", "+Qpw");
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            scan_dir_for_penguin_emoji(&path, hits);
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        if content.contains(penguin) || content.contains(encoded) {
            hits.push(path.display().to_string());
        }
    }
}

#[test]
fn repo_contains_no_penguin_emoji_or_encoded_fixture() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut hits = Vec::new();
    for subdir in ["src", "tests", "docs"] {
        scan_dir_for_penguin_emoji(&root.join(subdir), &mut hits);
    }
    let readme = fs::read_to_string(root.join("README.md")).unwrap();
    let penguin = char::from_u32(0x1F427).unwrap();
    let encoded = concat!("8J", "+Qpw");
    if readme.contains(penguin) || readme.contains(encoded) {
        hits.push(root.join("README.md").display().to_string());
    }
    hits.sort();
    assert!(
        hits.is_empty(),
        "unexpected penguin emoji occurrences found in:\n{}",
        hits.join("\n")
    );
}
