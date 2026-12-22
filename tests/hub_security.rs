use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::protocol::{HubClient, HubEvent, HubRequest, HubResponse, HubWireMessage};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn socket_path() -> std::path::PathBuf {
    static NEXT_SOCKET: AtomicUsize = AtomicUsize::new(0);
    let serial = NEXT_SOCKET.fetch_add(1, Ordering::Relaxed);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "ph-ipc-{}-{stamp:x}-{serial:x}.sock",
        std::process::id()
    ))
}

#[test]
fn failed_browse_subscription_keeps_switch_routing_and_open_clients_close_on_shutdown() {
    let socket = socket_path();
    let server = Arc::new(HubServer::new(&socket, Vec::new()));
    let worker = thread::spawn({
        let server = Arc::clone(&server);
        move || server.run()
    });
    let exercise = || -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut browse = loop {
            match UnixSocketHubClient::connect(&socket) {
                Ok(client) => break client,
                Err(error) if Instant::now() >= deadline => return Err(error),
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        };
        let mut sidebar = UnixSocketHubClient::connect(&socket)?;
        let mut idle = UnixStream::connect(&socket).map_err(|error| error.to_string())?;
        idle.set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|error| error.to_string())?;

        let reply = browse.request(HubRequest::SubscribeThread {
            pane_id: "browse".into(),
            env_id: "missing".into(),
            thread_id: Some("t1".into()),
            project_id: None,
        })?;
        assert!(matches!(reply, HubResponse::Error(_)));
        let reply = sidebar.request(HubRequest::FocusProject {
            env_id: "local".into(),
            project_id: "p1".into(),
        })?;
        assert!(matches!(reply, HubResponse::Ok));
        assert!(matches!(
            browse.poll_event(Duration::from_secs(2))?,
            Some(HubEvent::SwitchPaneTarget { env_id, thread_id: None, project_id: Some(project), .. })
                if env_id == "local" && project == "p1"
        ));

        server.shutdown();
        assert_eq!(
            idle.read(&mut [0u8; 1])
                .map_err(|error| error.to_string())?,
            0
        );
        Ok(())
    };

    let result = exercise();
    server.shutdown();
    worker.join().unwrap().unwrap();
    assert!(!socket.exists());
    std::fs::remove_file(socket.with_extension("lock")).unwrap();
    result.unwrap();
}

#[test]
fn a_rejected_subscription_replay_remains_retryable() {
    let socket = socket_path();
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || {
        for response in [
            HubResponse::Sidebar(Default::default()),
            HubResponse::Error("Environment temporarily unavailable".into()),
            HubResponse::Sidebar(Default::default()),
        ] {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let HubWireMessage::Request {
                id,
                request: HubRequest::SubscribeSidebar,
            } = serde_json::from_str(&line).unwrap()
            else {
                panic!("expected a Sidebar subscription");
            };
            let mut stream = reader.into_inner();
            serde_json::to_writer(&mut stream, &HubWireMessage::Response { id, response }).unwrap();
            stream.write_all(b"\n").unwrap();
        }
    });

    let mut client = UnixSocketHubClient::connect(&socket).unwrap();
    assert!(matches!(
        client.request(HubRequest::SubscribeSidebar),
        Ok(HubResponse::Sidebar(_))
    ));
    assert!(client.poll_event(Duration::from_secs(2)).is_err());
    assert!(
        client
            .poll_event(Duration::ZERO)
            .unwrap_err()
            .contains("temporarily unavailable")
    );
    assert!(matches!(
        client.poll_event(Duration::ZERO),
        Ok(Some(HubEvent::Notice(_)))
    ));
    assert!(matches!(
        client.poll_event(Duration::ZERO),
        Ok(Some(HubEvent::SidebarUpdated(_)))
    ));
    server.join().unwrap();
    std::fs::remove_file(socket).unwrap();
}

#[test]
fn a_rejected_browse_replay_can_still_receive_the_next_sidebar_switch() {
    let socket = socket_path();
    let listener = UnixListener::bind(&socket).unwrap();
    let (receive_complete, wait_to_close) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        for replay in [false, true] {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let HubWireMessage::Request {
                id,
                request: HubRequest::SubscribeThread { .. },
            } = serde_json::from_str(&line).unwrap()
            else {
                panic!("expected a Browse subscription");
            };
            let mut stream = reader.into_inner();
            let response = if replay {
                HubResponse::Error("Thread no longer available".into())
            } else {
                HubResponse::Thread(None)
            };
            serde_json::to_writer(&mut stream, &HubWireMessage::Response { id, response }).unwrap();
            stream.write_all(b"\n").unwrap();
            if replay {
                let event = HubEvent::SwitchPaneTarget {
                    env_id: "local".into(),
                    thread_id: Some("another-thread".into()),
                    project_id: None,
                    side_chat_id: None,
                    open_new_side_chat: false,
                    show_startup_art: false,
                };
                serde_json::to_writer(&mut stream, &HubWireMessage::Event { event }).unwrap();
                stream.write_all(b"\n").unwrap();
                wait_to_close.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        }
    });

    let mut client = UnixSocketHubClient::connect(&socket).unwrap();
    client
        .request(HubRequest::SubscribeThread {
            pane_id: "browse-1".into(),
            env_id: "local".into(),
            thread_id: Some("first-thread".into()),
            project_id: None,
        })
        .unwrap();
    assert!(client.poll_event(Duration::from_secs(2)).is_err());
    assert!(matches!(
        client.poll_event(Duration::ZERO),
        Ok(Some(HubEvent::Notice(_)))
    ));
    assert!(matches!(
        client.poll_event(Duration::ZERO),
        Ok(Some(HubEvent::Error(_)))
    ));
    let switch = client.poll_event(Duration::from_secs(2));
    assert!(
        matches!(&switch, Ok(Some(HubEvent::SwitchPaneTarget { thread_id: Some(thread), .. })) if thread == "another-thread"),
        "unexpected reply: {switch:?}"
    );
    receive_complete.send(()).unwrap();
    server.join().unwrap();
    std::fs::remove_file(socket).unwrap();
}
