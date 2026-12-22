use super::*;

#[test]
fn live_resume_preserves_active_split_pane_and_sends_no_switch() {
    if !tmux_available() {
        return;
    }
    let cwd = std::env::current_dir().unwrap();
    let (guard, server, srv_handle) = setup_hub("resume", &cwd);
    let runner = RealTmux {
        socket: Some(guard.socket.clone()),
    };
    let layout = TmuxLayout::new(
        RealTmux {
            socket: Some(guard.socket.clone()),
        },
        "penguins",
    );

    layout
        .ensure_browse_window(&cwd, "sleep 60", "sleep 60", 24)
        .unwrap();
    let browse_win_id = layout.browse_window_id().unwrap();
    let pane_t1 = layout
        .list_window_panes(Some(&browse_win_id))
        .into_iter()
        .find(|p| p.role == "thread")
        .unwrap();
    let pane_t2_id = layout
        .split_thread_pane(Some(&browse_win_id), true, "split-t2", &cwd, "sleep 60")
        .unwrap();
    let _ = runner.run(&["select-pane", "-t", &pane_t2_id]);

    let mut c1 = UnixSocketHubClient::connect(&guard.hub_sock).unwrap();
    c1.request(HubRequest::BindClientWindow {
        window_id: None,
        tmux_pane_id: Some(pane_t1.tmux_pane_id.clone()),
    })
    .unwrap();
    c1.request(HubRequest::SubscribeThread {
        pane_id: "browse".into(),
        env_id: "local".into(),
        thread_id: Some("t1".into()),
        project_id: Some("proj".into()),
    })
    .unwrap();

    let mut c2 = UnixSocketHubClient::connect(&guard.hub_sock).unwrap();
    c2.request(HubRequest::BindClientWindow {
        window_id: None,
        tmux_pane_id: Some(pane_t2_id.clone()),
    })
    .unwrap();
    c2.request(HubRequest::SubscribeThread {
        pane_id: "split-t2".into(),
        env_id: "local".into(),
        thread_id: Some("t2".into()),
        project_id: Some("proj".into()),
    })
    .unwrap();

    // Stale saved state points to t1 while t2 is live and active!
    let mut saved = WorkspaceState::for_path(&guard.state_path);
    let scope = WorkspaceState::tmux_scope_key(Some(&guard.socket), "penguins");
    saved.set_last_workspace_for_scope(
        &scope,
        Some(LastWorkspaceView {
            env_id: "local".into(),
            project_id: Some("proj".into()),
            thread_id: Some("t1".into()),
            side_open: false,
            selected_side_chat_id: None,
        }),
    );

    let mut cli = UnixSocketHubClient::connect(&guard.hub_sock).unwrap();
    prepare_tmux_launch(
        &cwd,
        None,
        true,
        Some(&guard.socket),
        "penguins",
        &guard.hub_sock,
        &Config::default(),
        &saved,
        "penguins",
        Some("sleep 60"),
        &mut cli,
        &layout,
    )
    .unwrap();

    let active = layout
        .list_window_panes(Some(&browse_win_id))
        .into_iter()
        .find(|p| p.active)
        .unwrap();
    assert_eq!(
        active.tmux_pane_id, pane_t2_id,
        "live --resume must preserve active t2 pane"
    );
    assert!(c1.poll_event(Duration::from_millis(80)).unwrap().is_none());
    assert!(c2.poll_event(Duration::from_millis(80)).unwrap().is_none());

    server.shutdown();
    let _ = srv_handle.join();
}

