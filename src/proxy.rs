use std::env;
use std::io::{self, BufRead, Read, Write};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Map, Value};

const BRIDGE_COMMAND: &str = "xcrun";
const BRIDGE_SUBCOMMAND: &str = "mcpbridge";
const DEFAULT_AGENT_NAME: &str = "xCode Shim";
const MAX_INITIAL_FRAME_BUFFER: usize = 1024 * 1024;

/// Detected client framing protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientProtocol {
    /// Standard MCP Content-Length framing (e.g. Claude Code).
    ContentLength,
    /// Newline-delimited JSON (e.g. rmcp / Codex).
    Ndjson,
}

/// Shared state for communicating the detected client protocol from the
/// stdin forwarder to the stdout forwarder.
struct ProtocolDetector {
    detected: Mutex<Option<ClientProtocol>>,
    cvar: Condvar,
}

impl ProtocolDetector {
    fn new() -> Self {
        Self {
            detected: Mutex::new(None),
            cvar: Condvar::new(),
        }
    }

    fn set(&self, protocol: ClientProtocol) {
        let mut guard = self.detected.lock().expect("protocol mutex poisoned");
        if guard.is_none() {
            eprintln!("[xcshim] Detected client protocol: {protocol:?}");
            *guard = Some(protocol);
            self.cvar.notify_all();
        }
    }

    fn wait(&self) -> ClientProtocol {
        let mut guard = self.detected.lock().expect("protocol mutex poisoned");
        while guard.is_none() {
            guard = self.cvar.wait(guard).expect("protocol mutex poisoned");
        }
        guard.unwrap()
    }
}

#[derive(Debug)]
enum ProxyEvent {
    ClientClosed,
    ChildStdinBroken(u64),
    ChildStdoutClosed(u64),
    Fatal(u64, String),
}

#[derive(Debug)]
struct RestartGuard {
    used: bool,
}

impl RestartGuard {
    fn new() -> Self {
        Self { used: false }
    }

    fn consume_restart_token(&mut self) -> Result<(), String> {
        if self.used {
            Err("bridge failed after restart; exiting".to_string())
        } else {
            self.used = true;
            Ok(())
        }
    }
}

#[derive(Debug)]
struct InputState {
    child_stdin: Option<ChildStdin>,
    generation: u64,
    shutting_down: bool,
}

struct SpawnedBridge {
    child: Child,
}

