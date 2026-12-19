//! RustNess: harness chạy nhiều AI agent tự phân việc.
//! Mỗi agent được cấp một máy ảo Arch Linux riêng (QEMU/KVM) trên máy chủ.

mod agent;
mod config;
mod json;
mod llm;
mod log;
mod runtime;
mod tools;
mod util;
mod vm;

use config::Config;
use llm::{LlmClient, OpenAiCompatible};
use log::Logger;
use runtime::{Runtime, Status};
use std::process::Command;
use std::sync::Arc;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match dispatch(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("lỗi: {}", e);
            1
        }
    };
    std::process::exit(code);
}

fn dispatch(args: &[String]) -> Result<i32, String> {
    match args.first().map(|s| s.as_str()).unwrap_or("help") {
        "run" => cmd_run(&args[1..]),
        "init" => cmd_init(),
        "check" => cmd_check(),
        "clean" => cmd_clean(),
        "help" | "-h" | "--help" => {
            print_help();
            Ok(0)
        }
        other => Err(format!("lệnh không hợp lệ '{}'. Dùng 'rustness help' để xem hướng dẫn.", other)),
    }
}

fn cmd_run(args: &[String]) -> Result<i32, String> {
    let mut goal: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--goal" => {
                let v = args.get(i + 1).ok_or("--goal cần một giá trị")?;
                goal = Some(v.clone());
                i += 2;
            }
            "--goal-file" => {
                let p = args.get(i + 1).ok_or("--goal-file cần một đường dẫn")?;
                let text = std::fs::read_to_string(p).map_err(|e| format!("không đọc được {}: {}", p, e))?;
                goal = Some(text);
                i += 2;
            }
            other => return Err(format!("tham số không hợp lệ: {}", other)),
        }
    }
    let goal = goal.ok_or("cần --goal \"...\" hoặc --goal-file <đường dẫn>")?;
    if goal.trim().is_empty() {
        return Err("nhiệm vụ trống".into());
    }

    let cfg = Config::from_env()?;
    cfg.require_llm()?;
    std::fs::create_dir_all(cfg.home.join("logs")).map_err(|e| e.to_string())?;
    let log_path = cfg.home.join("logs").join(format!("run-{}.jsonl", util::now_secs()));
    let log = Logger::open(&log_path)?;
    eprintln!("Nhật ký sự kiện: {}", log_path.display());
    eprintln!(
        "Giới hạn: agent={} độ sâu={} VM đang chạy={} VM tồn tại={} bước/agent={} KVM={}",
        cfg.max_agents,
        cfg.max_depth,
        cfg.max_running_vms,
        cfg.max_vms,
        cfg.max_steps,
        cfg.kvm
    );

    let llm: Arc<dyn LlmClient> = Arc::new(OpenAiCompatible::new(&cfg));
    let rt = Runtime::new(cfg, llm, log);
    let root = rt.spawn_agent(None, "orchestrator", &goal)?;
    rt.join_all();

    let (status, result) = rt.outcome(&root).unwrap_or((Status::Failed, None));
    println!("\n===== KẾT QUẢ (agent {}, {}) =====", root, status.label());
    println!("{}", result.unwrap_or_default());
    eprintln!("\nTổng kết các agent:\n{}", rt.summary());
    Ok(if status == Status::Done { 0 } else { 1 })
}

fn cmd_init() -> Result<i32, String> {
    let cfg = Config::from_env()?;
    for d in ["images", "ssh", "vms", "logs", "tmp"] {
        std::fs::create_dir_all(cfg.home.join(d)).map_err(|e| e.to_string())?;
    }
    if !cfg.ssh_key.exists() {
        if let Some(parent) = cfg.ssh_key.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let st = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "rustness", "-f"])
            .arg(&cfg.ssh_key)
            .status()
            .map_err(|e| format!("không chạy được ssh-keygen: {}", e))?;
        if !st.success() {
            return Err("ssh-keygen thất bại".into());
        }
        println!("Đã tạo khóa SSH: {}", cfg.ssh_key.display());
    }
    println!("Thư mục harness: {}", cfg.home.display());
    println!("Tiếp theo: chạy scripts/prepare-arch-image.sh để tải image Arch Linux gốc, rồi chạy 'rustness check'.");
    Ok(0)
}

/// Tắt mọi VM còn sót lại (ví dụ sau khi harness bị ngắt giữa chừng) và xóa thư mục VM.
fn cmd_clean() -> Result<i32, String> {
    let cfg = Config::from_env()?;
    let dir = cfg.home.join("vms");
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => {
            println!("Không có VM nào trong {}", dir.display());
            return Ok(0);
        }
    };
    let mut count = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(pid) = std::fs::read_to_string(path.join("qemu.pid")) {
            let pid = pid.trim().to_string();
            if !pid.is_empty() {
                let _ = Command::new("kill").args(["-9", pid.as_str()]).status();
                println!("Đã dừng QEMU pid {} ({})", pid, path.display());
            }
        }
        if !cfg.keep_vms || std::env::args().any(|a| a == "--all") {
            let _ = std::fs::remove_dir_all(&path);
        }
        count += 1;
    }
    println!("Đã xử lý {} thư mục VM.", count);
    Ok(0)
}

