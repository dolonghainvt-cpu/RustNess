//! Cấu hình harness, đọc từ biến môi trường RUSTNESS_*.

use std::path::{Path, PathBuf};
use std::str::FromStr;

#[derive(Clone, Debug)]
pub struct Config {
    /// Thư mục làm việc của harness (overlay VM, khóa SSH, nhật ký).
    pub home: PathBuf,
    /// Image Arch Linux gốc (qcow2), xem scripts/prepare-arch-image.sh.
    pub base_image: PathBuf,
    /// Khóa SSH riêng dùng để đăng nhập vào các VM (khóa công khai là `<ssh_key>.pub`).
    pub ssh_key: PathBuf,
    pub qemu_bin: String,
    pub qemu_img_bin: String,
    /// Firmware UEFI (OVMF_CODE.fd) nếu image yêu cầu UEFI.
    pub firmware: Option<PathBuf>,
    /// Dùng KVM (tăng tốc phần cứng) hay TCG (phần mềm, chậm).
    pub kvm: bool,
    pub vm_mem_mb: u32,
    pub vm_cpus: u32,
    pub ssh_base_port: u16,
    pub vm_boot_timeout: u64,
    /// Giữ lại thư mục VM sau khi kết thúc (để gỡ lỗi).
    pub keep_vms: bool,
    /// Số VM đang CHẠY (không bị tạm dừng) tối đa cùng lúc.
    pub max_running_vms: usize,
    /// Tổng số VM tồn tại (kể cả đang tạm dừng) tối đa.
    pub max_vms: usize,
    /// Tổng số agent (kể cả agent con) trong một lần chạy.
    pub max_agents: usize,
    /// Độ sâu tối đa của cây agent (root = 0).
    pub max_depth: u32,
    /// Số bước LLM tối đa cho mỗi agent.
    pub max_steps: u32,
    pub llm_url: String,
    pub llm_model: String,
    pub llm_api_key: String,
    pub llm_timeout: u64,
}

fn env_str(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn env_num<T: FromStr>(name: &str, default: T) -> Result<T, String> {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => v
            .trim()
            .parse::<T>()
            .map_err(|_| format!("{} không phải số hợp lệ: '{}'", name, v)),
        _ => Ok(default),
    }
}

impl Config {
    pub fn from_env() -> Result<Config, String> {
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        let raw_home = PathBuf::from(env_str("RUSTNESS_HOME", ".rustness"));
        let home = if raw_home.is_absolute() { raw_home } else { cwd.join(raw_home) };

        let base_image = std::env::var("RUSTNESS_BASE_IMAGE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join("images").join("archlinux-base.qcow2"));
        let ssh_key = std::env::var("RUSTNESS_SSH_KEY")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join("ssh").join("id_ed25519"));
        let firmware = std::env::var("RUSTNESS_FIRMWARE")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from);
        let kvm = match std::env::var("RUSTNESS_KVM").as_deref() {
            Ok("0") | Ok("false") => false,
            Ok("1") | Ok("true") => true,
            _ => Path::new("/dev/kvm").exists(),
        };
        let keep_vms = matches!(std::env::var("RUSTNESS_KEEP_VMS").as_deref(), Ok("1") | Ok("true"));

        let llm_api_key = std::env::var("RUSTNESS_LLM_API_KEY")
            .or_else(|_| std::env::var("OPENAI_API_KEY"))
            .unwrap_or_default();

        let max_depth: u32 = env_num("RUSTNESS_MAX_DEPTH", 3)?;
        let max_steps: u32 = env_num("RUSTNESS_MAX_STEPS", 30)?;

        Ok(Config {
            home,
            base_image,
            ssh_key,
            qemu_bin: env_str("RUSTNESS_QEMU", "qemu-system-x86_64"),
            qemu_img_bin: env_str("RUSTNESS_QEMU_IMG", "qemu-img"),
            firmware,
            kvm,
            vm_mem_mb: env_num("RUSTNESS_VM_MEM_MB", 2048)?,
            vm_cpus: env_num("RUSTNESS_VM_CPUS", 2)?,
            ssh_base_port: env_num("RUSTNESS_SSH_BASE_PORT", 22200)?,
            vm_boot_timeout: env_num("RUSTNESS_VM_BOOT_TIMEOUT", 300)?,
            keep_vms,
            max_running_vms: env_num("RUSTNESS_MAX_RUNNING_VMS", 2)?,
            max_vms: env_num("RUSTNESS_MAX_VMS", 4)?,
            max_agents: env_num("RUSTNESS_MAX_AGENTS", 10)?,
            max_depth,
            max_steps,
            llm_url: env_str("RUSTNESS_LLM_URL", "https://api.openai.com/v1/chat/completions"),
            llm_model: env_str("RUSTNESS_LLM_MODEL", ""),
            llm_api_key,
            llm_timeout: env_num("RUSTNESS_LLM_TIMEOUT", 300)?,
        })
    }

    pub fn require_llm(&self) -> Result<(), String> {
        if self.llm_model.is_empty() {
            return Err("thiếu RUSTNESS_LLM_MODEL (ví dụ: gpt-4o-mini)".into());
        }
        if self.llm_api_key.is_empty() {
            return Err("thiếu RUSTNESS_LLM_API_KEY (hoặc OPENAI_API_KEY)".into());
        }
        Ok(())
    }
}