#[test]
fn plain_launch_resolves_renamed_browse_by_role_without_touching_manual_shell() {
    if !tmux_available() {
        return;
    }
    let cwd = std::env::current_dir().unwrap();
    let (guard, server, srv_handle) = setup_hub("renamed", &cwd);
    let runner = RealTmux {
        socket: Some(guard.socket.clone()),
    };
    let layout = TmuxLayout::new(
        RealTmux {
            socket: Some(guard.socket.clone()),
        },
        "penguins",
    );

    layout
        .ensure_browse_window(&cwd, "sleep 60", "sleep 60", 24)
        .unwrap();
    let browse_win_id = layout.browse_window_id().unwrap();
    let browse_pane = layout
        .list_window_panes(Some(&browse_win_id))
        .into_iter()
        .find(|p| p.role == "thread")
        .unwrap();
    // Rename browse window away from "browse", hide its sidebar (expecting visible), and
    // focus a separate manual shell window.
    let _ = runner.run(&["rename-window", "-t", &browse_win_id, "my-chats"]);
    let sidebar_id = layout
        .sidebar_pane_in_window(Some(&browse_win_id))
        .unwrap()
        .tmux_pane_id;
    let _ = runner.run(&["kill-pane", "-t", &sidebar_id]);
    layout.set_window_sidebar_state(&browse_win_id, true, 24);
    let manual_win_id = runner
        .run(&[
            "new-window",
            "-P",
            "-F",
            "#{window_id}",
            "-t",
            "=penguins:",
            "-n",
            "manual-shell",
            "sleep 60",
        ])
        .unwrap()
        .stdout
        .trim()
        .to_owned();
    let _ = runner.run(&["select-window", "-t", &manual_win_id]);

    let mut browse_client = UnixSocketHubClient::connect(&guard.hub_sock).unwrap();
    browse_client
        .request(HubRequest::BindClientWindow {
            window_id: None,
            tmux_pane_id: Some(browse_pane.tmux_pane_id),
        })
        .unwrap();
    browse_client
        .request(HubRequest::SubscribeThread {
            pane_id: "browse".into(),
            env_id: "local".into(),
            thread_id: Some("t1".into()),
            project_id: Some("proj".into()),
        })
        .unwrap();

    let mut cli = UnixSocketHubClient::connect(&guard.hub_sock).unwrap();
    let saved = WorkspaceState::in_memory();
    prepare_tmux_launch(
        &cwd,
        None,
        false,
        Some(&guard.socket),
        "penguins",
        &guard.hub_sock,
        &Config::default(),
        &saved,
        "penguins",
        Some("sleep 60"),
        &mut cli,
        &layout,
    )
    .unwrap();

    assert_eq!(
        layout.window_id(None).as_deref(),
        Some(browse_win_id.as_str())
    );
    assert!(
        layout
            .sidebar_pane_in_window(Some(&browse_win_id))
            .is_some()
    );
    assert!(
        layout
            .sidebar_pane_in_window(Some(&manual_win_id))
            .is_none()
    );
    let ev = browse_client
        .poll_event(Duration::from_millis(500))
        .unwrap();
    assert!(matches!(
        ev,
        Some(HubEvent::SwitchPaneTarget {
            thread_id: None,
            show_startup_art: true,
            ..
        })
    ));
    let mut pane = penguins::tui::ThreadPane::new_with_state(
        "browse".into(),
        "local".into(),
        Some("t1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::in_memory(),
    );
    pane.theme = penguins::theme::Theme { color: true };
    pane.apply_snapshot(snap(meta("local", "proj", "t1")));
    pane.apply_hub_event(ev.unwrap(), &mut browse_client)
        .unwrap();
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
    term.draw(|frame| pane.render(frame, frame.area())).unwrap();
    let buf = term.backend().buffer();
    let mut rendered = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            rendered.push_str(buf[(x, y)].symbol());
        }
        rendered.push('\n');
    }
    assert!(rendered.contains("Welcome to Penguins"));
    assert!(
        rendered
            .chars()
            .any(|ch| matches!(ch, '▄' | '▀' | '█' | '▐' | '▌')),
        "plain launch into existing tmux session must show startup pixel art:\n{rendered}"
    );

    server.shutdown();
    let _ = srv_handle.join();
}

