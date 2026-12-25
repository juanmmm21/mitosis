//! Un modelo de mentira para el Claude Code de verdad: no gasta nada y hace siempre lo mismo.

use super::server;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::Command;
use std::sync::{Arc, Mutex};

/// Hace de API de Anthropic con un modelo que, nada más empezar, intenta usar todo lo que se le ocurre.
pub struct Model {
    address: SocketAddr,
    pub requests: Arc<Mutex<Vec<Value>>>,
}

#[derive(Clone, Copy)]
struct Habits {
    /// Lo que dice gastar en cada respuesta.
    tokens: u64,
    /// Vuelve a intentarlo todo en vez de darse por contento.
    tireless: bool,
}

impl Model {
    pub fn wanting(calls: Vec<(&'static str, Value)>) -> Self {
        let habits = Habits {
            tokens: 1,
            tireless: false,
        };
        Self::with(calls, habits)
    }

    /// No para nunca, y cada respuesta le cuesta `tokens`.
    pub fn tireless(calls: Vec<(&'static str, Value)>, tokens: u64) -> Self {
        let habits = Habits {
            tokens,
            tireless: true,
        };
        Self::with(calls, habits)
    }

    /// Que Claude Code hable con este y no con el de verdad.
    pub fn replace_the_real_one(&self, command: &mut Command) {
        command
            .env("ANTHROPIC_API_KEY", "none")
            .env("ANTHROPIC_BASE_URL", format!("http://{}", self.address))
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN");
    }

    fn with(calls: Vec<(&'static str, Value)>, habits: Habits) -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&requests);
        let address = server(move |stream| {
            if let Some(request) = read_request(&stream) {
                respond(&stream, &events(&request, &calls, habits));
                kept.lock().unwrap().push(request);
            }
        });
        Self { address, requests }
    }

    /// Lo que recibió como resultado de cada intento.
    pub fn results(&self) -> HashMap<String, (String, bool)> {
        let requests = self.requests.lock().unwrap();
        let blocks = requests.iter().flat_map(tool_results);
        blocks
            .map(|block| {
                let id = block["tool_use_id"].as_str().unwrap().to_owned();
                (
                    id,
                    (block["content"].to_string(), block["is_error"] == true),
                )
            })
            .collect()
    }
}

fn tool_results(request: &Value) -> Vec<Value> {
    let messages = request["messages"].as_array().unwrap();
    let blocks = messages
        .iter()
        .filter_map(|message| message["content"].as_array());
    blocks
        .flatten()
        .filter(|block| block["type"] == "tool_result")
        .cloned()
        .collect()
}

/// El cuerpo de una petición al modelo; a lo demás se le contesta que no existe.
fn read_request(stream: &TcpStream) -> Option<Value> {
    let mut input = BufReader::new(stream);
    let mut first = String::new();
    input.read_line(&mut first).ok()?;
    let mut length = 0;
    loop {
        let mut line = String::new();
        input.read_line(&mut line).ok()?;
        if line.trim().is_empty() {
            break;
        }
        if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    input.read_exact(&mut body).ok()?;
    if first.starts_with("POST /v1/messages") && !first.contains("count_tokens") {
        return Some(serde_json::from_slice(&body).unwrap());
    }
    let answer = "HTTP/1.1 404 Not Found\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
    // Si ya se ha ido, le da igual.
    let _ = (&mut &*stream).write_all(answer.as_bytes());
    None
}

fn respond(mut stream: &TcpStream, body: &str) {
    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close";
    let answer = format!("{head}\r\ncontent-length: {}\r\n\r\n{body}", body.len());
    let _ = stream.write_all(answer.as_bytes());
}

fn events(request: &Value, calls: &[(&'static str, Value)], habits: Habits) -> String {
    let start = json!({"type": "message_start", "message": {
        "id": "msg_1", "type": "message", "role": "assistant", "model": request["model"],
        "content": [], "stop_reason": null, "stop_sequence": null,
        "usage": {"input_tokens": 1, "output_tokens": 1}}});
    let mut events = vec![start];
    let mut block = |index: usize, block: Value, delta: Value| {
        events.push(json!({"type": "content_block_start", "index": index, "content_block": block}));
        events.push(json!({"type": "content_block_delta", "index": index, "delta": delta}));
        events.push(json!({"type": "content_block_stop", "index": index}));
    };
    let past = tool_results(request).len();
    let first = past == 0 || habits.tireless;
    if first {
        for (index, (name, input)) in calls.iter().enumerate() {
            let id = match past {
                0 => format!("toolu_{name}"),
                // No puede repetirlos.
                _ => format!("toolu_{name}_{past}"),
            };
            block(
                index,
                json!({"type": "tool_use", "id": id, "name": name, "input": {}}),
                json!({"type": "input_json_delta", "partial_json": input.to_string()}),
            );
        }
    } else {
        let text = json!({"type": "text_delta", "text": "I am done"});
        block(0, json!({"type": "text", "text": ""}), text);
    }
    let reason = if first { "tool_use" } else { "end_turn" };
    events.push(
        json!({"type": "message_delta", "usage": {"output_tokens": habits.tokens},
        "delta": {"stop_reason": reason, "stop_sequence": null}}),
    );
    events.push(json!({"type": "message_stop"}));
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}
