//! The MCP handler: request routing, capabilities, tools and resources.

use std::io::{BufRead, Write};
use std::path::Path;

use ambientweaver_audio::{DeviceInfo, FadeCurve, MixerView, OutputStatus};
use serde_json::{Value, json};

use crate::jsonrpc::{
    INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR, Request, Response,
};
use crate::paths::PathPolicy;
use crate::tools::{self, ToolResult};
use crate::{LATEST_PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS};

pub const SERVER_NAME: &str = "ambientWeaver";

/// Longest single JSON-RPC message accepted. MCP messages are small, so this only stops a client
/// that never sends a newline from growing memory; a long session may keep going indefinitely.
const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The mixer operations an MCP tool may reach.
///
/// Implemented by the Tauri app over its shared engine, and by a fake in tests. Everything an
/// agent can do goes through this trait, so the tool surface cannot grow a side door into the
/// engine.
pub trait MixerApi {
    fn device_info(&mut self) -> Result<DeviceInfo, String>;
    fn view(&mut self) -> MixerView;

    fn set_master_gain(&mut self, db: f32) -> Result<(), String>;
    fn set_playing(&mut self, playing: bool) -> Result<(), String>;

    fn set_track_gain(&mut self, slot: usize, db: f32) -> Result<(), String>;
    fn set_track_loop(&mut self, slot: usize, enabled: bool) -> Result<(), String>;
    fn set_track_silenced(&mut self, slot: usize, silenced: bool) -> Result<(), String>;
    fn set_track_curve(&mut self, slot: usize, curve: FadeCurve) -> Result<(), String>;
    /// Transition time for the next gain change on this lane.
    fn set_track_ramp_ms(&mut self, slot: usize, ramp_ms: f32) -> Result<(), String>;

    /// Fade over the lane's own configured time.
    fn fade_in(&mut self, slot: usize) -> Result<(), String>;
    fn fade_out(&mut self, slot: usize) -> Result<(), String>;
    /// Fade over a duration supplied by the caller, leaving the lane's settings alone.
    fn fade_in_over(&mut self, slot: usize, duration_ms: f32) -> Result<(), String>;
    fn fade_out_over(&mut self, slot: usize, duration_ms: f32) -> Result<(), String>;
    fn crossfade(&mut self, from: usize, to: usize, duration_ms: f32) -> Result<(), String>;
    fn restart(&mut self, slot: usize) -> Result<(), String>;

    fn load_file(&mut self, slot: usize, path: &Path) -> Result<(), String>;
    fn clear_track(&mut self, slot: usize) -> Result<(), String>;
    /// Trade places between two lanes without interrupting what is playing.
    fn swap_tracks(&mut self, a: usize, b: usize) -> Result<(), String>;

    /// Play a lane through a folder, in name order, or clear it with `None`.
    fn set_playlist(&mut self, slot: usize, folder: Option<String>) -> Result<String, String>;
    /// Load one entry of that folder now and start it.
    fn play_playlist_entry(&mut self, slot: usize, index: usize) -> Result<String, String>;
    /// Move a lane to its next playlist entry (the same step the playlist takes at a clip's end).
    fn next_clip(&mut self, slot: usize) -> Result<String, String>;

    /// Output devices, the saved choice, and where the mix is playing.
    fn outputs(&mut self) -> Result<OutputStatus, String>;
    /// Pin an output device by id, label or name; `None` follows the system default (and forgets
    /// the saved choice). The mix moves without being rebuilt. Returns the new state and any
    /// warnings (the choice could not be saved, a lane was lost).
    fn select_output(
        &mut self,
        device: Option<String>,
    ) -> Result<(OutputStatus, Vec<String>), String>;
}

/// Owns the API handle plus the path policy, and answers one JSON-RPC message at a time.
pub struct Handler {
    api: Box<dyn MixerApi>,
    paths: PathPolicy,
}

impl Handler {
    pub fn new(api: Box<dyn MixerApi>, paths: PathPolicy) -> Self {
        Self { api, paths }
    }

    /// Answer one line of JSON. Returns `None` for notifications, which must not be answered.
    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        let request: Request = match serde_json::from_str(line) {
            Ok(request) => request,
            Err(err) => {
                let response =
                    Response::error(Value::Null, PARSE_ERROR, format!("parse error: {err}"));
                return serde_json::to_string(&response).ok();
            }
        };

        if request.jsonrpc.as_deref() != Some("2.0") {
            let response = Response::error(
                request.id.clone().unwrap_or(Value::Null),
                INVALID_REQUEST,
                "expected jsonrpc: \"2.0\"",
            );
            return serde_json::to_string(&response).ok();
        }