fn cmd_check() -> Result<i32, String> {
    let cfg = Config::from_env()?;
    let mut problems = 0;
    let mut report = |name: &str, good: bool, hint: &str| {
        println!("[{}] {:<26} {}", if good { "OK   " } else { "THIẾU" }, name, if good { "" } else { hint });
        if !good {
            problems += 1;
        }
    };
    report(
        "qemu (hệ thống)",
        util::command_exists(&cfg.qemu_bin),
        "cài qemu-system-x86 (Debian/Ubuntu) hoặc qemu-full (Arch)",
    );
    report("qemu-img", util::command_exists(&cfg.qemu_img_bin), "cài qemu-utils / qemu-img");
    report("ssh", util::command_exists("ssh"), "cài openssh-client");
    report("ssh-keygen", util::command_exists("ssh-keygen"), "cài openssh-client");
    report("curl", util::command_exists("curl"), "cài curl");
    let iso = ["genisoimage", "mkisofs", "xorriso"].iter().any(|t| util::command_exists(t));
    report("genisoimage/xorriso", iso, "cài genisoimage (hoặc xorriso)");
    report(
        "KVM (/dev/kvm)",
        cfg.kvm,
        "không có KVM: VM sẽ chạy bằng TCG (rất chậm). Đặt RUSTNESS_KVM=0 để bỏ qua cảnh báo này",
    );
    report(
        "khóa SSH",
        cfg.ssh_key.exists(),
        "chạy 'rustness init'",
    );
    report(
        "image Arch gốc",
        cfg.base_image.exists(),
        "chạy scripts/prepare-arch-image.sh hoặc đặt RUSTNESS_BASE_IMAGE",
    );
    report("cấu hình LLM", cfg.require_llm().is_ok(), "đặt RUSTNESS_LLM_MODEL và RUSTNESS_LLM_API_KEY");
    println!(
        "\nGiới hạn hiện tại: agent={} độ sâu={} VM đang chạy={} VM tồn tại={} bước/agent={}",
        cfg.max_agents, cfg.max_depth, cfg.max_running_vms, cfg.max_vms, cfg.max_steps
    );
    Ok(if problems == 0 { 0 } else { 1 })
}

fn print_help() {
    println!(
        "RustNess — harness chạy nhiều AI agent tự phân việc, mỗi agent có VM Arch Linux riêng

Cách dùng:
  rustness init                       Tạo thư mục làm việc và khóa SSH
  rustness check                      Kiểm tra môi trường (QEMU, SSH, image, cấu hình LLM)
  rustness clean                      Tắt VM còn sót lại và xóa thư mục VM
  rustness run --goal \"<nhiệm vụ>\"    Chạy một nhiệm vụ với agent gốc (orchestrator)
  rustness run --goal-file <file>     Đọc nhiệm vụ từ file
  rustness help                       Hiển thị trợ giúp này

Biến môi trường chính:
  RUSTNESS_LLM_URL          Endpoint chat completions (mặc định: OpenAI)
  RUSTNESS_LLM_MODEL        Tên mô hình (bắt buộc)
  RUSTNESS_LLM_API_KEY      Khóa API (hoặc OPENAI_API_KEY)
  RUSTNESS_HOME             Thư mục làm việc (mặc định ./.rustness)
  RUSTNESS_BASE_IMAGE       Image Arch gốc qcow2
  RUSTNESS_VM_MEM_MB        RAM mỗi VM (mặc định 2048)
  RUSTNESS_VM_CPUS          vCPU mỗi VM (mặc định 2)
  RUSTNESS_MAX_AGENTS       Tổng số agent (mặc định 10)
  RUSTNESS_MAX_DEPTH        Độ sâu cây agent (mặc định 3)
  RUSTNESS_MAX_STEPS        Số bước LLM tối đa mỗi agent (mặc định 30)
  RUSTNESS_MAX_RUNNING_VMS  VM đang chạy đồng thời (mặc định 2)
  RUSTNESS_MAX_VMS          Tổng VM tồn tại (mặc định 4)
  RUSTNESS_KVM              1/0 để bật/tắt KVM (mặc định: tự phát hiện)
  RUSTNESS_FIRMWARE         Đường dẫn OVMF_CODE.fd nếu image cần UEFI
  RUSTNESS_KEEP_VMS=1       Giữ thư mục VM sau khi chạy (để gỡ lỗi)

Chi tiết xem README.md."
    );
}