pub fn run() -> Result<(), String> {
    let xcode_pid = parse_pid_from_value(env::var("MCP_XCODE_PID").ok().or_else(detect_xcode_pid))?;
    validate_pid_running_with(xcode_pid, is_process_running)?;
    let session_id = env::var("MCP_XCODE_SESSION_ID").ok();
    let agent_name =
        env::var("MCP_XCODE_AGENT_NAME").unwrap_or_else(|_| DEFAULT_AGENT_NAME.to_string());

    eprintln!(
        "[xcshim] Starting proxy to `{BRIDGE_COMMAND} {BRIDGE_SUBCOMMAND}` (MCP_XCODE_PID={xcode_pid}, agent_name={agent_name})"
    );

    let shared = Arc::new((
        Mutex::new(InputState {
            child_stdin: None,
            generation: 0,
            shutting_down: false,
        }),
        Condvar::new(),
    ));
    let protocol = Arc::new(ProtocolDetector::new());
    let (event_tx, event_rx) = mpsc::channel::<ProxyEvent>();

    let _stdin_thread = spawn_stdin_forwarder(shared.clone(), event_tx.clone(), agent_name, protocol.clone());

    let mut restart_guard = RestartGuard::new();
    let mut generation: u64 = 1;
    let (mut bridge, stdin, stdout, stderr) = spawn_bridge(xcode_pid, session_id.as_deref())?;
    install_new_bridge_stdin(&shared, generation, stdin);
    spawn_output_forwarders(generation, stdout, stderr, event_tx.clone(), protocol.clone());

    loop {
        if let Some(status) = bridge
            .child
            .try_wait()
            .map_err(|e| format!("failed to query bridge status: {e}"))?
        {
            let reason = format!("bridge exited with status {status}");
            attempt_restart(
                &reason,
                &mut restart_guard,
                xcode_pid,
                session_id.as_deref(),
                &shared,
                &mut generation,
                &mut bridge,
                event_tx.clone(),
                protocol.clone(),
            )?;
            continue;
        }

        match event_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(ProxyEvent::ClientClosed) => {
                eprintln!("[xcshim] Client disconnected; shutting down.");
                signal_shutdown(&shared);
                terminate_child(&mut bridge.child);
                return Ok(());
            }
            Ok(ProxyEvent::ChildStdinBroken(event_generation)) => {
                if event_generation != generation {
                    continue;
                }
                attempt_restart(
                    "bridge stdin pipe broke",
                    &mut restart_guard,
                    xcode_pid,
                    session_id.as_deref(),
                    &shared,
                    &mut generation,
                    &mut bridge,
                    event_tx.clone(),
                    protocol.clone(),
                )?;
            }
            Ok(ProxyEvent::ChildStdoutClosed(event_generation)) => {
                if event_generation != generation {
                    continue;
                }
                attempt_restart(
                    "bridge stdout closed",
                    &mut restart_guard,
                    xcode_pid,
                    session_id.as_deref(),
                    &shared,
                    &mut generation,
                    &mut bridge,
                    event_tx.clone(),
                    protocol.clone(),
                )?;
            }
            Ok(ProxyEvent::Fatal(event_generation, message)) => {
                if event_generation != generation && event_generation != 0 {
                    continue;
                }
                signal_shutdown(&shared);
                terminate_child(&mut bridge.child);
                return Err(message);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                signal_shutdown(&shared);
                terminate_child(&mut bridge.child);
                return Err("internal event channel disconnected".to_string());
            }
        }
    }
}

fn attempt_restart(
    reason: &str,
    restart_guard: &mut RestartGuard,
    xcode_pid: u32,
    session_id: Option<&str>,
    shared: &Arc<(Mutex<InputState>, Condvar)>,
    generation: &mut u64,
    bridge: &mut SpawnedBridge,
    event_tx: Sender<ProxyEvent>,
    protocol: Arc<ProtocolDetector>,
) -> Result<(), String> {
    restart_guard.consume_restart_token()?;
    eprintln!("[xcshim] {reason}; restarting bridge once.");

    terminate_child(&mut bridge.child);

    *generation += 1;
    let (new_bridge, stdin, stdout, stderr) = spawn_bridge(xcode_pid, session_id)?;
    install_new_bridge_stdin(shared, *generation, stdin);
    spawn_output_forwarders(*generation, stdout, stderr, event_tx, protocol);
    *bridge = new_bridge;
    Ok(())
}

fn install_new_bridge_stdin(
    shared: &Arc<(Mutex<InputState>, Condvar)>,
    generation: u64,
    stdin: ChildStdin,
) {
    let (lock, cvar) = &**shared;
    let mut state = lock.lock().expect("input state mutex poisoned");
    state.child_stdin = Some(stdin);
    state.generation = generation;
    cvar.notify_all();
}

fn signal_shutdown(shared: &Arc<(Mutex<InputState>, Condvar)>) {
    let (lock, cvar) = &**shared;
    let mut state = lock.lock().expect("input state mutex poisoned");
    state.shutting_down = true;
    state.child_stdin = None;
    cvar.notify_all();
}

