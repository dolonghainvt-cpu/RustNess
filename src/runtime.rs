//! Bộ điều phối: đăng ký agent, hộp thư, tạo agent con, và gom kết quả.
//!
//! Mỗi agent chạy trên một luồng riêng. Agent con gửi kết quả về cha khi kết thúc
//! (kind = "result" hoặc "error"). Giới hạn: `max_agents`, `max_depth`, và các slot VM.

use crate::agent;
use crate::config::Config;
use crate::llm::LlmClient;
use crate::log::Logger;
use crate::vm::Slots;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Running,
    Done,
    Failed,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Running => "đang chạy",
            Status::Done => "hoàn thành",
            Status::Failed => "lỗi",
        }
    }
}

pub struct Message {
    pub from: String,
    /// "message" | "result" | "error"
    pub kind: String,
    pub content: String,
}

pub struct Inbox {
    queue: Mutex<VecDeque<Message>>,
    cv: Condvar,
}

impl Inbox {
    fn new() -> Inbox {
        Inbox {
            queue: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
        }
    }

    fn push(&self, msg: Message) {
        self.queue.lock().unwrap().push_back(msg);
        self.cv.notify_all();
    }

    pub fn drain(&self) -> Vec<Message> {
        let mut q = self.queue.lock().unwrap();
        let v: Vec<Message> = q.drain(..).collect();
        v
    }

    /// Chờ tối đa `timeout` cho tin nhắn đầu tiên, rồi lấy toàn bộ hàng đợi.
    pub fn wait(&self, timeout: Duration) -> Vec<Message> {
        let mut q = self.queue.lock().unwrap();
        if q.is_empty() {
            let (guard, _) = self.cv.wait_timeout(q, timeout).unwrap();
            q = guard;
        }
        let v: Vec<Message> = q.drain(..).collect();
        v
    }
}

pub struct AgentRecord {
    pub id: String,
    pub parent: Option<String>,
    pub role: String,
    pub goal: String,
    pub depth: u32,
    pub status: Status,
    pub result: Option<String>,
    pub children: Vec<String>,
    pub inbox: Arc<Inbox>,
    handle: Option<JoinHandle<()>>,
}

pub struct Runtime {
    pub cfg: Config,
    pub llm: Arc<dyn LlmClient>,
    pub log: Logger,
    pub slots: Slots,
    agents: Mutex<HashMap<String, AgentRecord>>,
    port_counter: AtomicUsize,
}

impl Runtime {
    pub fn new(cfg: Config, llm: Arc<dyn LlmClient>, log: Logger) -> Arc<Runtime> {
        let slots = Slots::new(cfg.max_running_vms, cfg.max_vms);
        Arc::new(Runtime {
            cfg,
            llm,
            log,
            slots,
            agents: Mutex::new(HashMap::new()),
            port_counter: AtomicUsize::new(0),
        })
    }

    /// Cấp cổng SSH cục bộ duy nhất cho mỗi VM.
    pub fn next_port(&self) -> u16 {
        let n = self.port_counter.fetch_add(1, Ordering::SeqCst);
        self.cfg.ssh_base_port.wrapping_add(n as u16)
    }

