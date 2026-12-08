// SPDX-License-Identifier: AGPL-3.0-or-later
use std::process::Stdio;

use anyhow::{Context, Result, anyhow};
use ghostframe_lib::harness_api::{GhostbridgeConfig, GhostbridgeHandle, UdpPacketConn};

pub const NETWORK_NAME: &str = "ghostframe-e2e";

/// Create a headscale preauth key for the given user. Idempotent — if the
/// user already exists the `users create` error is ignored.
///
/// Headscale 0.28 requires `--user <numeric_id>` (not name) for preauthkeys.
/// So we create the user by name, then look up its numeric ID via `users list`,
/// and pass that ID to `preauthkeys create`.
pub async fn create_preauth_key(container_name: &str, user: &str) -> Result<String> {
    // Idempotent: ignore "user already exists" error.
    let _ = tokio::process::Command::new("docker")
        .args(["exec", container_name, "headscale", "users", "create", user])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await?;

    // Look up the numeric user ID — headscale 0.28 requires it for preauthkeys.
    let list_out = tokio::process::Command::new("docker")
        .args([
            "exec",
            container_name,
            "headscale",
            "users",
            "list",
            "--output",
            "json",
        ])
        .output()
        .await
        .context("running headscale users list")?;
    let users: serde_json::Value = serde_json::from_slice(&list_out.stdout)?;
    let user_id = users
        .as_array()
        .and_then(|arr| arr.iter().find(|u| u["name"].as_str() == Some(user)))
        .and_then(|u| u["id"].as_u64())
        .ok_or_else(|| anyhow!("user {user} not found in headscale users list"))?;

    let out = tokio::process::Command::new("docker")
        .args([
            "exec",
            container_name,
            "headscale",
            "preauthkeys",
            "create",
            "--user",
            &user_id.to_string(),
            "--reusable",
            "--expiration",
            "1h",
            "--output",
            "json",
        ])
        .output()
        .await
        .context("running headscale preauthkeys create")?;
    if !out.status.success() {
        return Err(anyhow!(
            "preauthkeys create failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    v.get("key")
        .and_then(|k| k.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| {
            anyhow!(
                "no `key` field in preauthkey JSON: {}",
                String::from_utf8_lossy(&out.stdout)
            )
        })
}

/// Create the headscale user if it does not exist yet (the "already exists"
/// error is ignored).
async fn ensure_user(container_name: &str, user: &str) -> Result<()> {
    let out = tokio::process::Command::new("docker")
        .args(["exec", container_name, "headscale", "users", "create", user])
        .output()
        .await
        .context("running headscale users create")?;
    let msg = String::from_utf8_lossy(&out.stderr).to_lowercase()
        + &String::from_utf8_lossy(&out.stdout).to_lowercase();
    if !out.status.success() && !msg.contains("exist") && !msg.contains("unique") {
        return Err(anyhow!("headscale users create {user} failed: {msg}"));
    }
    Ok(())
}

/// The registration id in a headscale sign-in URL
/// (`http://headscale:8080/register/<id>`), from the last one in `logs`.
pub fn register_id_in(logs: &str) -> Option<String> {
    let rest = logs
        .rsplit("/register/")
        .next()
        .filter(|_| logs.contains("/register/"))?;
    let id: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    (!id.is_empty()).then_some(id)
}

/// Register the server node the way a person does: wait for
/// `ghostframe-server login` in `server_container` to print its sign-in URL,
/// then approve that registration id for `user` on headscale (what a person
/// does by opening the URL and signing in). Headscale 0.29 spells it
/// `headscale auth register --auth-id <id> --user <user>`; `nodes register`
/// is deprecated. There is no key anywhere on this path: the server refuses
/// `TS_AUTHKEY`.
pub async fn register_server_node(
    headscale_container: &str,
    server_container: &str,
    user: &str,
    timeout: std::time::Duration,
) -> Result<()> {
    ensure_user(headscale_container, user).await?;
    let deadline = tokio::time::Instant::now() + timeout;
    let id = loop {
        // The container does not exist until the harness creates it: an
        // error from `docker logs` is "not yet".
        if let Ok(out) = tokio::process::Command::new("docker")
            .args(["logs", server_container])
            .output()
            .await
        {
            let both = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if let Some(id) = register_id_in(&both) {
                break id;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!(
                "{server_container} printed no sign-in URL within {timeout:?}"
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    };
    let out = tokio::process::Command::new("docker")
        .args([
            "exec",
            headscale_container,
            "headscale",
            "auth",
            "register",
            "--auth-id",
            &id,
            "--user",
            user,
        ])
        .output()
        .await
        .context("running headscale auth register")?;
    if !out.status.success() {
        return Err(anyhow!(
            "headscale auth register failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(())
}

/// Start the server container (`start` resolves when its readiness message
/// appears) while registering its node interactively under `user`: the
/// container's `login` blocks until someone approves it, so the two must run
/// together.
pub async fn start_server_and_register<T, E>(
    start: impl Future<Output = std::result::Result<T, E>>,
    server_container: &str,
    user: &str,
) -> Result<T>
where
    E: std::error::Error + Send + Sync + 'static,
{
    let register = register_server_node(
        "headscale",
        server_container,
        user,
        std::time::Duration::from_secs(120),
    );
    // try_join: whichever fails first ends the wait, rather than leaving the
    // other to run out its timeout.
    let (started, ()) =
        tokio::try_join!(async { start.await.map_err(anyhow::Error::from) }, register)?;
    Ok(started)
}

/// A tsnet node running inside the test process. Joins the test headscale
/// tailnet via ghostbridge so the test can dial the server container directly
/// over the tailnet.
pub struct TestNode {
    handle: std::sync::Arc<GhostbridgeHandle>,
}

impl TestNode {
    pub async fn join(authkey: String, control_url: String) -> Result<Self> {
        // Before the first goroutine of the node runs: a SIGCHLD handled on a
        // goroutine stack corrupts the stack below it.
        crate::harness::signals::sigchld_on_alternate_stack()?;
        let handle = GhostbridgeHandle::connect(&GhostbridgeConfig {
            hostname: "e2e-test-client".into(),
            authkey,
            state_dir: format!("/tmp/ghostframe-e2e-client-{}", std::process::id()),
            control_url,
            quiet: false,
            non_interactive: false,
            redact_auth_urls: false,
        })?;
        handle.up()?;
        Ok(Self {
            handle: std::sync::Arc::new(handle),
        })
    }

    /// Share this node with something that would otherwise stand up its own.
    ///
    /// Running two `tsnet.Server` instances in one process was observed not
    /// to converge a working peer datapath here -- both nodes log in to the
    /// control plane and reach `Running`, but the WireGuard datapath never
    /// comes up and every dial hangs. Tests that need a tailnet-attached
    /// client (e.g. `ghostframe-client-native`'s) should reuse this node via
    /// `Client::attach_bridge` rather than creating a second one.
    pub fn bridge(&self) -> std::sync::Arc<GhostbridgeHandle> {
        std::sync::Arc::clone(&self.handle)
    }

    pub fn dial(&self, remote: &str) -> Result<UdpPacketConn> {
        Ok(self.handle.dial_udp(remote)?)
    }

    pub fn dial_tcp(&self, remote: &str) -> Result<std::os::unix::net::UnixStream> {
        Ok(self.handle.dial_tcp(remote)?)
    }
}

/// Run `docker exec [-e <env>...] <container> <args...>` against an
/// already-running container, and return `(stdout, stderr, exit_code)`.
///
/// Uses `tokio::process::Command` (no shell — args are passed directly to
/// `execve`). Pass environment variables as `("KEY", "value")` tuples —
/// useful for invoking X11 client tools that need `DISPLAY=:99`.
pub async fn docker_run_in_container(
    container: &str,
    env: &[(&str, &str)],
    args: &[&str],
) -> Result<(String, String, i32)> {
    let mut cmd = tokio::process::Command::new("docker");
    cmd.arg("exec");
    for (k, v) in env {
        cmd.arg("-e").arg(format!("{k}={v}"));
    }
    cmd.arg(container).args(args);
    let out = cmd.output().await.context("running docker exec")?;
    Ok((
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.code().unwrap_or(-1),
    ))
}

#[cfg(test)]
mod register_tests {
    use super::register_id_in;

    #[test]
    fn the_id_is_read_from_the_printed_url() {
        let logs = "waiting\nTo authorise this node, open:\n\n    http://headscale:8080/register/AbC-12_x\n\nIf your tailnet";
        assert_eq!(register_id_in(logs).as_deref(), Some("AbC-12_x"));
        assert_eq!(register_id_in("no url here"), None);
        // A restarted login prints a new URL: the last one is the live one.
        assert_eq!(
            register_id_in("http://h/register/old1\nhttp://h/register/new2\n").as_deref(),
            Some("new2")
        );
        assert_eq!(register_id_in("http://h/register/"), None);
    }
}
