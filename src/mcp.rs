//! Bounded, local-only Model Context Protocol over stdio.
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::AppResult;
use crate::portal::wait_for_stop;
use crate::recorder::{self, Clip, Mode, Phase};

const MAX_LINE: usize = 32 * 1024;
const NAME: &str = "frameskald";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const MCP_VERSION: &str = "2025-11-25";

struct Job {
    source: Mode,
    stop: watch::Sender<bool>,
    phase: watch::Receiver<Phase>,
    complete: JoinHandle<AppResult<Clip>>,
}

#[derive(Default)]
struct Server {
    allow_window: bool,
    announced: bool,
    initialized: bool,
    job: Option<Job>,
    terminal: Option<Value>,
}

impl Server {
    async fn snapshot(&mut self) -> Value {
        if self.job.as_ref().is_some_and(|j| j.complete.is_finished()) {
            let job = self.job.take().expect("finished job exists");
            let stopped = *job.stop.borrow();
            self.terminal = Some(match job.complete.await {
                Ok(Ok(clip)) => {
                    let mut result = json!({"state":"complete","source":job.source.label(),
                        "elapsed_ms":clip.elapsed.as_millis(),"bytes":clip.bytes,"saved_locally":true});
                    if let Some(reason) = clip.partial {
                        result["state"] = json!("partial");
                        result["notice"] = json!(reason.notice());
                    }
                    result
                }
                _ if stopped => {
                    json!({"state":"canceled","source":job.source.label(),"saved_locally":false})
                }
                _ => {
                    json!({"state":"failed_or_declined","source":job.source.label(),"saved_locally":false,
                    "message":"No clip was saved. Check the local app, consent dialog, and system dependencies."})
                }
            });
        }
        if let Some(job) = self.job.as_ref() {
            let stopping = *job.stop.borrow();
            let source = job.source.label();
            return match *job.phase.borrow() {
                _ if stopping => json!({"state":"stopping","source":source}),
                Phase::Pending => {
                    json!({"state":"pending","source":source,"local_consent_required":source=="window"})
                }
                Phase::Recording(started) => {
                    json!({"state":"recording","source":source,"elapsed_ms":started.elapsed().as_millis()})
                }
                Phase::Finalizing => json!({"state":"finalizing","source":source}),
            };
        }
        self.terminal.clone().unwrap_or(json!({"state":"idle"}))
    }

    async fn start(&mut self, args: &Value) -> AppResult<Value> {
        let map = args.as_object().ok_or("Arguments must be an object.")?;
        if map
            .keys()
            .any(|key| !matches!(key.as_str(), "source" | "max_seconds"))
        {
            return Err("Unknown arguments. Only source and max_seconds are accepted.".into());
        }
        let source = match map.get("source") {
            None => Mode::Synthetic,
            Some(v) => Mode::parse(v.as_str().ok_or("Source must be a string.")?)?,
        };
        if source == Mode::Window && !self.allow_window {
            return Err("This MCP server was launched in synthetic-only mode.".into());
        }
        let default = if source == Mode::Synthetic {
            3
        } else {
            u64::from(recorder::DEFAULT_SECONDS)
        };
        let limit = recorder::seconds(match map.get("max_seconds") {
            None => default,
            Some(v) => v
                .as_u64()
                .ok_or("max_seconds must be a positive integer.")?,
        })?;
        self.snapshot().await;
        if self.job.is_some() {
            return Err("Another recording is already pending or running.".into());
        }
        let (stop, stop_rx) = watch::channel(false);
        let (phase_tx, phase) = watch::channel(Phase::Pending);
        self.terminal = None;
        self.job = Some(Job {
            source,
            stop,
            phase,
            complete: tokio::spawn(recorder::record(source, limit, stop_rx, phase_tx)),
        });
        Ok(self.snapshot().await)
    }

    async fn tool(&mut self, name: &str, args: &Value) -> AppResult<Value> {
        if name == "record_start" {
            return self.start(args).await;
        }
        if !args.as_object().is_some_and(|a| a.is_empty()) {
            return Err("This tool does not take arguments.".into());
        }
        match name {
            "discover" => Ok(json!({
                "default_source":"synthetic","window_enabled":self.allow_window,
                "window_requires_local_confirmation_and_portal":true,"audio":false,
                "network":false,"file_transfer":false,"max_seconds":recorder::MAX_SECONDS,
            })),
            "record_status" => Ok(self.snapshot().await),
            "record_stop" => {
                self.snapshot().await;
                if let Some(job) = &self.job {
                    job.stop.send_replace(true);
                }
                Ok(self.snapshot().await)
            }
            _ => Err("Unknown tool.".into()),
        }
    }

    fn definitions(&self) -> Value {
        let no_args = json!({"type":"object","properties":{},"additionalProperties":false});
        let sources = if self.allow_window {
            json!(["synthetic", "window"])
        } else {
            json!(["synthetic"])
        };
        json!({"tools":[
            {"name":"discover","description":"Show this recorder's modes and local consent boundary.","inputSchema":no_args},
            {"name":"record_start","description":"Begin a generated demo clip, or request one local window with human consent. Does not return media.","inputSchema":{
                "type":"object","properties":{"source":{"type":"string","enum":sources,"default":"synthetic"},"max_seconds":{"type":"integer","minimum":1,"maximum":recorder::MAX_SECONDS}},
                "additionalProperties":false
            }},
            {"name":"record_status","description":"Check the current local recording status.","inputSchema":no_args},
            {"name":"record_stop","description":"Stop and finalize only this client session's recording.","inputSchema":no_args},
        ]})
    }