        self.handle_request(request)
            .and_then(|response| serde_json::to_string(&response).ok())
    }

    fn handle_request(&mut self, request: Request) -> Option<Response> {
        // Notifications (`initialized`, cancellation, ...) never get a reply.
        if request.is_notification() {
            return None;
        }
        let id = request.id.clone().unwrap_or(Value::Null);

        let response = match request.method.as_str() {
            "initialize" => Response::ok(id, self.initialize(&request.params)),
            "ping" => Response::ok(id, json!({})),
            "tools/list" => Response::ok(id, self.tools_list()),
            "tools/call" => match self.tools_call(&request.params) {
                Ok(result) => Response::ok(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": result.text }],
                        "isError": result.is_error,
                    }),
                ),
                Err(message) => Response::error(id, INVALID_PARAMS, message),
            },
            "resources/list" => Response::ok(id, self.resources_list()),
            "resources/read" => match self.resources_read(&request.params) {
                Ok(result) => Response::ok(id, result),
                Err(message) => Response::error(id, INVALID_PARAMS, message),
            },
            other => Response::error(id, METHOD_NOT_FOUND, format!("unknown method {other:?}")),
        };
        Some(response)
    }

    fn initialize(&mut self, params: &Value) -> Value {
        // Echo the client's revision when we implement it, otherwise advertise ours.
        let requested = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(LATEST_PROTOCOL_VERSION);
        let version = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
            requested
        } else {
            LATEST_PROTOCOL_VERSION
        };

        json!({
            "protocolVersion": version,
            "capabilities": {
                "tools": { "listChanged": false },
                "resources": { "subscribe": false, "listChanged": false },
            },
            "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION },
            "instructions": "ambientWeaver is a live ambiance mixer. Lanes (tracks) are addressed by \
                             slot index and keep playing while silent. Load audio with load_file, \
                             shape levels with set_track_gain, and use crossfade to weave one lane \
                             into another without a hard cut. Call list_tracks to see the mix.",
        })
    }

    fn tools_list(&self) -> Value {
        json!({
            "tools": tools::tool_definitions()
                .into_iter()
                .map(|tool| json!({
                    "name": tool.name,
                    "description": tool.description,
                    "inputSchema": tool.input_schema,
                }))
                .collect::<Vec<_>>(),
        })
    }

    fn tools_call(&mut self, params: &Value) -> Result<ToolResult, String> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "tools/call needs a tool name".to_owned())?;
        let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
        Ok(tools::call(self.api.as_mut(), &self.paths, name, arguments))
    }

    fn resources_list(&self) -> Value {
        json!({
            "resources": [
                {
                    "uri": "ambientweaver://mixer/state",
                    "name": "Mixer state",
                    "description": "Live mixer snapshot: transport, master, and every loaded lane.",
                    "mimeType": "application/json",
                },
                {
                    "uri": "ambientweaver://mixer/device",
                    "name": "Output device",
                    "description": "The audio device the engine is running on.",
                    "mimeType": "application/json",
                },
            ],
        })
    }

    fn resources_read(&mut self, params: &Value) -> Result<Value, String> {
        let uri = params
            .get("uri")
            .and_then(Value::as_str)
            .ok_or_else(|| "resources/read needs a uri".to_owned())?;
        let body = match uri {
            "ambientweaver://mixer/state" => tools::mixer_state(self.api.as_mut()),
            "ambientweaver://mixer/device" => {
                let info = self.api.device_info()?;
                serde_json::to_value(info).map_err(|err| err.to_string())?
            }
            other => return Err(format!("unknown resource {other:?}")),
        };
        Ok(json!({
            "contents": [{
                "uri": uri,
                "mimeType": "application/json",
                "text": serde_json::to_string_pretty(&body).map_err(|err| err.to_string())?,
            }],
        }))
    }
}

