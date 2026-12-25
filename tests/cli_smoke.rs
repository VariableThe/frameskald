//! Integration tests through the built CLI; only generated video is used.
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_frameskald");

fn verify_video(path: &Path, width: u64, height: u64) {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-show_streams", "-of", "json"])
        .arg(path)
        .output()
        .expect("install ffmpeg/ffprobe for integration QA");
    assert!(output.status.success());
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    let streams = doc["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 1, "never mux an audio stream");
    assert_eq!(streams[0]["codec_name"], "vp8");
    assert_eq!(streams[0]["width"], width);
    assert_eq!(streams[0]["height"], height);
}

#[test]
fn sample_needs_no_display_and_produces_silent_webm() {
    let temp = tempfile::tempdir().unwrap();
    let result = Command::new(BIN)
        .args(["sample", "1"])
        .env("XDG_STATE_HOME", temp.path())
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let entries: Vec<_> = std::fs::read_dir(temp.path().join("frameskald"))
        .unwrap()
        .map(|f| f.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1, "only the finalized clip survives");
    verify_video(&entries[0], 640, 360);
}

#[test]
fn stdio_round_trip_can_stop_a_generated_recording() {
    let temp = tempfile::tempdir().unwrap();
    let mut child = Command::new(BIN)
        .arg("mcp")
        .env("XDG_STATE_HOME", temp.path())
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut requests = child.stdin.take().unwrap();
    let (responses_tx, responses) = std::sync::mpsc::channel();
    let output = child.stdout.take().unwrap();
    let reader = thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            if responses_tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut id = 0;
    let mut rpc = |method: &str, params: Value| {
        id += 1;
        writeln!(
            requests,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
        let response: Value =
            serde_json::from_str(&responses.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
        assert_eq!(response["id"], id);
        if method == "initialize" && response.get("result").is_some() {
            writeln!(
                requests,
                "{}",
                json!({"jsonrpc":"2.0","method":"notifications/initialized"})
            )
            .unwrap();
        }
        response
            .get("result")
            .or_else(|| response.get("error"))
            .cloned()
            .unwrap()
    };
    assert_eq!(
        rpc(
            "initialize",
            json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test-client","version":"1.0"}})
        )["serverInfo"]["name"],
        "frameskald"
    );
    assert_eq!(
        rpc("tools/list", json!({}))["tools"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    let unknown = rpc("tools/call", json!({"name":"unknown"}));
    assert_eq!(unknown["code"], -32602);
    let denied = rpc(
        "tools/call",
        json!({"name":"record_start","arguments":{"source":"window"}}),
    );
    assert_eq!(denied["isError"], true);
    let started = rpc(
        "tools/call",
        json!({"name":"record_start","arguments":{"max_seconds":12}}),
    );
    assert_eq!(started["isError"], false);
    let duplicate = rpc("tools/call", json!({"name":"record_start"}));
    assert_eq!(duplicate["isError"], true);
    let deadline = Instant::now() + Duration::from_secs(7);
    loop {
        let response = rpc("tools/call", json!({"name":"record_status"}));
        let state: Value =
            serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap();
        if state["state"] == "recording" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "never reached recording: {state}"
        );
        thread::sleep(Duration::from_millis(30));
    }
    thread::sleep(Duration::from_millis(500));
    let stopping = rpc("tools/call", json!({"name":"record_stop"}));
    assert_eq!(stopping["isError"], false);
    loop {
        let response = rpc("tools/call", json!({"name":"record_status"}));
        let state: Value =
            serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap();
        if state["state"] == "complete" {
            assert_eq!(state["saved_locally"], true);
            assert!(state.get("path").is_none());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "didn't complete cleanly: {state}"
        );
        thread::sleep(Duration::from_millis(30));
    }
    drop(requests);
    assert!(child.wait().unwrap().success());
    reader.join().unwrap();
    let clips: Vec<_> = std::fs::read_dir(temp.path().join("frameskald"))
        .unwrap()
        .map(|f| f.unwrap().path())
        .collect();
    assert_eq!(clips.len(), 1);
    verify_video(&clips[0], 640, 360);
}
