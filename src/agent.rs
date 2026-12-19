//! Vòng lặp của một agent: hỏi LLM, thực thi công cụ trên VM riêng, và xử lý hộp thư.
//!
//! Chính sách VM:
//! - VM chỉ được tạo khi agent gọi công cụ cần máy ảo (lazy).
//! - VM được TẠM DỪNG (QMP stop) trước mỗi lượt gọi LLM và khi chờ tin nhắn,
//!   nên slot "VM đang chạy" chỉ bị giữ khi thực sự thực thi lệnh. Điều này tránh
//!   deadlock khi cha chờ con.
//! - VM bị hủy khi agent kết thúc.

use crate::json::{self, Json};
use crate::runtime::{Inbox, Message, Runtime};
use crate::tools;
use crate::util::{shell_quote, truncate, Output};
use crate::vm::Vm;
use std::sync::Arc;
use std::time::Duration;

const HISTORY_LIMIT: usize = 80;
const OUTPUT_LIMIT: usize = 6000;

enum ToolResult {
    Text(String),
    Finish(Result<String, String>),
}

pub struct Agent {
    rt: Arc<Runtime>,
    id: String,
    role: String,
    goal: String,
    depth: u32,
    inbox: Arc<Inbox>,
    vm: Option<Vm>,
    /// true khi VM đang chạy và agent đang giữ slot "VM đang chạy".
    holds_slot: bool,
    /// true khi đã giữ một chỗ "VM tồn tại" (phải trả lại khi shutdown).
    live_reserved: bool,
    messages: Vec<Json>,
    steps: u32,
}

/// Điểm vào của luồng agent.
pub fn run_agent(rt: Arc<Runtime>, id: String) {
    let (role, goal, depth, inbox) = match rt.profile(&id) {
        Some(p) => p,
        None => {
            rt.complete(&id, Err("không tìm thấy hồ sơ agent".to_string()));
            return;
        }
    };
    let mut agent = Agent {
        rt: Arc::clone(&rt),
        id: id.clone(),
        role,
        goal,
        depth,
        inbox,
        vm: None,
        holds_slot: false,
        live_reserved: false,
        messages: Vec::new(),
        steps: 0,
    };
    let outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| agent.run())) {
        Ok(r) => r,
        Err(_) => Err("agent gặp panic".to_string()),
    };
    agent.shutdown();
    rt.complete(&id, outcome);
}

fn user_msg(text: &str) -> Json {
    json::obj(vec![("role", json::s("user")), ("content", json::s(text))])
}

fn role_of(m: &Json) -> &str {
    m.get("role").and_then(|r| r.as_str()).unwrap_or("")
}

fn format_message(m: &Message) -> String {
    let label = match m.kind.as_str() {
        "result" => "kết quả",
        "error" => "lỗi",
        _ => "tin nhắn",
    };
    format!("[{} từ {}]: {}", label, m.from, m.content)
}

fn arg_str(args: &Json, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("thiếu tham số chuỗi '{}'", key))
}

fn arg_u64(args: &Json, key: &str, default: u64) -> u64 {
    args.get(key)
        .and_then(|v| v.as_f64())
        .map(|n| if n < 0.0 { 0 } else { n as u64 })
        .unwrap_or(default)
}

fn format_output(out: &Output) -> String {
    let status = if out.timed_out {
        "timeout".to_string()
    } else {
        out.status.map(|c| c.to_string()).unwrap_or_else(|| "signal".to_string())
    };
    format!(
        "exit_code: {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        status,
        truncate(&out.stdout, OUTPUT_LIMIT),
        truncate(&out.stderr, OUTPUT_LIMIT)
    )
}

