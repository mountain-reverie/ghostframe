// SPDX-License-Identifier: AGPL-3.0-or-later
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use ghostframe_e2e::harness::browser::{ChromiumDisplayMode, ChromiumLaunch};
use ghostframe_e2e::harness::{
    BrowserSession as _, ChromiumSession, E2eServerSetup, E2eServerSpec, read_server_logs_stripped,
    setup_e2e_server, wait_for_frames,
};

struct Setup {
    server: E2eServerSetup,
    browser: ChromiumSession,
}

async fn setup_resize(
    extra_env: &[(&str, &str)],
    viewport: (u32, u32),
    negotiate: bool,
) -> Result<Setup> {
    let server = setup_e2e_server(E2eServerSpec {
        test_pattern_args: "--solid-red",
        extra_env,
        gpu: false,
        webgpu: true,
        url_query_extra: if negotiate { "&noresize=0" } else { "" },
    })
    .await?;
    let guard = server
        .xvfb
        .as_ref()
        .ok_or_else(|| anyhow!("webgpu setup needs weston"))?;
    let profile = std::env::temp_dir().join(format!(
        "ghostframe-display-resize-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let mut browser = ChromiumSession::new(ChromiumLaunch {
        mode: ChromiumDisplayMode::Headed {
            display: guard.display.clone(),
            xdg_runtime_dir: guard.runtime_dir().to_string_lossy().into_owned(),
            enable_webgpu: true,
        },
        spki_b64: server.e2e_cert.spki_b64.clone(),
        user_data_dir: profile,
    })
    .await?;
    browser.new_page("about:blank").await?;
    browser.set_viewport_size(viewport.0, viewport.1).await?;
    browser.goto(&server.page_url).await?;
    wait_for_frames(&mut browser, Duration::from_secs(30)).await?;
    Ok(Setup { server, browser })
}

async fn geometry(browser: &mut ChromiumSession) -> Result<serde_json::Value> {
    browser
        .evaluate(
            r#"(() => {
                const c = document.getElementById('canvas');
                const r = c.getBoundingClientRect();
                return {
                    innerW: window.innerWidth, innerH: window.innerHeight,
                    dpr: window.devicePixelRatio,
                    backingW: c.width, backingH: c.height,
                    left: r.left, top: r.top, width: r.width, height: r.height
                };
            })()"#,
        )
        .await
        .context("read canvas geometry")
}

fn num(g: &serde_json::Value, key: &str) -> f64 {
    g.get(key)
        .and_then(|v| v.as_f64())
        .unwrap_or_else(|| panic!("missing {key}: {g:?}"))
}

fn assert_rect(g: &serde_json::Value, left: f64, top: f64, width: f64, height: f64) {
    let close = |a: f64, b: f64| (a - b).abs() < 1.5;
    assert!(close(num(g, "left"), left), "left {g:?}");
    assert!(close(num(g, "top"), top), "top {g:?}");
    assert!(close(num(g, "width"), width), "width {g:?}");
    assert!(close(num(g, "height"), height), "height {g:?}");
}