#[test]
fn plain_reattach_from_cleared_new_chat_shows_art_while_live_resume_does_not() {
    if !tmux_available() {
        return;
    }
    let cwd = std::env::current_dir().unwrap();
    let (guard, server, srv_handle) = setup_hub("reattach-art", &cwd);
    let layout = TmuxLayout::new(
        RealTmux {
            socket: Some(guard.socket.clone()),
        },
        "penguins",
    );
    layout
        .ensure_browse_window(&cwd, "sleep 60", "sleep 60", 24)
        .unwrap();
    let browse_win_id = layout.browse_window_id().unwrap();
    let browse_pane = layout
        .list_window_panes(Some(&browse_win_id))
        .into_iter()
        .find(|p| p.role == "thread")
        .unwrap();

    let mut browse_client = UnixSocketHubClient::connect(&guard.hub_sock).unwrap();
    browse_client
        .request(HubRequest::BindClientWindow {
            window_id: None,
            tmux_pane_id: Some(browse_pane.tmux_pane_id),
        })
        .unwrap();
    browse_client
        .request(HubRequest::SubscribeThread {
            pane_id: "browse".into(),
            env_id: "local".into(),
            thread_id: None,
            project_id: Some("proj".into()),
        })
        .unwrap();

    let render_has_art = |pane: &mut penguins::tui::ThreadPane| {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        term.draw(|frame| pane.render(frame, frame.area())).unwrap();
        let buf = term.backend().buffer();
        (0..buf.area.height).any(|y| {
            (0..buf.area.width).any(|x| {
                buf[(x, y)]
                    .symbol()
                    .chars()
                    .any(|ch| matches!(ch, '▄' | '▀' | '█' | '▐' | '▌'))
            })
        })
    };

    // Start on welcome art, then run Sidebar `n` through the real HubServer to clear it.
    let mut pane = penguins::tui::ThreadPane::new_with_state(
        "browse".into(),
        "local".into(),
        None,
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::in_memory(),
    );
    pane.theme = penguins::theme::Theme { color: true };
    assert!(render_has_art(&mut pane));

    let mut sidebar_client = UnixSocketHubClient::connect(&guard.hub_sock).unwrap();
    sidebar_client
        .request(HubRequest::BindClientWindow {
            window_id: Some(browse_win_id.clone()),
            tmux_pane_id: None,
        })
        .unwrap();
    sidebar_client
        .request(HubRequest::SidebarAction(SidebarAction::NewThread {
            env_id: "local".into(),
            project_id: "proj".into(),
            show_startup_art: false,
        }))
        .unwrap();
    let new_ev = browse_client
        .poll_event(Duration::from_millis(500))
        .unwrap()
        .expect("expected SwitchPaneTarget from SidebarAction::NewThread");
    assert!(matches!(
        new_ev,
        HubEvent::SwitchPaneTarget {
            thread_id: None,
            show_startup_art: false,
            ..
        }
    ));
    pane.apply_hub_event(new_ev, &mut browse_client).unwrap();
    assert!(
        !render_has_art(&mut pane),
        "SidebarAction::NewThread through HubServer must clear startup art"
    );

    // Live `--resume` sends no event and leaves the cleared New chat without startup art.
    let mut cli = UnixSocketHubClient::connect(&guard.hub_sock).unwrap();
    let saved = WorkspaceState::in_memory();
    prepare_tmux_launch(
        &cwd,
        None,
        true,
        Some(&guard.socket),
        "penguins",
        &guard.hub_sock,
        &Config::default(),
        &saved,
        "penguins",
        Some("sleep 60"),
        &mut cli,
        &layout,
    )
    .unwrap();
    assert!(
        browse_client
            .poll_event(Duration::from_millis(80))
            .unwrap()
            .is_none(),
        "live --resume must not emit a navigation event"
    );
    assert!(!render_has_art(&mut pane));

    // Plain launch into the existing tmux session restores startup art.
    prepare_tmux_launch(
        &cwd,
        None,
        false,
        Some(&guard.socket),
        "penguins",
        &guard.hub_sock,
        &Config::default(),
        &saved,
        "penguins",
        Some("sleep 60"),
        &mut cli,
        &layout,
    )
    .unwrap();
    let reattach_ev = browse_client
        .poll_event(Duration::from_millis(500))
        .unwrap()
        .expect("expected startup welcome event on plain reattach");
    assert!(matches!(
        reattach_ev,
        HubEvent::SwitchPaneTarget {
            thread_id: None,
            show_startup_art: true,
            ..
        }
    ));
    pane.apply_hub_event(reattach_ev, &mut browse_client)
        .unwrap();
    assert!(
        render_has_art(&mut pane),
        "plain launch into existing tmux session must restore startup pixel art"
    );

    server.shutdown();
    let _ = srv_handle.join();
}
