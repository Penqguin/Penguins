use penguins::hub::acquire_session_lock;
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::protocol::{HubClient, HubRequest, HubResponse};
use std::fs::{self, DirBuilder};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);
        let serial = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("ph-{}-{stamp:x}-{serial:x}", std::process::id()));
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn hub_takes_over_an_owned_stale_socket() {
    let dir = TestDir::new();
    let path = dir.0.join("hub.sock");
    drop(UnixListener::bind(&path).unwrap());
    assert!(path.exists());
    let lock_path = path.with_extension("lock");
    let lock = acquire_session_lock(&path).unwrap();
    let lock_inode = lock_path.symlink_metadata().unwrap().ino();
    assert!(acquire_session_lock(&path).is_err());
    drop(lock);

    let server = HubServer::new(&path, Vec::new());
    server.shutdown();
    server.run().unwrap();

    assert!(!path.exists());
    assert_eq!(lock_path.symlink_metadata().unwrap().ino(), lock_inode);
}

#[test]
fn hub_preserves_an_existing_live_listener() {
    let dir = TestDir::new();
    let path = dir.0.join("hub.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let original_inode = path.symlink_metadata().unwrap().ino();
    let server = HubServer::new(&path, Vec::new());
    server.shutdown();

    let error = server.run().unwrap_err();

    assert!(error.contains("listener is already running"), "{error}");
    assert_eq!(path.symlink_metadata().unwrap().ino(), original_inode);
    let client = UnixStream::connect(&path).unwrap();
    drop(client);
    drop(listener);
}

#[test]
fn shutdown_preserves_a_replacement_socket() {
    let dir = TestDir::new();
    let path = dir.0.join("hub.sock");
    let server = Arc::new(HubServer::new(&path, Vec::new()));
    let worker = thread::spawn({
        let server = Arc::clone(&server);
        move || server.run()
    });

    let replacement = (|| -> std::io::Result<_> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(mut client) = UnixSocketHubClient::connect(&path)
                && matches!(client.request(HubRequest::Ping), Ok(HubResponse::Pong))
            {
                break;
            }
            if worker.is_finished() || Instant::now() >= deadline {
                return Err(std::io::Error::other("Hub did not accept connections"));
            }
            thread::sleep(Duration::from_millis(5));
        }
        fs::rename(&path, dir.0.join("old.sock"))?;
        UnixListener::bind(&path)
    })();
    server.shutdown();
    worker.join().unwrap().unwrap();

    let listener = replacement.unwrap();
    let client = UnixStream::connect(&path).unwrap();
    drop(client);
    drop(listener);
}
