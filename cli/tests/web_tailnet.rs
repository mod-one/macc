//! Exercise the real CLI without publishing a route on the developer's tailnet.
#![cfg(unix)]
use std::{fs, net::TcpListener, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn tailnet_keeps_existing_route_and_uses_a_free_backend() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = dir.path();
    fs::create_dir(fixture.join(".macc")).unwrap();
    fs::write(fixture.join(".macc/macc.yaml"), "tools:\n  enabled: []\n").unwrap();
    let fake = fixture.join("tailscale");
    fs::write(&fake, r#"#!/bin/sh
case "$*" in
  'status --json') echo '{"BackendState":"Running","Self":{"DNSName":"fixture.example.ts.net."}}' ;;
  'serve status --json') echo '{"TCP":{"443":{"HTTPS":true}},"Web":{"fixture.example.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8000"}}}}}' ;;
  'serve --https=8443 http://127.0.0.1:'*) echo "$3" > backend; exit 42 ;;
  *) echo "Unexpected Tailscale operation: $*" >&2; exit 9 ;;
esac
"#).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
    let held = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = held.local_addr().unwrap().port();
    let path = std::env::join_paths(
        std::iter::once(fixture.to_owned())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_macc"))
        .current_dir(fixture)
        .env("PATH", path)
        .env(
            "MACC_WEB_ACCESS_TOKEN",
            "test-credential-00000000000000000000",
        )
        .args(["web", "--tailscale", "--port", &port.to_string()])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("42"), "{stderr}");
    let backend = fs::read_to_string(fixture.join("backend")).unwrap();
    assert!(backend.starts_with("http://127.0.0.1:"));
    assert_ne!(backend.trim(), format!("http://127.0.0.1:{port}"));
}