/// Wait for the browser's resize event to reach the page and the client to
/// reflow the canvas to `want` (left, top, width, height). The CDP
/// `setDeviceMetricsOverride` response returns before the page's `resize`
/// listener has run.
async fn wait_for_rect(
    browser: &mut ChromiumSession,
    want: (f64, f64, f64, f64),
    timeout: Duration,
) -> Result<serde_json::Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let g = geometry(browser).await?;
        let close = |key: &str, b: f64| (num(&g, key) - b).abs() < 1.5;
        if close("left", want.0)
            && close("top", want.1)
            && close("width", want.2)
            && close("height", want.3)
        {
            return Ok(g);
        }
        if Instant::now() >= deadline {
            return Err(anyhow!("timed out waiting for rect {want:?}, last {g:?}"));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_backing(
    browser: &mut ChromiumSession,
    want: (u32, u32),
    timeout: Duration,
) -> Result<serde_json::Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let g = geometry(browser).await?;
        if (num(&g, "backingW") as u32, num(&g, "backingH") as u32) == want {
            return Ok(g);
        }
        if Instant::now() >= deadline {
            return Err(anyhow!(
                "timed out waiting for backing {want:?}, last {g:?}"
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn applied_modes(logs: &str) -> Vec<(u32, u32)> {
    logs.lines()
        .filter(|l| l.contains("display mode applied"))
        .filter_map(|l| {
            let field = |name: &str| {
                l.split_whitespace()
                    .find_map(|t| t.strip_prefix(name))
                    .and_then(|v| v.trim_matches(',').parse::<u32>().ok())
            };
            Some((field("width=")?, field("height=")?))
        })
        .collect()
}

async fn wait_for_applied(
    container: &str,
    want: (u16, u16),
    min_count: usize,
) -> Result<Vec<(u32, u32)>> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let logs = read_server_logs_stripped(container);
        let modes = applied_modes(&logs);
        if modes.len() >= min_count && modes.last() == Some(&(want.0 as u32, want.1 as u32)) {
            return Ok(modes);
        }
        if Instant::now() >= deadline {
            return Err(anyhow!(
                "timed out waiting for mode {want:?}; applied {modes:?}"
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn initial_layout_centres_an_already_larger_remote() -> Result<()> {
    let mut s = setup_resize(
        &[("XORG_CONF", "/etc/X11/xorg-multi.conf")],
        (800, 500),
        false,
    )
    .await?;
    let g = wait_for_backing(&mut s.browser, (1024, 768), Duration::from_secs(15)).await?;
    assert_rect(&g, 66.667, 0.0, 666.667, 500.0);
    Ok(())
}

#[tokio::test]
async fn initial_layout_centres_a_smaller_remote() -> Result<()> {
    let mut s = setup_resize(&[], (800, 600), false).await?;
    let g = wait_for_backing(&mut s.browser, (640, 480), Duration::from_secs(15)).await?;
    assert_rect(&g, 80.0, 60.0, 640.0, 480.0);
    Ok(())
}

#[tokio::test]
async fn initial_layout_fills_an_exact_match() -> Result<()> {
    let mut s = setup_resize(&[], (640, 480), false).await?;
    let g = wait_for_backing(&mut s.browser, (640, 480), Duration::from_secs(15)).await?;
    assert_rect(&g, 0.0, 0.0, 640.0, 480.0);
    Ok(())
}

#[tokio::test]
async fn initial_load_requests_a_mode_matching_the_viewport() -> Result<()> {
    let mut s = setup_resize(&[], (800, 600), true).await?;
    let g = wait_for_backing(&mut s.browser, (800, 600), Duration::from_secs(15)).await?;
    assert_rect(&g, 0.0, 0.0, 800.0, 600.0);
    Ok(())
}

#[tokio::test]
async fn browser_resize_negotiates_a_new_mode() -> Result<()> {
    let mut s = setup_resize(&[], (640, 480), true).await?;
    wait_for_backing(&mut s.browser, (640, 480), Duration::from_secs(15)).await?;
    s.browser.set_viewport_size(400, 300).await?;
    let small = wait_for_backing(&mut s.browser, (400, 300), Duration::from_secs(15)).await?;
    assert_rect(&small, 0.0, 0.0, 400.0, 300.0);
    s.browser.set_viewport_size(800, 600).await?;
    let large = wait_for_backing(&mut s.browser, (800, 600), Duration::from_secs(15)).await?;
    assert_rect(&large, 0.0, 0.0, 800.0, 600.0);
    Ok(())
}

#[tokio::test]
async fn browser_resize_without_negotiation_refits_immediately() -> Result<()> {
    let mut s = setup_resize(
        &[("XORG_CONF", "/etc/X11/xorg-multi.conf")],
        (800, 500),
        false,
    )
    .await?;
    wait_for_backing(&mut s.browser, (1024, 768), Duration::from_secs(15)).await?;
    s.browser.set_viewport_size(512, 384).await?;
    let small = wait_for_rect(
        &mut s.browser,
        (0.0, 0.0, 512.0, 384.0),
        Duration::from_secs(5),
    )
    .await?;
    assert_rect(&small, 0.0, 0.0, 512.0, 384.0);
    assert_eq!(
        (
            num(&small, "backingW") as u32,
            num(&small, "backingH") as u32
        ),
        (1024, 768)
    );
    s.browser.set_viewport_size(1200, 900).await?;
    let large = wait_for_rect(
        &mut s.browser,
        (88.0, 66.0, 1024.0, 768.0),
        Duration::from_secs(5),
    )
    .await?;
    assert_rect(&large, 88.0, 66.0, 1024.0, 768.0);
    assert_eq!(
        (
            num(&large, "backingW") as u32,
            num(&large, "backingH") as u32
        ),
        (1024, 768)
    );
    Ok(())
}

#[tokio::test]
async fn rapid_resizes_settle_on_the_final_mode() -> Result<()> {
    let mut s = setup_resize(&[], (640, 480), true).await?;
    wait_for_backing(&mut s.browser, (640, 480), Duration::from_secs(15)).await?;
    s.browser.set_viewport_size(500, 400).await?;
    s.browser.set_viewport_size(800, 600).await?;
    let g = wait_for_backing(&mut s.browser, (800, 600), Duration::from_secs(15)).await?;
    assert_rect(&g, 0.0, 0.0, 800.0, 600.0);
    let modes = wait_for_applied(&s.server.server_container_name, (800, 600), 1).await?;
    // The server aligns widths down to a multiple of 8, so the 500x400
    // intermediate would be applied as (496, 400). Every applied entry must
    // be one of the two settled modes (the initial 640x480 request and the
    // final 800x600 request), never an intermediate one.
    assert!(
        modes.iter().all(|m| *m == (640, 480) || *m == (800, 600)),
        "unexpected intermediate mode applied (debounce broken?): {modes:?}"
    );
    assert_eq!(modes.last(), Some(&(800, 600)), "applied modes: {modes:?}");
    Ok(())
}

#[tokio::test]
async fn server_ceiling_keeps_a_centred_framebuffer() -> Result<()> {
    let mut s = setup_resize(
        &[("GHOSTFRAME_MAX_RESOLUTION", "640x480")],
        (640, 480),
        true,
    )
    .await?;
    wait_for_applied(&s.server.server_container_name, (640, 480), 1).await?;
    s.browser.set_viewport_size(800, 600).await?;
    let modes = wait_for_applied(&s.server.server_container_name, (640, 480), 2).await?;
    assert_eq!(modes.last(), Some(&(640, 480)));
    let g = wait_for_backing(&mut s.browser, (640, 480), Duration::from_secs(15)).await?;
    assert_rect(&g, 80.0, 60.0, 640.0, 480.0);
    Ok(())
}
