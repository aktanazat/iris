use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::Value;
use url::Url;

#[test]
fn json_batch_reports_success_and_failure_on_stdout() {
    let temp = std::env::temp_dir().join(format!("iris-json-batch-{}", std::process::id()));
    std::fs::create_dir_all(&temp).unwrap();

    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/precise-capture.html")
        .canonicalize()
        .unwrap();
    let success_url = Url::from_file_path(&fixture).unwrap();
    let mut missing_url = success_url.clone();
    missing_url.set_query(Some("missing=1"));

    let output = Command::new(env!("CARGO_BIN_EXE_iris"))
        .current_dir(&temp)
        .env("IRIS_WARM_STATE", temp.join("warm.json"))
        .env("IRIS_WARM_TTL_SECS", "2")
        .args([
            "--selector",
            ".capture-target",
            "--padding",
            "8",
            "--scale",
            "1",
            "--jobs",
            "2",
            "--timeout",
            "30",
            "--json",
            "-o",
            "shots",
            success_url.as_str(),
            missing_url.as_str(),
        ])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(
        output.stderr.is_empty(),
        "JSON capture errors must not leak to stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).unwrap();
    let reports: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(reports.len(), 2);

    let success = reports
        .iter()
        .find(|report| report["status"] == "ok")
        .unwrap_or_else(|| panic!("no successful capture in reports: {stdout}"));
    let failure = reports
        .iter()
        .find(|report| report["status"] == "error")
        .unwrap_or_else(|| panic!("no failed capture in reports: {stdout}"));

    assert_eq!(success["mode"], "element");
    assert_eq!(success["selector"], ".capture-target");
    assert_eq!(success["padding"], 8);
    assert!(success["output"].as_str().unwrap().starts_with('/'));
    assert!(std::path::Path::new(success["output"].as_str().unwrap()).exists());

    assert_eq!(failure["mode"], "element");
    assert_eq!(failure["selector"], ".capture-target");
    assert_eq!(failure["padding"], 8);
    assert!(failure["output"].as_str().unwrap().starts_with('/'));

    if let Ok(raw) = std::fs::read_to_string(temp.join("warm.json"))
        && let Ok(state) = serde_json::from_str::<Value>(&raw)
        && let Some(pid) = state["pid"].as_u64()
    {
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
        std::thread::sleep(Duration::from_millis(250));
    }
    let _ = std::fs::remove_dir_all(temp);
}

#[test]
fn cli_warm_daemon_accelerates_repeat_captures_and_expires_cleanly() {
    let temp = std::env::temp_dir().join(format!("iris-warm-cli-{}", std::process::id()));
    std::fs::create_dir_all(&temp).unwrap();
    let warm_state = temp.join("warm.json");
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/precise-capture.html")
        .canonicalize()
        .unwrap();
    let url = Url::from_file_path(&fixture).unwrap();

    let run_shot = |out_name: &str| -> Value {
        let out_path = temp.join(out_name);
        let output = Command::new(env!("CARGO_BIN_EXE_iris"))
            .env("IRIS_WARM_STATE", &warm_state)
            .env("IRIS_WARM_TTL_SECS", "3")
            .args([
                "--size",
                "320x240",
                "--scale",
                "1",
                "--json",
                "-o",
                out_path.to_str().unwrap(),
                url.as_str(),
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };

    let first = run_shot("first.png");
    let state_1: Value =
        serde_json::from_str(&std::fs::read_to_string(&warm_state).unwrap()).unwrap();
    let daemon_pid = state_1["pid"].as_u64().unwrap();

    let second = run_shot("second.png");
    let state_2: Value =
        serde_json::from_str(&std::fs::read_to_string(&warm_state).unwrap()).unwrap();
    assert_eq!(state_2["pid"].as_u64().unwrap(), daemon_pid);
    assert!(
        second["timings"]["setup_ms"].as_u64().unwrap() < 250,
        "warm shot setup_ms should be <250ms, got {}",
        second["timings"]["setup_ms"]
    );
    assert_eq!(first["css_width"], 320);
    assert_eq!(second["css_width"], 320);

    // Wait for the 3s TTL + 2s poll loop to expire and verify the daemon removes warm.json and exits.
    let deadline = Instant::now() + Duration::from_secs(8);
    while warm_state.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(150));
    }
    assert!(
        !warm_state.exists(),
        "warm daemon did not clean up warm.json after TTL"
    );
    let _ = std::fs::remove_dir_all(temp);
}

#[test]
fn mcp_stdio_returns_an_inline_capture() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/precise-capture.html")
        .canonicalize()
        .unwrap();
    let url = Url::from_file_path(fixture).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_iris"))
        .env("IRIS_NO_SHARED_HELIUM", "1")
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (sender, receiver) = channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            sender.send(line.unwrap()).unwrap();
        }
    });
    let mut stdin = child.stdin.take().unwrap();

    send_message(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "iris-test", "version": "0.0.0" }
            }
        }),
    );
    let initialized = receive_response(&receiver, 1, Duration::from_secs(5));
    assert_eq!(initialized["result"]["serverInfo"]["name"], "iris");

    send_message(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    );

    send_message(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "capture",
                "arguments": {
                    "url": url.as_str(),
                    "selector": ".capture-target",
                    "padding": 10,
                    "size": "320x240",
                    "scale": 1
                }
            }
        }),
    );
    let captured = receive_response(&receiver, 3, Duration::from_secs(35));
    let result = &captured["result"];
    assert_eq!(result["isError"], false, "{captured}");
    assert_eq!(result["structuredContent"]["status"], "ok");
    assert_eq!(result["structuredContent"]["css_width"], 141);
    assert_eq!(result["structuredContent"]["css_height"], 81);
    assert!(result["structuredContent"].get("output").is_none());
    let image = result["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|content| content["type"] == "image")
        .unwrap();
    assert_eq!(image["mimeType"], "image/webp");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(image["data"].as_str().unwrap())
        .unwrap();
    let decoded = image::load_from_memory(&bytes).expect("decode inline WebP");
    assert_eq!((decoded.width(), decoded.height()), (141, 81));

    drop(stdin);
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("Iris MCP server did not exit after stdin closed");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success());
    reader.join().unwrap();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(
        stderr.is_empty(),
        "MCP diagnostics leaked to stderr: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn mcp_sigterm_closes_chrome_and_removes_its_profile() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/precise-capture.html")
        .canonicalize()
        .unwrap();
    let url = Url::from_file_path(fixture).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_iris"))
        .env("IRIS_NO_SHARED_HELIUM", "1")
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let profile_marker = format!("iris-chrome-{}-0", child.id());
    let profile = std::env::temp_dir().join(&profile_marker);
    let stdout = child.stdout.take().unwrap();
    let (sender, receiver) = channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            sender.send(line.unwrap()).unwrap();
        }
    });
    let mut stdin = child.stdin.take().unwrap();

    send_message(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "iris-signal-test", "version": "0.0.0" }
            }
        }),
    );
    receive_response(&receiver, 1, Duration::from_secs(5));
    send_message(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    );
    send_message(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "capture",
                "arguments": {
                    "url": url.as_str(),
                    "selector": ".capture-target",
                    "size": "320x240",
                    "scale": 1,
                    "timeout_seconds": 30
                }
            }
        }),
    );
    let captured = receive_response(&receiver, 2, Duration::from_secs(35));
    assert_eq!(captured["result"]["isError"], false, "{captured}");

    let signal = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(signal.success());

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut timed_out = false;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            let _ = child.kill();
            break child.wait().unwrap();
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    drop(stdin);
    let cleanup_deadline = Instant::now() + Duration::from_secs(5);
    let leftovers = loop {
        let processes = matching_processes(&profile_marker);
        if processes.is_empty() && !profile.exists() {
            break processes;
        }
        if Instant::now() >= cleanup_deadline {
            break processes;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let profile_left = profile.exists();

    // A red run still cleans up the exact test-owned Chrome tree.
    for pid in &leftovers {
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    std::thread::sleep(Duration::from_millis(500));
    let _ = std::fs::remove_dir_all(&profile);
    reader.join().unwrap();

    assert!(
        !timed_out && status.success() && leftovers.is_empty() && !profile_left,
        "SIGTERM cleanup failed: timed_out={timed_out}, status={status}, Chrome PIDs={leftovers:?}, profile_exists={profile_left}"
    );
}

fn send_message(stdin: &mut impl Write, message: Value) {
    writeln!(stdin, "{}", serde_json::to_string(&message).unwrap()).unwrap();
    stdin.flush().unwrap();
}

fn receive_response(receiver: &Receiver<String>, id: u64, timeout: Duration) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let line = receiver
            .recv_timeout(remaining)
            .unwrap_or_else(|_| panic!("timed out waiting for MCP response id {id}"));
        let message: Value = serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("MCP stdout was not JSON: {error}: {line}"));
        if message["id"] == id {
            return message;
        }
    }
}