    /// Tạo agent mới (có thể là agent con của `parent`) và khởi chạy luồng của nó.
    pub fn spawn_agent(self: &Arc<Self>, parent: Option<&str>, role: &str, goal: &str) -> Result<String, String> {
        let inbox = Arc::new(Inbox::new());
        let (id, depth) = {
            let mut agents = self.agents.lock().unwrap();
            if agents.len() >= self.cfg.max_agents {
                return Err(format!("đã đạt giới hạn {} agent (RUSTNESS_MAX_AGENTS)", self.cfg.max_agents));
            }
            let depth = match parent {
                Some(p) => match agents.get(p) {
                    Some(r) => r.depth + 1,
                    None => return Err(format!("không có agent cha '{}'", p)),
                },
                None => 0,
            };
            if depth > self.cfg.max_depth {
                return Err(format!("vượt độ sâu tối đa {} (RUSTNESS_MAX_DEPTH)", self.cfg.max_depth));
            }
            let id = format!("a{}", agents.len() + 1);
            if let Some(p) = parent {
                if let Some(pr) = agents.get_mut(p) {
                    pr.children.push(id.clone());
                }
            }
            agents.insert(
                id.clone(),
                AgentRecord {
                    id: id.clone(),
                    parent: parent.map(|p| p.to_string()),
                    role: role.to_string(),
                    goal: goal.to_string(),
                    depth,
                    status: Status::Running,
                    result: None,
                    children: Vec::new(),
                    inbox: Arc::clone(&inbox),
                    handle: None,
                },
            );
            (id, depth)
        };

        self.log.event(
            &id,
            "spawn",
            &format!(
                "vai trò={} cha={} độ sâu={} | {}",
                role,
                parent.unwrap_or("-"),
                depth,
                goal
            ),
        );

        let rt = Arc::clone(self);
        let agent_id = id.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("agent-{}", id))
            .stack_size(16 * 1024 * 1024)
            .spawn(move || agent::run_agent(rt, agent_id));
        match spawned {
            Ok(handle) => {
                let mut agents = self.agents.lock().unwrap();
                if let Some(r) = agents.get_mut(&id) {
                    r.handle = Some(handle);
                }
                Ok(id)
            }
            Err(e) => {
                let mut agents = self.agents.lock().unwrap();
                if let Some(r) = agents.get_mut(&id) {
                    r.status = Status::Failed;
                    r.result = Some(format!("không tạo được luồng: {}", e));
                }
                Err(e.to_string())
            }
        }
    }

    /// Hồ sơ cần thiết để agent bắt đầu chạy.
    pub fn profile(&self, id: &str) -> Option<(String, String, u32, Arc<Inbox>)> {
        let agents = self.agents.lock().unwrap();
        let r = agents
            .get(id)
            .map(|r| (r.role.clone(), r.goal.clone(), r.depth, Arc::clone(&r.inbox)));
        r
    }

    /// Gửi tin nhắn vào hộp thư của agent `to` đang chạy.
    pub fn send(&self, from: &str, to: &str, kind: &str, content: &str) -> Result<(), String> {
        let inbox = {
            let agents = self.agents.lock().unwrap();
            let r = match agents.get(to) {
                Some(r) if r.status == Status::Running => Ok(Arc::clone(&r.inbox)),
                Some(_) => Err(format!("agent {} đã kết thúc", to)),
                None => Err(format!("không tồn tại agent {}", to)),
            };
            r?
        };
        inbox.push(Message {
            from: from.to_string(),
            kind: kind.to_string(),
            content: content.to_string(),
        });
        self.log.event(from, "message", &format!("→ {} [{}]: {}", to, kind, content));
        Ok(())
    }

    pub fn parent_of(&self, id: &str) -> Option<String> {
        let agents = self.agents.lock().unwrap();
        let p = agents.get(id).and_then(|r| r.parent.clone());
        p
    }

    /// Danh sách con còn đang chạy của `id`.
    pub fn running_children(&self, id: &str) -> Vec<String> {
        let agents = self.agents.lock().unwrap();
        let v: Vec<String> = match agents.get(id) {
            Some(r) => r
                .children
                .iter()
                .filter(|c| agents.get(c.as_str()).map(|x| x.status == Status::Running).unwrap_or(false))
                .cloned()
                .collect(),
            None => Vec::new(),
        };
        v
    }

    pub fn outcome(&self, id: &str) -> Option<(Status, Option<String>)> {
        let agents = self.agents.lock().unwrap();
        let r = agents.get(id).map(|r| (r.status, r.result.clone()));
        r
    }

    pub fn summary(&self) -> String {
        let agents = self.agents.lock().unwrap();
        let mut recs: Vec<&AgentRecord> = agents.values().collect();
        recs.sort_by(|a, b| (a.id.len(), a.id.as_str()).cmp(&(b.id.len(), b.id.as_str())));
        let mut out = String::new();
        for r in recs {
            out.push_str(&format!(
                "- {} | vai trò: {} | cha: {} | trạng thái: {} | nhiệm vụ: {}\n",
                r.id,
                r.role,
                r.parent.as_deref().unwrap_or("-"),
                r.status.label(),
                r.goal.lines().next().unwrap_or("")
            ));
        }
        if out.is_empty() {
            "(chưa có agent)".to_string()
        } else {
            out
        }
    }

    /// Đánh dấu agent kết thúc và gửi kết quả về cho cha (nếu có).
    pub fn complete(&self, id: &str, outcome: Result<String, String>) {
        let parent = {
            let mut agents = self.agents.lock().unwrap();
            let p = match agents.get_mut(id) {
                Some(r) => {
                    match &outcome {
                        Ok(text) => {
                            r.status = Status::Done;
                            r.result = Some(text.clone());
                        }
                        Err(e) => {
                            r.status = Status::Failed;
                            r.result = Some(e.clone());
                        }
                    }
                    r.parent.clone()
                }
                None => None,
            };
            p
        };
        let (kind, text) = match outcome {
            Ok(t) => ("result", t),
            Err(e) => ("error", e),
        };
        self.log.event(id, "finished", &format!("[{}] {}", kind, text));
        if let Some(p) = parent {
            if let Err(e) = self.send(id, &p, kind, &text) {
                self.log.event(id, "warn", &format!("không gửi được kết quả cho {}: {}", p, e));
            }
        }
    }

    /// Chờ đến khi mọi agent (kể cả agent con được tạo động) kết thúc.
    pub fn join_all(&self) {
        loop {
            let (handles, all_done) = {
                let mut agents = self.agents.lock().unwrap();
                let handles: Vec<JoinHandle<()>> = agents.values_mut().filter_map(|r| r.handle.take()).collect();
                let all_done = agents.values().all(|r| r.status != Status::Running);
                (handles, all_done)
            };
            if handles.is_empty() {
                if all_done {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            } else {
                for h in handles {
                    let _ = h.join();
                }
            }
        }
    }
}