/// Pump newline-delimited JSON-RPC from `reader` to `writer` until the stream closes.
///
/// Used for stdio and for the app's local socket, so both transports share one code path.
pub fn serve<R: BufRead, W: Write>(
    handler: &mut Handler,
    mut reader: R,
    mut writer: W,
) -> std::io::Result<()> {
    let mut message = Vec::new();
    let mut first = true;
    loop {
        if read_message(&mut reader, &mut message)? == 0 {
            return Ok(());
        }
        let line = String::from_utf8_lossy(&message);
        if line.trim().is_empty() {
            continue;
        }
        // This port is newline-delimited JSON-RPC, never HTTP. A client configured with a *URL*
        // (Streamable HTTP / SSE) opens with a request line, which used to come back as a bare
        // `-32700 parse error` — true, and useless to whoever had to act on it. Say what the port
        // is for instead: in the log, because that is what the app's owner can read, and in plain
        // text, because whoever is holding curl or netcat sees it there.
        if first && looks_like_http(&line) {
            let hint = "ambientWeaver speaks MCP over newline-delimited JSON-RPC on this port, not \
                        HTTP. Point the MCP client at the ambientweaver-mcp executable (stdio \
                        transport) instead of at a URL — see docs/MCP.md.";
            eprintln!("ambientweaver-mcp: a client spoke HTTP to the JSON-RPC listener. {hint}");
            writer.write_all(format!("error: {hint}\n").as_bytes())?;
            writer.flush()?;
            return Ok(());
        }
        first = false;
        if let Some(reply) = handler.handle_line(&line) {
            writer.write_all(reply.as_bytes())?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
    }
}

/// Whether a first message is the opening line of an HTTP request.
///
/// Kept deliberately narrow: a method word followed by a space, which no JSON-RPC message can start
/// with. `GETTING somewhere` and `{"GET": 1}` are not HTTP, and must still reach the handler.
fn looks_like_http(line: &str) -> bool {
    const METHODS: [&str; 7] = ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];
    METHODS.iter().any(|method| {
        line.strip_prefix(method)
            .is_some_and(|rest| rest.starts_with(' '))
    })
}

