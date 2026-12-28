#![allow(dead_code)]
//! Minimal local HTTP/SSE mock server capturing real outgoing Anthropic request bodies.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

pub(crate) type Responder = Box<dyn Fn(&Value, usize) -> Value + Send + Sync>;

pub(crate) struct CaptureServer {
    pub(crate) url: String,
    bodies: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl CaptureServer {
    pub(crate) fn new(responder: Responder) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let responder = Arc::new(responder);

        let bodies_bg = Arc::clone(&bodies);
        let stop_bg = Arc::clone(&stop);
        let responder_bg = Arc::clone(&responder);

        let worker = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        socket.set_nonblocking(false).unwrap();
                        socket
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        socket
                            .set_write_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        let Some((req_line, body)) = read_http_request(&socket) else {
                            continue;
                        };
                        if !req_line.starts_with("POST ") || req_line.contains("count_tokens") {
                            let resp_body = if req_line.contains("count_tokens") {
                                "{\"input_tokens\":500}"
                            } else {
                                "{\"data\":[]}"
                            };
                            write_http(&mut socket, "application/json", resp_body);
                            continue;
                        }
                        let request: Value = serde_json::from_slice(&body).unwrap();
                        let number = {
                            let mut all = bodies_bg.lock().unwrap();
                            all.push(request.clone());
                            all.len()
                        };
                        let content = responder_bg(&request, number);
                        let is_tool = blocks_of(&content)
                            .iter()
                            .any(|block| block["type"] == "tool_use");
                        let stop_reason = if is_tool { "tool_use" } else { "end_turn" };
                        let sse = build_sse(&format!("msg_{number}"), &content, stop_reason);
                        write_http(&mut socket, "text/event-stream", &sse);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => panic!("capture accept failed: {e}"),
                }
            }
        });

        Self {
            url,
            bodies,
            stop,
            worker: Some(worker),
        }
    }

    pub(crate) fn bodies(&self) -> Vec<Value> {
        self.bodies.lock().unwrap().clone()
    }

    pub(crate) fn configure_env(&self, config_home: &std::path::Path) {
        let sample = runtime::SAMPLE_SUDOCODE_JSON
            .replace("https://api.anthropic.com", &self.url)
            .replace("<YOUR_ANTHROPIC_API_KEY>", "test-pty-key");
        std::fs::write(config_home.join("sudocode.json"), sample).unwrap();
    }
}

impl Drop for CaptureServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn read_http_request(socket: &TcpStream) -> Option<(String, Vec<u8>)> {
    let mut reader = BufReader::new(socket.try_clone().ok()?);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).ok()? == 0 {
        return None;
    }
    let mut len = 0_usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0_u8; len];
    reader.read_exact(&mut body).ok()?;
    Some((req_line, body))
}

fn write_http(socket: &mut TcpStream, content_type: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    if let Err(err) = socket
        .write_all(resp.as_bytes())
        .and_then(|()| socket.flush())
    {
        assert!(
            matches!(
                err.kind(),
                std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
            ),
            "capture write failed: {err}"
        );
    }
}

/// A responder answers with one block, or with an array of them. An error ends the
/// response after the blocks before it.
fn blocks_of(content: &Value) -> &[Value] {
    content
        .as_array()
        .map_or(std::slice::from_ref(content), Vec::as_slice)
}

fn content_block(index: usize, block: &Value) -> String {
    let (start, delta) = if block["type"] == "tool_use" {
        (
            json!({"type": "tool_use", "id": block["id"], "name": block["name"], "input": {}}),
            json!({"type": "input_json_delta", "partial_json": serde_json::to_string(&block["input"]).unwrap()}),
        )
    } else {
        (
            json!({"type": "text", "text": ""}),
            json!({"type": "text_delta", "text": block["text"]}),
        )
    };
    let start = json!({"type": "content_block_start", "index": index, "content_block": start});
    let delta = json!({"type": "content_block_delta", "index": index, "delta": delta});
    let stop = json!({"type": "content_block_stop", "index": index});
    format!(
        "event: content_block_start\ndata: {start}\n\n\
         event: content_block_delta\ndata: {delta}\n\n\
         event: content_block_stop\ndata: {stop}\n\n"
    )
}

fn build_sse(id: &str, content: &Value, stop_reason: &str) -> String {
    let msg_start = json!({
        "type": "message_start",
        "message": {
            "id": id, "type": "message", "role": "assistant",
            "model": "claude-sonnet-4-6", "content": [],
            "usage": {"input_tokens": 100, "output_tokens": 1}
        }
    });
    let all = blocks_of(content);
    let error = all.iter().position(|block| block["type"] == "error");
    if error == Some(0) {
        return format!("event: error\ndata: {}\n\n", all[0]);
    }
    let blocks: String = all[..error.unwrap_or(all.len())]
        .iter()
        .enumerate()
        .map(|(index, block)| content_block(index, block))
        .collect();
    if let Some(error) = error {
        return format!(
            "event: message_start\ndata: {msg_start}\n\n{blocks}event: error\ndata: {}\n\n",
            all[error]
        );
    }
    let msg_delta = json!({
        "type": "message_delta",
        "delta": {"stop_reason": stop_reason, "stop_sequence": null},
        "usage": {"output_tokens": 20}
    });
    let msg_stop = json!({"type": "message_stop"});
    format!(
        "event: message_start\ndata: {msg_start}\n\n\
         {blocks}\
         event: message_delta\ndata: {msg_delta}\n\n\
         event: message_stop\ndata: {msg_stop}\n\n"
    )
}