#[cfg(unix)]
fn matching_processes(marker: &str) -> Vec<u32> {
    let output = Command::new("ps")
        .args(["ax", "-o", "pid=,command="])
        .output()
        .unwrap();
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter(|line| line.contains(marker))
        .filter_map(|line| line.split_whitespace().next()?.parse().ok())
        .collect()
}

#[test]
fn cli_agent_preset_outputs_webp_json_and_zero_shift_gate_enforces_cls() {
    let temp = std::env::temp_dir().join(format!("iris-agent-cls-{}", std::process::id()));
    std::fs::create_dir_all(&temp).unwrap();
    let shift_page = temp.join("shift.html");
    std::fs::write(
        &shift_page,
        r#"<!doctype html><html><body style="margin:0">
          <div id="top"></div>
          <h1 id="hero" style="margin:0;height:60px">Hero Heading</h1>
          <script>
            window.addEventListener('load', () => {
              requestAnimationFrame(() => requestAnimationFrame(() => {
                setTimeout(() => {
                  const b = document.createElement('div');
                  b.style.height = '180px';
                  document.getElementById('top').appendChild(b);
                }, 40);
              }));
            });
          </script>
        </body></html>"#,
    )
    .unwrap();
    let url = Url::from_file_path(&shift_page).unwrap();
    let out = temp.join("shift.webp");
    let output = Command::new(env!("CARGO_BIN_EXE_iris"))
        .env("IRIS_NO_SHARED_HELIUM", "1")
        .args([
            "--cold",
            "--agent",
            "--assert-zero-shift",
            "--wait",
            "300",
            "--size",
            "400x300",
            "--scale",
            "1",
            "-o",
            out.to_str().unwrap(),
            url.as_str(),
        ])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "expected --assert-zero-shift to fail on shifting page; stdout={}",
        String::from_utf8_lossy(&output.stdout)
    );
    let report: Value = serde_json::from_slice(&output.stdout).expect("json report on stdout");
    assert_eq!(report["format"], "webp");
    assert!(
        report["cls"].as_f64().unwrap_or(0.0) > 0.0,
        "expected cls > 0, got {report}"
    );
    assert!(
        report["max_shift_px"].as_f64().unwrap_or(0.0) > 0.0,
        "expected max_shift_px > 0, got {report}"
    );
    assert!(
        !report["landmarks"].as_array().unwrap_or(&vec![]).is_empty(),
        "expected landmark geometry manifest, got {report}"
    );
    let _ = std::fs::remove_dir_all(&temp);
}