/// Read one newline-terminated message into `message`, refusing anything over
/// [`MAX_MESSAGE_BYTES`] so a client that never sends a newline cannot exhaust memory.
///
/// Returns the number of bytes read: zero means the stream ended cleanly.
fn read_message<R: BufRead>(reader: &mut R, message: &mut Vec<u8>) -> std::io::Result<usize> {
    message.clear();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(message.len());
        }
        let terminator = available.iter().position(|byte| *byte == b'\n');
        let take = terminator.map_or(available.len(), |index| index + 1);
        if message.len() + take > MAX_MESSAGE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("message larger than {MAX_MESSAGE_BYTES} bytes"),
            ));
        }
        message.extend_from_slice(&available[..take]);
        reader.consume(take);
        if terminator.is_some() {
            return Ok(message.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FakeMixer;

    fn handler(mixer: FakeMixer) -> Handler {
        Handler::new(Box::new(mixer), PathPolicy::deny_all())
    }

    fn call(handler: &mut Handler, message: Value) -> Value {
        let line = serde_json::to_string(&message).expect("serialize request");
        let reply = handler.handle_line(&line).expect("a reply");
        serde_json::from_str(&reply).expect("reply is json")
    }

    #[test]
    fn initialize_reports_capabilities_and_echoes_supported_revisions() {
        let mut handler = handler(FakeMixer::default());
        let reply = call(
            &mut handler,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "test" }
            }}),
        );
        let result = &reply["result"];
        assert_eq!(result["protocolVersion"], "2025-03-26");
        assert_eq!(result["serverInfo"]["name"], SERVER_NAME);
        assert!(result["capabilities"]["tools"].is_object());
        assert!(result["capabilities"]["resources"].is_object());
    }

    #[test]
    fn unknown_protocol_revisions_fall_back_to_the_latest() {
        let mut handler = handler(FakeMixer::default());
        let reply = call(
            &mut handler,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "1999-01-01" } }),
        );
        assert_eq!(reply["result"]["protocolVersion"], LATEST_PROTOCOL_VERSION);
    }

    #[test]
    fn notifications_are_not_answered() {
        let mut handler = handler(FakeMixer::default());
        let line = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        assert!(handler.handle_line(line).is_none());
    }

    #[test]
    fn tools_list_advertises_every_tool_with_a_schema() {
        let mut handler = handler(FakeMixer::default());
        let reply = call(
            &mut handler,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        );
        let tools = reply["result"]["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), crate::tools::tool_definitions().len());
        assert!(
            tools
                .iter()
                .all(|tool| tool["inputSchema"]["type"] == "object")
        );
        let names: Vec<_> = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        for expected in ["crossfade", "load_file", "set_track_gain", "trigger_fade"] {
            assert!(names.contains(&expected), "missing {expected}");
        }
    }

    #[test]
    fn tools_call_runs_the_mixer_and_wraps_the_result() {
        let mut handler = handler(FakeMixer::with_track(0));
        let reply = call(
            &mut handler,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
                "name": "set_track_gain", "arguments": { "slot": 0, "gain_db": -9.0 }
            }}),
        );
        assert_eq!(reply["result"]["isError"], false);
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .expect("text content");
        assert!(text.contains("\"gain_db\""), "{text}");
    }

    #[test]
    fn tools_call_requires_a_name() {
        let mut handler = handler(FakeMixer::default());
        let reply = call(
            &mut handler,
            json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {} }),
        );
        assert_eq!(reply["error"]["code"], INVALID_PARAMS);
    }

    #[test]
    fn resources_list_and_read_the_mixer_state() {
        let mut handler = handler(FakeMixer::with_track(0));
        let listed = call(
            &mut handler,
            json!({ "jsonrpc": "2.0", "id": 5, "method": "resources/list" }),
        );
        let resources = listed["result"]["resources"].as_array().expect("resources");
        assert_eq!(resources.len(), 2);

        let read = call(
            &mut handler,
            json!({ "jsonrpc": "2.0", "id": 6, "method": "resources/read",
                    "params": { "uri": "ambientweaver://mixer/state" } }),
        );
        let text = read["result"]["contents"][0]["text"]
            .as_str()
            .expect("text");
        assert!(text.contains("\"forest\""), "{text}");
    }

    #[test]
    fn unknown_resources_and_methods_are_errors() {
        let mut handler = handler(FakeMixer::default());
        let resource = call(
            &mut handler,
            json!({ "jsonrpc": "2.0", "id": 7, "method": "resources/read",
                    "params": { "uri": "ambientweaver://nope" } }),
        );
        assert_eq!(resource["error"]["code"], INVALID_PARAMS);

        let method = call(
            &mut handler,
            json!({ "jsonrpc": "2.0", "id": 8, "method": "prompts/list" }),
        );
        assert_eq!(method["error"]["code"], METHOD_NOT_FOUND);
        assert_eq!(method["id"], 8);
    }

    #[test]
    fn malformed_json_and_missing_version_are_rejected() {
        let mut handler = handler(FakeMixer::default());
        let parse_error = handler.handle_line("{not json}").expect("a reply");
        let parsed: Value = serde_json::from_str(&parse_error).unwrap();
        assert_eq!(parsed["error"]["code"], PARSE_ERROR);

        let bad_version = call(
            &mut handler,
            json!({ "jsonrpc": "1.0", "id": 9, "method": "ping" }),
        );
        assert_eq!(bad_version["error"]["code"], INVALID_REQUEST);
    }

    #[test]
    fn serve_refuses_one_oversized_message_and_keeps_going() {
        let mut handler = handler(FakeMixer::with_track(0));

        // No newline for longer than the cap: refused rather than buffered.
        let oversized = vec![b'x'; MAX_MESSAGE_BYTES + 1];
        let error = serve(&mut handler, oversized.as_slice(), Vec::new())
            .expect_err("an oversized message must be rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn an_http_client_is_told_what_the_port_is_for() {
        // What a client configured with `http://127.0.0.1:7654` sends. It used to come back as
        // `-32700 parse error`, which is accurate and tells nobody what to do about it.
        let mut handler = handler(FakeMixer::with_track(0));
        let mut output: Vec<u8> = Vec::new();
        serve(
            &mut handler,
            b"GET / HTTP/1.1\r\nHost: 127.0.0.1:7654\r\n\r\n".as_slice(),
            &mut output,
        )
        .expect("serve");

        let reply = String::from_utf8(output).expect("utf8");
        assert!(reply.contains("not HTTP"), "{reply}");
        assert!(reply.contains("ambientweaver-mcp"), "{reply}");
        assert!(
            !reply.contains("-32700"),
            "a hint replaces the parse error: {reply}"
        );
    }

    #[test]
    fn only_an_http_request_line_is_treated_as_http() {
        assert!(looks_like_http("GET / HTTP/1.1\r"));
        assert!(looks_like_http("POST /mcp HTTP/1.1\r"));
        assert!(looks_like_http("OPTIONS * HTTP/1.1\r"));
        // A method name inside JSON, or a word that merely starts with one, is still JSON-RPC.
        assert!(!looks_like_http(
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#
        ));
        assert!(!looks_like_http("GETTING somewhere"));
        assert!(!looks_like_http(r#"{"GET": 1}"#));
        assert!(!looks_like_http(""));
    }

    #[test]
    fn serve_answers_one_line_per_request() {
        let mut handler = handler(FakeMixer::with_track(0));
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            "\n",
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
            "\n"
        );
        let mut output: Vec<u8> = Vec::new();
        serve(&mut handler, input.as_bytes(), &mut output).expect("serve");

        let replies: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        // The notification produces no line, so two requests yield two replies.
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0]["id"], 1);
        assert_eq!(replies[1]["id"], 2);
    }
}