impl Agent {
    fn run(&mut self) -> Result<String, String> {
        self.messages.push(json::obj(vec![
            ("role", json::s("system")),
            ("content", json::s(self.system_prompt())),
        ]));
        self.messages.push(user_msg(&format!("Nhiệm vụ của bạn:\n{}", self.goal)));
        let tools = tools::schemas();

        loop {
            self.pull_inbox();
            if self.steps >= self.rt.cfg.max_steps {
                return Err(format!("đã đạt giới hạn {} bước", self.rt.cfg.max_steps));
            }
            self.steps += 1;
            self.trim_history();
            // Không giữ slot VM trong lúc chờ LLM suy nghĩ.
            self.suspend_vm();

            let reply = self.rt.llm.chat(&self.messages, &tools)?;
            self.messages.push(reply.raw_message.clone());

            if reply.tool_calls.is_empty() {
                let live = self.rt.running_children(&self.id);
                if live.is_empty() {
                    return Ok(reply.content.unwrap_or_default());
                }
                self.rt
                    .log
                    .event(&self.id, "wait", &format!("chờ agent con: {}", live.join(", ")));
                self.wait_and_pull(Duration::from_secs(300));
                continue;
            }

            for call in reply.tool_calls {
                let args = json::parse(&call.arguments).unwrap_or(Json::Obj(Default::default()));
                self.rt
                    .log
                    .event(&self.id, "tool", &format!("{}({})", call.name, call.arguments));
                match self.dispatch(&call.name, &args) {
                    Ok(ToolResult::Text(text)) => self.push_tool(&call.id, &text),
                    Ok(ToolResult::Finish(res)) => return res,
                    Err(e) => self.push_tool(&call.id, &format!("ERROR: {}", e)),
                }
            }
        }
    }

    fn system_prompt(&self) -> String {
        format!(
            "Bạn là agent '{id}' trong hệ thống RustNess (vai trò: {role}, độ sâu: {depth}/{maxd}).\n\
Môi trường:\n\
- Bạn có một máy ảo Arch Linux RIÊNG, đăng nhập bằng user 'agent' (sudo không cần mật khẩu; dùng pacman để cài gói). Máy ảo được tạo khi bạn gọi công cụ cần nó lần đầu và bị hủy khi bạn kết thúc.\n\
- Thư mục làm việc mặc định: /home/agent.\n\
- Bạn có thể tạo agent con (spawn_agent) cho các phần việc độc lập; mỗi agent con có máy ảo riêng. Chỉ chia việc khi thật sự hữu ích và không tạo quá nhiều agent.\n\
- Kết quả của agent con sẽ tự động gửi về bạn. Dùng wait_message khi không còn việc gì để làm trong lúc chờ.\n\
- Không gọi finish khi còn agent con đang chạy.\n\
- Bạn có tối đa {steps} bước. Hãy làm gọn, đúng trọng tâm.\n\
- Khi xong, gọi finish với kết quả rõ ràng. Viết kết quả bằng tiếng Việt trừ khi nhiệm vụ yêu cầu khác.",
            id = self.id,
            role = self.role,
            depth = self.depth,
            maxd = self.rt.cfg.max_depth,
            steps = self.rt.cfg.max_steps,
        )
    }

    fn push_tool(&mut self, call_id: &str, text: &str) {
        self.messages.push(json::obj(vec![
            ("role", json::s("tool")),
            ("tool_call_id", json::s(call_id)),
            ("content", json::s(text)),
        ]));
    }

    fn pull_inbox(&mut self) {
        for m in self.inbox.drain() {
            self.messages.push(user_msg(&format_message(&m)));
        }
    }

    fn wait_and_collect(&mut self, timeout: Duration) -> Vec<Message> {
        self.suspend_vm();
        self.inbox.wait(timeout)
    }

    fn wait_and_pull(&mut self, timeout: Duration) {
        let msgs = self.wait_and_collect(timeout);
        for m in msgs {
            self.messages.push(user_msg(&format_message(&m)));
        }
    }

    /// Lược bớt lịch sử cũ, giữ system prompt và nhiệm vụ gốc; không cắt giữa một lượt tool.
    fn trim_history(&mut self) {
        if self.messages.len() <= HISTORY_LIMIT {
            return;
        }
        let mut start = self.messages.len() - HISTORY_LIMIT / 2;
        while start < self.messages.len() && role_of(&self.messages[start]) == "tool" {
            start += 1;
        }
        let mut kept: Vec<Json> = self.messages[..2].to_vec();
        kept.push(user_msg("[Đã lược bớt lịch sử cũ để tiết kiệm ngữ cảnh.]"));
        kept.extend_from_slice(&self.messages[start..]);
        self.messages = kept;
    }

