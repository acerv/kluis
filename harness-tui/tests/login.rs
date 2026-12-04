// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Andrea Cervesato <andrea.cervesato@linux.dev>

mod common;

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use common::{kl, stderr, stdout};

/// Run the harness with `home` as `$HOME` and no input.
fn run_cli(home: &Path, args: &[&str]) -> Output {
    kl(home)
        .args(args)
        .env_remove("ANTHROPIC_API_KEY")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// Save an Anthropic login in `home` with `mode` permissions.
fn write_login(home: &Path, mode: u32) -> PathBuf {
    let dir = home.join(".kluis");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("oauth.toml");
    std::fs::write(&path, "[anthropic]\naccess_token = \"at\"\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    path
}

#[test]
fn login_prints_page_and_needs_code() {
    let home = tempfile::tempdir().unwrap();
    let out = run_cli(home.path(), &["--login", "anthropic"]);
    assert!(!out.status.success());
    assert!(
        stdout(&out).contains("https://claude.ai/oauth/authorize?"),
        "{}",
        stdout(&out)
    );
    assert!(stderr(&out).contains("login cancelled"), "{}", stderr(&out));
    assert!(!home.path().join(".kluis/oauth.toml").exists());
}

#[test]
fn google_login_uses_the_client_of_auth_toml() {
    let home = tempfile::tempdir().unwrap();
    let out = run_cli(home.path(), &["--login", "google"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("`client_id` under [google]"),
        "{}",
        stderr(&out)
    );

    let dir = home.path().join(".kluis");
    std::fs::create_dir_all(&dir).unwrap();
    let auth = dir.join("auth.toml");
    std::fs::write(&auth, "[google]\nclient_id = \"my-client\"\n").unwrap();
    std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o600)).unwrap();
    // It waits for a browser nobody opens: the page is all there is to see.
    let mut child = kl(home.path())
        .args(["--login", "google"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let page = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .find(|line| line.starts_with("https://"));
    child.kill().unwrap();
    child.wait().unwrap();
    let page = page.expect("a page to open");
    assert!(
        page.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"),
        "{page}"
    );
    assert!(page.contains("client_id=my-client&"), "{page}");
    assert!(page.contains("oauth2callback"), "{page}");
    assert!(!dir.join("oauth.toml").exists());
}

#[test]
fn login_rejects_unknown_provider_and_prompt() {
    let home = tempfile::tempdir().unwrap();
    let out = run_cli(home.path(), &["--login", "nope"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("unknown login provider"),
        "{}",
        stderr(&out)
    );

    let out = run_cli(home.path(), &["--login", "anthropic", "hello"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("cannot be used"), "{}", stderr(&out));
}

#[test]
fn logout_removes_login() {
    let home = tempfile::tempdir().unwrap();
    let out = run_cli(home.path(), &["--logout", "anthropic"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("Not logged in to anthropic"));

    let path = write_login(home.path(), 0o600);
    let out = run_cli(home.path(), &["--logout", "anthropic"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("Logged out of anthropic"));
    assert!(!path.exists());
}

#[test]
fn open_login_file_is_rejected() {
    let home = tempfile::tempdir().unwrap();
    write_login(home.path(), 0o644);
    let out = run_cli(home.path(), &["--no-sandbox"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("chmod 600"), "{}", stderr(&out));
}