    async fn dispatch(&mut self, msg: Value) -> Option<Value> {
        let id = msg
            .get("id")
            .filter(|id| id.is_i64() || id.is_u64() || id.is_string());
        if msg.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Some(error(id, -32600, "Invalid Request"));
        }
        if msg.get("id").is_some() && id.is_none() {
            return Some(error(None, -32600, "Invalid Request ID"));
        }
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            return Some(error(id, -32600, "Invalid Request"));
        };
        // Notifications do not trigger recordings or other tools.
        if id.is_none() && method == "notifications/initialized" && self.announced {
            self.initialized = true;
            return None;
        }
        let id = id?;
        let result = match method {
            "initialize" if !self.announced => {
                if !msg
                    .pointer("/params/protocolVersion")
                    .is_some_and(Value::is_string)
                    || !msg
                        .pointer("/params/capabilities")
                        .is_some_and(Value::is_object)
                    || !msg
                        .pointer("/params/clientInfo/name")
                        .is_some_and(Value::is_string)
                    || !msg
                        .pointer("/params/clientInfo/version")
                        .is_some_and(Value::is_string)
                {
                    return Some(error(Some(id), -32602, "Invalid initialize parameters."));
                }
                self.announced = true;
                let requested = msg
                    .pointer("/params/protocolVersion")
                    .and_then(Value::as_str);
                let protocol = match requested {
                    Some(v @ ("2024-11-05" | "2025-03-26" | "2025-06-18")) => v,
                    _ => MCP_VERSION,
                };
                json!({"protocolVersion":protocol,"serverInfo":{"name":NAME,"version":VERSION},"capabilities":{"tools":{}}})
            }
            "ping" => json!({}),
            "tools/list" if self.initialized => self.definitions(),
            "tools/call" if self.initialized => {
                let Some(name) = msg.pointer("/params/name").and_then(Value::as_str) else {
                    return Some(error(Some(id), -32602, "A tool name is required."));
                };
                if !matches!(
                    name,
                    "discover" | "record_start" | "record_status" | "record_stop"
                ) {
                    return Some(error(Some(id), -32602, "Unknown tool."));
                }
                let empty = json!({});
                let args = msg.pointer("/params/arguments").unwrap_or(&empty);
                let (result, is_error) = match self.tool(name, args).await {
                    Ok(result) => (result, false),
                    Err(err) => (json!({"error":err.to_string()}), true),
                };
                json!({"content":[{"type":"text","text":result.to_string()}],"isError":is_error})
            }
            _ => {
                return Some(error(
                    Some(id),
                    -32601,
                    "Unknown method or server not initialized.",
                ));
            }
        };
        Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
    }

    async fn close(mut self) {
        if let Some(job) = self.job.take() {
            job.stop.send_replace(true);
            let mut task = job.complete;
            if tokio::time::timeout(std::time::Duration::from_secs(12), &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
    }
}

fn error(id: Option<&Value>, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

async fn read_message(reader: &mut (impl AsyncBufRead + Unpin)) -> AppResult<Option<Vec<u8>>> {
    let mut result = Vec::new();
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            if result.is_empty() {
                return Ok(None);
            }
            return Err("MCP requires newline-terminated messages.".into());
        }
        let newline = buf.iter().position(|b| *b == b'\n');
        let take = newline.unwrap_or(buf.len());
        if result.len() + take > MAX_LINE {
            return Err("MCP message exceeds the 32 KiB limit.".into());
        }
        result.extend_from_slice(&buf[..take]);
        reader.consume(take + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(Some(result));
        }
    }
}

pub async fn serve(allow_window: bool, mut interrupt: watch::Receiver<bool>) -> AppResult<()> {
    let mut server = Server {
        allow_window,
        ..Server::default()
    };
    let mut input = BufReader::new(tokio::io::stdin());
    let mut output = tokio::io::stdout();
    let transfer = async {
        while let Some(line) = read_message(&mut input).await? {
            let reply = match serde_json::from_slice(&line) {
                Ok(body) => server.dispatch(body).await,
                Err(_) => Some(error(None, -32700, "Parse error")),
            };
            if let Some(reply) = reply {
                let mut line = serde_json::to_vec(&reply)?;
                line.push(b'\n');
                output.write_all(&line).await?;
                output.flush().await?;
            }
        }
        Ok(())
    };
    let result = tokio::select! {
        result = transfer => result,
        _ = wait_for_stop(&mut interrupt) => Ok(()),
    };
    server.close().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn injection_and_silent_real_capture_are_rejected() {
        let mut server = Server::default();
        assert!(server.start(&json!({"path":"/dev/null"})).await.is_err());
        assert!(server.start(&json!({"source":"window"})).await.is_err());
        assert!(
            server
                .start(&json!({"source":"https://example.com"}))
                .await
                .is_err()
        );
        assert!(server.start(&json!({"max_seconds":301})).await.is_err());
        let ignored = server
            .dispatch(
                json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"record_start"}}),
            )
            .await;
        assert!(ignored.is_none() && server.job.is_none());
    }

    #[tokio::test]
    async fn input_has_an_actual_size_bound() {
        let long = vec![b' '; MAX_LINE + 1];
        assert!(read_message(&mut long.as_slice()).await.is_err());
        assert_eq!(
            read_message(&mut b"{}\n".as_slice()).await.unwrap(),
            Some(b"{}".to_vec())
        );
    }
}