    fn dispatch(&mut self, name: &str, args: &Json) -> Result<ToolResult, String> {
        match name {
            "shell" => self.tool_shell(args).map(ToolResult::Text),
            "read_file" => self.tool_read(args).map(ToolResult::Text),
            "write_file" => self.tool_write(args).map(ToolResult::Text),
            "spawn_agent" => self.tool_spawn(args).map(ToolResult::Text),
            "send_message" => self.tool_send(args).map(ToolResult::Text),
            "wait_message" => self.tool_wait(args).map(ToolResult::Text),
            "list_agents" => Ok(ToolResult::Text(self.rt.summary())),
            "finish" => self.tool_finish(args),
            other => Err(format!("không có công cụ tên '{}'", other)),
        }
    }

    // -- Công cụ ------------------------------------------------------------

    fn tool_shell(&mut self, args: &Json) -> Result<String, String> {
        let command = arg_str(args, "command")?;
        let timeout = arg_u64(args, "timeout_secs", 120).clamp(1, 1800);
        self.ensure_vm()?;
        let vm = self.vm.as_ref().ok_or("VM chưa sẵn sàng")?;
        let out = vm.exec(&command, Duration::from_secs(timeout))?;
        Ok(format_output(&out))
    }

    fn tool_read(&mut self, args: &Json) -> Result<String, String> {
        let path = arg_str(args, "path")?;
        self.ensure_vm()?;
        let vm = self.vm.as_ref().ok_or("VM chưa sẵn sàng")?;
        let out = vm.exec(&format!("cat -- {}", shell_quote(&path)), Duration::from_secs(60))?;
        if out.status != Some(0) {
            return Ok(format_output(&out));
        }
        Ok(truncate(&out.stdout, OUTPUT_LIMIT * 2))
    }

    fn tool_write(&mut self, args: &Json) -> Result<String, String> {
        let path = arg_str(args, "path")?;
        let content = arg_str(args, "content")?;
        self.ensure_vm()?;
        let vm = self.vm.as_ref().ok_or("VM chưa sẵn sàng")?;
        let out = vm.write_file(&path, content.as_bytes(), Duration::from_secs(120))?;
        if out.status == Some(0) {
            Ok(format!("Đã ghi {} byte vào {}", content.len(), path))
        } else {
            Ok(format_output(&out))
        }
    }

    fn tool_spawn(&mut self, args: &Json) -> Result<String, String> {
        let role = arg_str(args, "role")?;
        let goal = arg_str(args, "goal")?;
        let context = args.get("context").and_then(|v| v.as_str()).unwrap_or("");
        let full_goal = if context.trim().is_empty() {
            goal
        } else {
            format!("{}\n\nBối cảnh từ agent cha ({}):\n{}", goal, self.id, context)
        };
        let child = self.rt.spawn_agent(Some(self.id.as_str()), &role, &full_goal)?;
        Ok(format!(
            "Đã tạo agent con {} (vai trò: {}). Kết quả sẽ tự gửi về khi nó hoàn thành; dùng wait_message để chờ.",
            child, role
        ))
    }

    fn tool_send(&mut self, args: &Json) -> Result<String, String> {
        let to_raw = arg_str(args, "to")?;
        let content = arg_str(args, "content")?;
        let to = if to_raw == "parent" {
            self.rt
                .parent_of(&self.id)
                .ok_or("agent này không có cha (là root)")?
        } else {
            to_raw
        };
        self.rt.send(&self.id, &to, "message", &content)?;
        Ok(format!("Đã gửi tin nhắn tới {}", to))
    }

