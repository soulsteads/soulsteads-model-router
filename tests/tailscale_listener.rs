//! Exercise the built Router's no-listen, read-only Tailscale preflight.
use std::process::Command;

#[test]
fn tailscale_mode_is_explicit_and_offline_config_does_not_need_the_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("fixture.key");
    std::fs::write(&key, "fixture-router-test-key-value\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let policy = dir.path().join("policy.yaml");
    let write = |address: &str| {
        std::fs::write(
            &policy,
            format!(
                "bind: {address}\nlistener_mode: tailscale\nport: 47321\ncredentials:\n  - {{name: fixture, key_file: {}, aliases: [fixture], class: test}}\nroutes:\n  - {{name: fixture, kind: local, base_url: 'http://127.0.0.1:11/v1', model: fixture, safe_concurrency: 1, context_limit: 1024, adapter_version: fixture, capabilities: [text], enabled: true}}\naliases:\n  fixture: {{context_limit: 1024, capabilities: [text], routes: [{{route: fixture, priority: 1}}]}}\n",
                key.display()
            ),
        )
        .unwrap();
    };
    let run = |flag: &str| {
        Command::new(env!("CARGO_BIN_EXE_soulsteads-router"))
            .args([flag, policy.to_str().unwrap()])
            .output()
            .unwrap()
    };
    write("100.127.255.254");
    let offline = run("--check-config");
    assert!(
        offline.status.success(),
        "{}",
        String::from_utf8_lossy(&offline.stderr)
    );
    for address in ["127.0.0.1", "0.0.0.0", "192.168.0.10"] {
        write(address);
        let refused = run("--check-listener");
        assert!(!refused.status.success() && refused.stdout.is_empty());
        assert!(String::from_utf8_lossy(&refused.stderr).contains("Tailscale mode requires"));
    }
}
