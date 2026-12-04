// SPDX-License-Identifier: MIT OR Apache-2.0
//! THROWAWAY (branch investigate/go-stack-bisect, never merged): a loop over
//! the tsnet node lifecycle the e2e suite goes through, to reproduce the Go
//! runtime crashes seen in the CI `e2e` job.
//!
//! Environment:
//! - `LOOP_SECS`: wall-clock budget of the loop (default 120).
//! - `LOOP_MODE`: `full` (default) starts headscale and the test-server
//!   containers for every cycle and removes them while the node is still up,
//!   the order the e2e harness drops them in; `cheap` keeps them up and only
//!   cycles the node.
//!
//! Prints `LOOP iteration N` per cycle and `LOOP done N` at the end. A Go
//! runtime fatal error aborts the process, so a missing `LOOP done` is the
//! crash signal.

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ghostframe_tsnet::{GhostbridgeConfig, GhostbridgeHandle};

const NETWORK: &str = "ghostframe-e2e";
const HS_PORT: u16 = 18080;
const DOCKER_HOST_IP: &str = "172.17.0.1";

fn docker(args: &[&str]) -> (bool, String) {
    let out = Command::new("docker")
        .args(args)
        .output()
        .expect("run docker");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

fn wait_log(container: &str, needle: &str, secs: u64) {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        let out = Command::new("docker")
            .args(["logs", container])
            .output()
            .expect("docker logs");
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        if all.contains(needle) {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    panic!("{container}: {needle:?} not seen in {secs}s");
}

fn json_field(json: &str, key: &str) -> Option<String> {
    // Tiny extractor: `"key": "value"` or `"key": 123`, first occurrence.
    let i = json.find(&format!("\"{key}\""))?;
    let rest = &json[i + key.len() + 2..];
    let rest = rest.trim_start().strip_prefix(':')?.trim_start();
    let end = rest.find([',', '}', '\n'])?;
    Some(rest[..end].trim().trim_matches('"').to_string())
}

fn preauth_key() -> String {
    let _ = docker(&[
        "exec",
        "headscale",
        "headscale",
        "users",
        "create",
        "ghostframe",
    ]);
    let (_, users) = docker(&[
        "exec",
        "headscale",
        "headscale",
        "users",
        "list",
        "--output",
        "json",
    ]);
    let id = json_field(&users, "id").expect("user id");
    let (ok, out) = docker(&[
        "exec",
        "headscale",
        "headscale",
        "preauthkeys",
        "create",
        "--user",
        &id,
        "--reusable",
        "--expiration",
        "1h",
        "--output",
        "json",
    ]);
    assert!(ok, "preauthkeys create failed: {out}");
    json_field(&out, "key").expect("key")
}

struct Pair {
    key: String,
}

fn start_containers(cert: &str, key: &str) -> Pair {
    let _ = docker(&["network", "create", NETWORK]);
    let hs_url = format!("http://{DOCKER_HOST_IP}:{HS_PORT}");
    let (ok, out) = docker(&[
        "run",
        "-d",
        "--name",
        "headscale",
        "--network",
        NETWORK,
        "-p",
        &format!("{HS_PORT}:8080"),
        "-e",
        &format!("HS_SERVER_URL={hs_url}"),
        "ghostframe/test-headscale:latest",
    ]);
    assert!(ok, "start headscale: {out}");
    wait_log("headscale", "listening and serving HTTP", 120);
    let server_key = preauth_key();
    let client_key = preauth_key();
    let (ok, out) = docker(&[
        "run",
        "-d",
        "--name",
        "ghostframe-server",
        "--network",
        NETWORK,
        "-e",
        &format!("TS_AUTHKEY={server_key}"),
        "-e",
        "TS_CONTROL_URL=http://headscale:8080",
        "-e",
        "TEST_PATTERN=--solid-red --spinner",
        "-e",
        &format!("GHOSTFRAME_WEB_TLS_CERT_PEM={cert}"),
        "-e",
        &format!("GHOSTFRAME_WEB_TLS_KEY_PEM={key}"),
        "-e",
        "GHOSTFRAME_WEB_ORIGINS=https://127.0.0.1:*",
        "ghostframe/test-server:latest",
    ]);
    assert!(ok, "start server: {out}");
    wait_log("ghostframe-server", "QUIC server ready", 120);
    Pair { key: client_key }
}

fn remove_containers_detached() -> std::process::Child {
    Command::new("docker")
        .args(["rm", "-f", "ghostframe-server", "headscale"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn docker rm")
}

fn self_signed() -> (String, String) {
    let dir = std::env::temp_dir().join(format!("gf-bisect-cert-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (c, k) = (dir.join("c.pem"), dir.join("k.pem"));
    let st = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=localhost",
            "-addext",
            "subjectAltName=DNS:localhost,IP:127.0.0.1",
            "-keyout",
        ])
        .arg(&k)
        .arg("-out")
        .arg(&c)
        .stderr(Stdio::null())
        .status()
        .expect("openssl");
    assert!(st.success());
    (
        std::fs::read_to_string(c).unwrap(),
        std::fs::read_to_string(k).unwrap(),
    )
}

fn one_cycle(i: u64, client_key: String) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let state_dir = format!("/tmp/ghostframe-bisect-client-{}", std::process::id());
    let full = std::env::var("LOOP_MODE").as_deref() != Ok("cheap");
    rt.block_on(async move {
        let node = GhostbridgeHandle::connect(&GhostbridgeConfig {
            hostname: "e2e-test-client".into(),
            authkey: client_key,
            state_dir,
            control_url: format!("http://127.0.0.1:{HS_PORT}"),
            quiet: false,
            non_interactive: false,
            redact_auth_urls: false,
        })
        .unwrap();
        node.up().unwrap();
        let conn = node.dial_udp("ghostframe-server:443").unwrap();
        let mut s = std::os::unix::net::UnixStream::from(conn_into_owned(conn));
        let _ = s.write_all(&[
            0, 0, 0, 40, 0, 0, 0, 20, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17,
            18, 19, 20, 1, 187, 49, 48, 48, 46, 54, 52, 46, 48, 46, 49, 0,
        ]);
        tokio::time::sleep(Duration::from_millis(1500 + (i * 137) % 1500)).await;
        // The e2e harness drops its containers while the node is still up;
        // the node sees its control plane and DERP vanish, then closes.
        let rm = if full {
            Some(remove_containers_detached())
        } else {
            None
        };
        tokio::time::sleep(Duration::from_millis(300 + (i * 61) % 900)).await;
        drop(s);
        drop(node);
        if let Some(mut rm) = rm {
            let _ = rm.wait();
        }
    });
    drop(rt);
}

fn conn_into_owned(conn: ghostframe_tsnet::UdpPacketConn) -> std::os::fd::OwnedFd {
    use std::os::fd::FromRawFd;
    // SAFETY: `into_raw_fd` hands over a fresh descriptor nothing else owns.
    unsafe { std::os::fd::OwnedFd::from_raw_fd(conn.into_raw_fd()) }
}

#[test]
fn node_lifecycle_loop() {
    let secs: u64 = std::env::var("LOOP_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(120);
    let full = std::env::var("LOOP_MODE").as_deref() != Ok("cheap");
    let (cert, key) = self_signed();
    let end = Instant::now() + Duration::from_secs(secs);
    let mut n = 0u64;
    let mut pair = if full {
        None
    } else {
        Some(start_containers(&cert, &key))
    };
    while Instant::now() < end {
        let p = match pair.take() {
            Some(p) => p,
            None => {
                let _ = remove_containers_detached().wait();
                start_containers(&cert, &key)
            }
        };
        let k = p.key.clone();
        if !full {
            pair = Some(p);
        }
        one_cycle(n, k);
        n += 1;
        println!("LOOP iteration {n}");
    }
    let _ = remove_containers_detached().wait();
    println!("LOOP done {n}");
}
