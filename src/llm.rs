//! Client cho API chat tương thích OpenAI (tool calling).
//!
//! Gọi HTTPS qua `curl`. Khóa API và body được đưa qua file cấu hình tạm có quyền 0600,
//! không xuất hiện trên dòng lệnh (không lộ qua `ps`).

use crate::config::Config;
use crate::json::{self, Json};
use crate::util::{now_nanos, run_timeout, truncate, write_private};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

pub struct LlmReply {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    /// Message assistant nguyên bản, dùng để đưa lại vào lịch sử hội thoại.
    pub raw_message: Json,
}

pub trait LlmClient: Send + Sync {
    fn chat(&self, messages: &[Json], tools: &Json) -> Result<LlmReply, String>;
}

pub struct OpenAiCompatible {
    url: String,
    model: String,
    api_key: String,
    timeout: u64,
    tmp: PathBuf,
}

impl OpenAiCompatible {
    pub fn new(cfg: &Config) -> OpenAiCompatible {
        OpenAiCompatible {
            url: cfg.llm_url.clone(),
            model: cfg.llm_model.clone(),
            api_key: cfg.llm_api_key.clone(),
            timeout: cfg.llm_timeout,
            tmp: cfg.home.join("tmp"),
        }
    }

    fn post(&self, body: &str) -> Result<String, String> {
        std::fs::create_dir_all(&self.tmp).map_err(|e| e.to_string())?;
        let tag = format!("{}-{}", std::process::id(), now_nanos());
        let body_file = self.tmp.join(format!("req-{}.json", tag));
        let cfg_file = self.tmp.join(format!("curl-{}.cfg", tag));
        write_private(&body_file, body.as_bytes())?;
        let curl_cfg = format!(
            "url = \"{}\"\nrequest = \"POST\"\nheader = \"Content-Type: application/json\"\nheader = \"Authorization: Bearer {}\"\ndata-binary = \"@{}\"\nsilent\nshow-error\nmax-time = {}\nwrite-out = \"\\n%{{http_code}}\"\n",
            esc(&self.url),
            esc(&self.api_key),
            esc(&body_file.to_string_lossy()),
            self.timeout
        );
        let written = write_private(&cfg_file, curl_cfg.as_bytes());
        if let Err(e) = written {
            let _ = std::fs::remove_file(&body_file);
            return Err(e);
        }

        let mut cmd = Command::new("curl");
        cmd.arg("-K").arg(&cfg_file);
        let res = run_timeout(&mut cmd, None, Duration::from_secs(self.timeout + 15));
        let _ = std::fs::remove_file(&body_file);
        let _ = std::fs::remove_file(&cfg_file);

        let out = res?;
        if out.status != Some(0) {
            return Err(format!("curl lỗi (exit {:?}): {}", out.status, truncate(&out.stderr, 500)));
        }
        let text = out.stdout;
        let idx = text.rfind('\n').ok_or("phản hồi HTTP không hợp lệ")?;
        let code = text[idx + 1..].trim().to_string();
        let payload = text[..idx].to_string();
        if code.starts_with('2') {
            Ok(payload)
        } else {
            Err(format!("HTTP {}: {}", code, truncate(&payload, 800)))
        }
    }
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn parse_reply(text: &str) -> Result<LlmReply, String> {
    let v = json::parse(text)?;
    if let Some(err) = v.get("error") {
        let msg = err
            .get("message")
            .and_then(|m| m.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| err.to_json_string());
        return Err(format!("API lỗi: {}", msg));
    }
    let msg = v
        .get("choices")
        .and_then(|c| c.as_arr())
        .and_then(|a| a.first())
        .and_then(|c| c.get("message"))
        .ok_or("phản hồi không có choices[0].message")?;

    let content = msg.get("content").and_then(|c| c.as_str()).map(|s| s.to_string());
    let mut tool_calls = Vec::new();
    if let Some(arr) = msg.get("tool_calls").and_then(|t| t.as_arr()) {
        for tc in arr {
            let f = tc.get("function");
            let name = f
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            let arguments = f
                .and_then(|f| f.get("arguments"))
                .and_then(|a| a.as_str())
                .unwrap_or("{}")
                .to_string();
            let id = tc.get("id").and_then(|i| i.as_str()).unwrap_or("call").to_string();
            tool_calls.push(ToolCall { id, name, arguments });
        }
    }
    Ok(LlmReply {
        content,
        tool_calls,
        raw_message: msg.clone(),
    })
}

impl LlmClient for OpenAiCompatible {
    fn chat(&self, messages: &[Json], tools: &Json) -> Result<LlmReply, String> {
        let body = json::obj(vec![
            ("model", json::s(self.model.as_str())),
            ("messages", Json::Arr(messages.to_vec())),
            ("tools", tools.clone()),
            ("tool_choice", json::s("auto")),
        ])
        .to_json_string();

        let mut last = String::from("không rõ lỗi");
        for attempt in 0..3u32 {
            match self.post(&body).and_then(|t| parse_reply(&t)) {
                Ok(reply) => return Ok(reply),
                Err(e) => {
                    last = e;
                    if attempt < 2 {
                        std::thread::sleep(Duration::from_secs(2u64.pow(attempt + 1)));
                    }
                }
            }
        }
        Err(format!("gọi LLM thất bại sau 3 lần: {}", last))
    }
}
