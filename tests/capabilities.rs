use penguins::env::capabilities::{
    CapabilityCache, CapabilityKey, CapabilitySource, EnvironmentCapabilities,
    compute_version_mismatch, normalize_version,
};

#[test]
fn version_normalization_and_mismatch_detection() {
    assert_eq!(
        normalize_version("t3 v0.1.18-nightly.20261222.6640"),
        "0.1.18-nightly.20261222.6640"
    );
    assert_eq!(normalize_version("  v0.1.16\n"), "0.1.16");
    assert_eq!(normalize_version("0.1.16"), "0.1.16");

    assert!(compute_version_mismatch(
        Some("t3 v0.1.18-nightly.20261222.6640"),
        Some("0.1.16")
    ));
    assert!(!compute_version_mismatch(
        Some("t3 v0.1.16"),
        Some("0.1.16")
    ));
    assert!(!compute_version_mismatch(Some("0.1.16"), None));
    assert!(!compute_version_mismatch(None, Some("0.1.16")));
    assert!(!compute_version_mismatch(None, None));
}

#[test]
fn cache_scopes_by_env_id_and_binary_base_dir_server_version() {
    let mut cache = CapabilityCache::default();
    let key_a = CapabilityKey {
        binary_id: "bin-1".into(),
        base_dir: Some("/tmp/a".into()),
        server_version: Some("0.1.16".into()),
    };
    let key_b = CapabilityKey {
        binary_id: "bin-1".into(),
        base_dir: Some("/tmp/b".into()),
        server_version: Some("0.1.16".into()),
    };
    let key_c = CapabilityKey {
        binary_id: "bin-2".into(),
        base_dir: Some("/tmp/a".into()),
        server_version: Some("0.1.16".into()),
    };
    let key_d = CapabilityKey {
        binary_id: "bin-1".into(),
        base_dir: Some("/tmp/a".into()),
        server_version: Some("0.1.17".into()),
    };

    let mut caps = EnvironmentCapabilities::local_unknown("local");
    caps.cli_version = Some("0.1.18-nightly".into());
    caps.server_version = Some("0.1.16".into());
    caps.version_mismatch = true;
    caps.usage.limits = CapabilitySource::LocalCli;
    caps.key = Some(key_a.clone());

    cache.insert("local", key_a.clone(), caps.clone());

    assert_eq!(cache.get("local", &key_a), Some(&caps));
    // Never share across env_id.
    assert_eq!(cache.get("remote-1", &key_a), None);
    // Changing base_dir, binary_id, or server_version misses the cache.
    assert_eq!(cache.get("local", &key_b), None);
    assert_eq!(cache.get("local", &key_c), None);
    assert_eq!(cache.get("local", &key_d), None);

    cache.invalidate_env("local");
    assert_eq!(cache.get("local", &key_a), None);
    assert_eq!(cache.latest_for_env("local"), None);
}

#[test]
fn remote_capabilities_mark_all_local_cli_features_unsupported() {
    let caps = EnvironmentCapabilities::unsupported_remote("vps", "remote read-only");
    assert_eq!(caps.env_id, "vps");
    assert!(!caps.usage.limits.is_available());
    assert!(!caps.usage.tokens.is_available());
    assert!(!caps.usage.cost.is_available());
    assert!(!caps.projects.rename.is_available());
    assert!(!caps.projects.remove.is_available());
    assert!(!caps.workflows.list.is_available());
    assert!(!caps.workflows.show.is_available());
    assert!(!caps.workflows.questions.is_available());
    assert!(!caps.desktop.browser_open.is_available());
    assert!(!caps.desktop.settings_read.is_available());
    assert!(!caps.remote.tls_transport.is_available());
    assert!(!caps.remote.writes_enabled.is_available());
    assert_eq!(caps.usage.limits.reason(), Some("remote read-only"));
}