    fn tool_wait(&mut self, args: &Json) -> Result<String, String> {
        let timeout = arg_u64(args, "timeout_secs", 300).clamp(1, 1800);
        let msgs = self.wait_and_collect(Duration::from_secs(timeout));
        if msgs.is_empty() {
            return Ok(format!("Không có tin nhắn mới sau {} giây.", timeout));
        }
        let parts: Vec<String> = msgs.iter().map(format_message).collect();
        Ok(parts.join("\n\n"))
    }

    fn tool_finish(&mut self, args: &Json) -> Result<ToolResult, String> {
        let result = arg_str(args, "result")?;
        let success = args.get("success").map(|v| matches!(v, Json::Bool(true))).unwrap_or(true);
        let live = self.rt.running_children(&self.id);
        if !live.is_empty() {
            return Ok(ToolResult::Text(format!(
                "Chưa thể kết thúc: còn agent con đang chạy ({}). Hãy dùng wait_message để nhận kết quả trước.",
                live.join(", ")
            )));
        }
        Ok(ToolResult::Finish(if success { Ok(result) } else { Err(result) }))
    }

    // -- Quản lý VM và slot --------------------------------------------------

    fn acquire_slot(&mut self) -> Result<(), String> {
        self.rt.slots.acquire_running(Duration::from_secs(900))?;
        self.holds_slot = true;
        Ok(())
    }

    /// Bảo đảm có VM đang chạy: tạo mới (lần đầu) hoặc tiếp tục (nếu đang tạm dừng).
    fn ensure_vm(&mut self) -> Result<(), String> {
        if self.vm.is_none() {
            if !self.rt.slots.reserve_live() {
                return Err(format!(
                    "đã đạt giới hạn {} VM tồn tại đồng thời (RUSTNESS_MAX_VMS); không cấp được VM cho {}",
                    self.rt.cfg.max_vms, self.id
                ));
            }
            self.live_reserved = true;
            let port = self.rt.next_port();
            let name = format!("rn{}-{}", std::process::id(), self.id);
            let mut vm = Vm::new(&self.rt.cfg, &name, port);
            if let Err(e) = self.acquire_slot() {
                self.shutdown();
                return Err(e);
            }
            self.rt
                .log
                .event(&self.id, "vm", &format!("khởi động VM {} (cổng SSH {})", name, port));
            let boot_timeout = self.rt.cfg.vm_boot_timeout;
            let boot = vm.boot().and_then(|_| vm.wait_ssh(Duration::from_secs(boot_timeout)));
            if let Err(e) = boot {
                vm.destroy();
                self.shutdown();
                return Err(format!("không khởi động được VM: {}", e));
            }
            self.vm = Some(vm);
            self.rt.log.event(&self.id, "vm", "VM đã sẵn sàng (Arch Linux)");
        } else if !self.holds_slot {
            self.acquire_slot()?;
            let res = match self.vm.as_mut() {
                Some(vm) => vm.resume(),
                None => Err("VM không tồn tại".to_string()),
            };
            if let Err(e) = res {
                self.shutdown();
                return Err(format!("không tiếp tục được VM: {}", e));
            }
        }
        Ok(())
    }

    /// Tạm dừng VM và trả slot "đang chạy" (nếu đang giữ).
    fn suspend_vm(&mut self) {
        if !self.holds_slot {
            return;
        }
        let res = match self.vm.as_mut() {
            Some(vm) => vm.suspend(),
            None => Ok(()),
        };
        match res {
            Ok(()) => {
                self.holds_slot = false;
                self.rt.slots.release_running();
            }
            Err(e) => self
                .rt
                .log
                .event(&self.id, "warn", &format!("không tạm dừng được VM: {}", e)),
        }
    }

    /// Hủy VM và trả mọi slot. Gọi an toàn nhiều lần.
    fn shutdown(&mut self) {
        if let Some(mut vm) = self.vm.take() {
            vm.destroy();
            self.rt.log.event(&self.id, "vm", "đã hủy VM");
        }
        if self.holds_slot {
            self.rt.slots.release_running();
            self.holds_slot = false;
        }
        if self.live_reserved {
            self.rt.slots.release_live();
            self.live_reserved = false;
        }
    }
}