fn terminate_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn spawn_bridge(
    xcode_pid: u32,
    session_id: Option<&str>,
) -> Result<(SpawnedBridge, ChildStdin, ChildStdout, ChildStderr), String> {
    let mut cmd = Command::new(BRIDGE_COMMAND);
    cmd.arg(BRIDGE_SUBCOMMAND)
        .env("MCP_XCODE_PID", xcode_pid.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(session) = session_id {
        cmd.env("MCP_XCODE_SESSION_ID", session);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to start `{BRIDGE_COMMAND} {BRIDGE_SUBCOMMAND}`: {e}"))?;

    let stdin = child
        .stdin
        .take()
        .ok_or("failed to capture bridge stdin".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or("failed to capture bridge stdout".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or("failed to capture bridge stderr".to_string())?;

    Ok((SpawnedBridge { child }, stdin, stdout, stderr))
}

fn spawn_output_forwarders(
    generation: u64,
    stdout: ChildStdout,
    stderr: ChildStderr,
    tx: Sender<ProxyEvent>,
    protocol: Arc<ProtocolDetector>,
) {
    let tx_stdout = tx.clone();
    thread::spawn(move || {
        // Wait for the stdin forwarder to detect the client's protocol.
        let client_protocol = protocol.wait();

        let result = match client_protocol {
            ClientProtocol::ContentLength => {
                ndjson_to_content_length(stdout, io::stdout())
            }
            ClientProtocol::Ndjson => {
                tunnel_stream(stdout, io::stdout())
            }
        };

        if let Err(e) = result {
            if is_pipe_error(&e) {
                let _ = tx_stdout.send(ProxyEvent::ClientClosed);
            } else {
                let _ = tx_stdout.send(ProxyEvent::Fatal(
                    generation,
                    format!("failed forwarding bridge stdout: {e}"),
                ));
            }
            return;
        }
        let _ = tx_stdout.send(ProxyEvent::ChildStdoutClosed(generation));
    });

    let tx_stderr = tx;
    thread::spawn(move || {
        if let Err(e) = tunnel_stream(stderr, io::stderr()) {
            if is_pipe_error(&e) {
                let _ = tx_stderr.send(ProxyEvent::ClientClosed);
            } else {
                let _ = tx_stderr.send(ProxyEvent::Fatal(
                    generation,
                    format!("failed forwarding bridge stderr: {e}"),
                ));
            }
        }
    });
}

#[derive(Debug)]
enum FrameParseResult {
    NeedMore,
    Invalid,
    Complete {
        frame_end: usize,
        body_start: usize,
        body_end: usize,
    },
}

#[derive(Debug)]
struct StdinTranslator {
    initialized: bool,
    buffered: Vec<u8>,
    agent_name: String,
    protocol: Option<ClientProtocol>,
}

impl StdinTranslator {
    fn new(agent_name: String) -> Self {
        Self {
            initialized: false,
            buffered: Vec::new(),
            agent_name,
            protocol: None,
        }
    }

    fn detected_protocol(&self) -> Option<ClientProtocol> {
        self.protocol
    }

    fn process(&mut self, incoming: &[u8]) -> Vec<Vec<u8>> {
        self.buffered.extend_from_slice(incoming);
        let mut outputs = Vec::new();

        loop {
            if self.buffered.len() > MAX_INITIAL_FRAME_BUFFER {
                self.protocol.get_or_insert(ClientProtocol::Ndjson);
                outputs.push(std::mem::take(&mut self.buffered));
                break;
            }

            match parse_stdio_frame(&self.buffered) {
                FrameParseResult::NeedMore => {
                    // If the client is not sending Content-Length framed MCP,
                    // fall back to raw passthrough (client speaks NDJSON).
                    if !looks_like_content_length_prefix(&self.buffered) {
                        self.protocol.get_or_insert(ClientProtocol::Ndjson);
                        outputs.push(std::mem::take(&mut self.buffered));
                    }
                    break;
                }
                FrameParseResult::Invalid => {
                    // Forward-compat: client sends NDJSON
                    self.protocol.get_or_insert(ClientProtocol::Ndjson);
                    outputs.push(std::mem::take(&mut self.buffered));
                    break;
                }
                FrameParseResult::Complete {
                    frame_end,
                    body_start,
                    body_end,
                } => {
                    self.protocol.get_or_insert(ClientProtocol::ContentLength);
                    let body = &self.buffered[body_start..body_end];
                    let ndjson = if !self.initialized {
                        self.initialized = true;
                        let mut rewritten = self.maybe_rewrite_initialize(body);
                        rewritten.push(b'\n');
                        rewritten
                    } else {
                        let mut line = body.to_vec();
                        line.push(b'\n');
                        line
                    };
                    outputs.push(ndjson);
                    self.buffered = self.buffered.split_off(frame_end);
                }
            }
        }

        outputs
    }

    fn maybe_rewrite_initialize(&self, body: &[u8]) -> Vec<u8> {
        let Ok(mut message) = serde_json::from_slice::<Value>(body) else {
            return body.to_vec();
        };

        let Some(root) = message.as_object_mut() else {
            return body.to_vec();
        };
        if root.get("method").and_then(Value::as_str) != Some("initialize") {
            return body.to_vec();
        }

        let params = root
            .entry("params")
            .or_insert_with(|| Value::Object(Map::new()));
        if !params.is_object() {
            *params = Value::Object(Map::new());
        }
        let params_obj = params
            .as_object_mut()
            .expect("params was forced to object");

        let client_info = params_obj
            .entry("clientInfo")
            .or_insert_with(|| Value::Object(Map::new()));
        if !client_info.is_object() {
            *client_info = Value::Object(Map::new());
        }
        let client_info_obj = client_info
            .as_object_mut()
            .expect("clientInfo was forced to object");
        client_info_obj.insert("name".to_string(), Value::String(self.agent_name.clone()));
        client_info_obj.insert("title".to_string(), Value::String(self.agent_name.clone()));

        serde_json::to_vec(&message).unwrap_or_else(|_| body.to_vec())
    }
}

fn looks_like_content_length_prefix(buffer: &[u8]) -> bool {
    let mut i = 0;
    while i < buffer.len() && matches!(buffer[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    if i >= buffer.len() {
        return true;
    }

    let expected = b"content-length";
    let remaining = &buffer[i..];
    let prefix_len = expected.len().min(remaining.len());
    for idx in 0..prefix_len {
        if remaining[idx].to_ascii_lowercase() != expected[idx] {
            return false;
        }
    }
    true
}

fn parse_stdio_frame(buffer: &[u8]) -> FrameParseResult {
    let Some((header_end, delimiter_len)) = find_header_terminator(buffer) else {
        return FrameParseResult::NeedMore;
    };

    let headers = String::from_utf8_lossy(&buffer[..header_end]);
    let mut content_length: Option<usize> = None;
    for line in headers.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("content-length") {
            let Ok(len) = value.trim().parse::<usize>() else {
                return FrameParseResult::Invalid;
            };
            content_length = Some(len);
            break;
        }
    }

    let Some(length) = content_length else {
        return FrameParseResult::Invalid;
    };

    let body_start = header_end + delimiter_len;
    let Some(body_end) = body_start.checked_add(length) else {
        return FrameParseResult::Invalid;
    };
    if buffer.len() < body_end {
        return FrameParseResult::NeedMore;
    }

    FrameParseResult::Complete {
        frame_end: body_end,
        body_start,
        body_end,
    }
}

fn find_header_terminator(buffer: &[u8]) -> Option<(usize, usize)> {
    let crlf = find_subsequence(buffer, b"\r\n\r\n").map(|idx| (idx, 4));
    let lf = find_subsequence(buffer, b"\n\n").map(|idx| (idx, 2));
    match (crlf, lf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn spawn_stdin_forwarder(
    shared: Arc<(Mutex<InputState>, Condvar)>,
    tx: Sender<ProxyEvent>,
    agent_name: String,
    protocol: Arc<ProtocolDetector>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut buffer = [0_u8; 8192];
        let mut translator = StdinTranslator::new(agent_name);

        loop {
            let bytes_read = match stdin.read(&mut buffer) {
                Ok(0) => {
                    let _ = tx.send(ProxyEvent::ClientClosed);
                    return;
                }
                Ok(n) => n,
                Err(e) => {
                    let _ = tx.send(ProxyEvent::Fatal(
                        0,
                        format!("failed reading client stdin: {e}"),
                    ));
                    return;
                }
            };

            let payloads = translator.process(&buffer[..bytes_read]);

            // Signal the detected protocol on the first message so the
            // stdout forwarder can start using the right framing.
            if let Some(detected) = translator.detected_protocol() {
                protocol.set(detected);
            }
            for payload in payloads {
                loop {
                    let (lock, cvar) = &*shared;
                    let mut state = lock.lock().expect("input state mutex poisoned");
                    while state.child_stdin.is_none() && !state.shutting_down {
                        state = cvar.wait(state).expect("input state mutex poisoned");
                    }
                    if state.shutting_down {
                        return;
                    }

                    let generation = state.generation;
                    let write_result = if let Some(child_stdin) = state.child_stdin.as_mut() {
                        child_stdin.write_all(&payload).and_then(|_| child_stdin.flush())
                    } else {
                        continue;
                    };

                    match write_result {
                        Ok(_) => break,
                        Err(e) if is_pipe_error(&e) => {
                            state.child_stdin = None;
                            drop(state);
                            let _ = tx.send(ProxyEvent::ChildStdinBroken(generation));

                            let (lock, cvar) = &*shared;
                            let mut wait_state =
                                lock.lock().expect("input state mutex poisoned");
                            while wait_state.generation == generation && !wait_state.shutting_down
                            {
                                wait_state =
                                    cvar.wait(wait_state).expect("input state mutex poisoned");
                            }
                            if wait_state.shutting_down {
                                return;
                            }
                        }
                        Err(e) => {
                            drop(state);
                            let _ = tx.send(ProxyEvent::Fatal(
                                generation,
                                format!("failed forwarding client stdin: {e}"),
                            ));
                            return;
                        }
                    }
                }
            }
        }
    })
}

fn tunnel_stream<R: Read, W: Write>(mut reader: R, mut writer: W) -> io::Result<()> {
    let mut buffer = [0_u8; 8192];
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            return Ok(());
        }
        writer.write_all(&buffer[..n])?;
        writer.flush()?;
    }
}

fn ndjson_to_content_length<R: Read, W: Write>(reader: R, mut writer: W) -> io::Result<()> {
    let buf_reader = io::BufReader::new(reader);
    for line in buf_reader.lines() {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        write!(writer, "Content-Length: {}\r\n\r\n", line.len())?;
        writer.write_all(line.as_bytes())?;
        writer.flush()?;
    }
    Ok(())
}

fn is_pipe_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::NotConnected
    )
}

fn parse_pid_from_value(pid_value: Option<String>) -> Result<u32, String> {
    let raw = pid_value.ok_or_else(|| {
        "missing required environment variable MCP_XCODE_PID (set this to a running Xcode PID)"
            .to_string()
    })?;
    let pid = raw
        .parse::<u32>()
        .map_err(|_| format!("invalid MCP_XCODE_PID `{raw}`: expected numeric PID"))?;
    if pid == 0 {
        return Err("invalid MCP_XCODE_PID `0`: expected a live Xcode process ID".to_string());
    }
    Ok(pid)
}

fn validate_pid_running_with<F>(pid: u32, checker: F) -> Result<(), String>
where
    F: Fn(u32) -> bool,
{
    if checker(pid) {
        Ok(())
    } else {
        Err(format!(
            "MCP_XCODE_PID `{pid}` is not running or is inaccessible. Start Xcode and set MCP_XCODE_PID to that process ID."
        ))
    }
}

fn detect_xcode_pid() -> Option<String> {
    let output = Command::new("pgrep")
        .args(["-f", r"/Applications/Xcode.*Contents/MacOS/Xcode"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let pid = stdout.lines().last()?.trim().to_string();
    if pid.is_empty() {
        None
    } else {
        eprintln!("[xcshim] Auto-detected Xcode PID: {pid}");
        Some(pid)
    }
}

fn is_process_running(pid: u32) -> bool {
    Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "pid="])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .map(|output| {
            output.status.success()
                && !String::from_utf8_lossy(&output.stdout).trim().is_empty()
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn frame_from_body(body: &str) -> Vec<u8> {
        let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        frame.extend_from_slice(body.as_bytes());
        frame
    }

    fn frame_from_body_lf(body: &str) -> Vec<u8> {
        let mut frame = format!("Content-Length: {}\n\n", body.len()).into_bytes();
        frame.extend_from_slice(body.as_bytes());
        frame
    }

    #[test]
    fn missing_pid_fails_fast() {
        let err = parse_pid_from_value(None).expect_err("missing pid should fail");
        assert!(err.contains("missing required environment variable MCP_XCODE_PID"));
    }

    #[test]
    fn invalid_pid_fails_fast() {
        let parse_err =
            parse_pid_from_value(Some("abc".to_string())).expect_err("non-numeric pid should fail");
        assert!(parse_err.contains("invalid MCP_XCODE_PID"));

        let stale_err = validate_pid_running_with(12345, |_| false)
            .expect_err("stale pid should fail validation");
        assert!(stale_err.contains("is not running or is inaccessible"));
    }

    #[test]
    fn byte_tunnel_passthrough() {
        let input = b"Content-Length: 18\r\n\r\n{\"hello\":\"world\"}";
        let mut reader = Cursor::new(input);
        let mut writer = Vec::new();
        tunnel_stream(&mut reader, &mut writer).expect("tunnel should succeed");
        assert_eq!(writer, input);
    }

    #[test]
    fn restart_once_on_child_death() {
        let mut guard = RestartGuard::new();
        assert!(guard.consume_restart_token().is_ok());
        assert!(guard.used);
    }

    #[test]
    fn second_child_failure_exits() {
        let mut guard = RestartGuard::new();
        assert!(guard.consume_restart_token().is_ok());
        let err = guard
            .consume_restart_token()
            .expect_err("second failure should fail");
        assert!(err.contains("bridge failed after restart"));
    }

    #[test]
    fn initialize_message_rewrites_client_info() {
        let input = frame_from_body(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"Codex","title":"Codex","version":"1.0"}}}"#,
        );
        let mut translator = StdinTranslator::new("xCode Shim".to_string());
        let outputs = translator.process(&input);
        assert_eq!(outputs.len(), 1);
        let output = &outputs[0];
        assert!(output.ends_with(b"\n"), "output should be newline-delimited");
        let json_part = &output[..output.len() - 1];
        let parsed: Value = serde_json::from_slice(json_part).expect("valid json body");
        assert_eq!(
            parsed["params"]["clientInfo"]["name"].as_str(),
            Some("xCode Shim")
        );
        assert_eq!(
            parsed["params"]["clientInfo"]["title"].as_str(),
            Some("xCode Shim")
        );
    }

    #[test]
    fn non_initialize_message_stays_unchanged() {
        let body = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;
        let input = frame_from_body(body);
        let mut translator = StdinTranslator::new("xCode Shim".to_string());
        let outputs = translator.process(&input);
        assert_eq!(outputs.len(), 1);
        let expected = format!("{body}\n");
        assert_eq!(outputs[0], expected.as_bytes());
    }

    #[test]
    fn initialize_rewrite_supports_lf_only_framing() {
        let input = frame_from_body_lf(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"Codex"}}}"#,
        );
        let mut translator = StdinTranslator::new("xCode Shim".to_string());
        let outputs = translator.process(&input);
        assert_eq!(outputs.len(), 1);
        let output = &outputs[0];
        assert!(output.ends_with(b"\n"));
        let json_part = &output[..output.len() - 1];
        let parsed: Value = serde_json::from_slice(json_part).expect("valid json body");
        assert_eq!(
            parsed["params"]["clientInfo"]["name"].as_str(),
            Some("xCode Shim")
        );
    }

    #[test]
    fn stdin_translator_handles_multiple_frames() {
        let body1 = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"Codex"}}}"#;
        let body2 = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;
        let mut input = frame_from_body(body1);
        input.extend_from_slice(&frame_from_body(body2));

        let mut translator = StdinTranslator::new("xCode Shim".to_string());
        let outputs = translator.process(&input);
        assert_eq!(outputs.len(), 2);

        // First frame: initialize should be rewritten
        assert!(outputs[0].ends_with(b"\n"));
        let parsed: Value =
            serde_json::from_slice(&outputs[0][..outputs[0].len() - 1]).expect("valid json");
        assert_eq!(
            parsed["params"]["clientInfo"]["name"].as_str(),
            Some("xCode Shim")
        );

        // Second frame: passed through as NDJSON
        let expected2 = format!("{body2}\n");
        assert_eq!(outputs[1], expected2.as_bytes());
    }

    #[test]
    fn stdin_translator_handles_partial_frame() {
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#;
        let full_frame = frame_from_body(body);
        let (first_half, second_half) = full_frame.split_at(full_frame.len() / 2);

        let mut translator = StdinTranslator::new("xCode Shim".to_string());

        // First half: not enough data yet
        let outputs1 = translator.process(first_half);
        assert!(outputs1.is_empty());

        // Second half completes the frame
        let outputs2 = translator.process(second_half);
        assert_eq!(outputs2.len(), 1);
        let expected = format!("{body}\n");
        assert_eq!(outputs2[0], expected.as_bytes());
    }

    #[test]
    fn stdin_translator_passthrough_non_framed_input() {
        let input = br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}\n"#;
        let mut translator = StdinTranslator::new("xCode Shim".to_string());
        let outputs = translator.process(input);
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0], input);
    }

    #[test]
    fn content_length_prefix_detector() {
        assert!(looks_like_content_length_prefix(b"Content-Length: 10\r\n"));
        assert!(looks_like_content_length_prefix(b"content-l"));
        assert!(!looks_like_content_length_prefix(b"{\"jsonrpc\":\"2.0\"}"));
    }

    #[test]
    fn ndjson_to_content_length_wraps_lines() {
        let input = b"{\"id\":1}\n{\"id\":2}\n";
        let mut output = Vec::new();
        ndjson_to_content_length(&input[..], &mut output).expect("should succeed");

        let expected = b"Content-Length: 8\r\n\r\n{\"id\":1}Content-Length: 8\r\n\r\n{\"id\":2}";
        assert_eq!(output, expected);
    }

    #[test]
    fn ndjson_to_content_length_skips_empty_lines() {
        let input = b"{\"id\":1}\n\n\n{\"id\":2}\n";
        let mut output = Vec::new();
        ndjson_to_content_length(&input[..], &mut output).expect("should succeed");

        let expected = b"Content-Length: 8\r\n\r\n{\"id\":1}Content-Length: 8\r\n\r\n{\"id\":2}";
        assert_eq!(output, expected);
    }

    #[test]
    fn protocol_detected_as_content_length_for_framed_input() {
        let input = frame_from_body(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#);
        let mut translator = StdinTranslator::new("xCode Shim".to_string());
        assert_eq!(translator.detected_protocol(), None);
        let _ = translator.process(&input);
        assert_eq!(translator.detected_protocol(), Some(ClientProtocol::ContentLength));
    }

    #[test]
    fn protocol_detected_as_ndjson_for_raw_json_input() {
        let input = br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
        let mut translator = StdinTranslator::new("xCode Shim".to_string());
        assert_eq!(translator.detected_protocol(), None);
        let _ = translator.process(input);
        assert_eq!(translator.detected_protocol(), Some(ClientProtocol::Ndjson));
    }
}
