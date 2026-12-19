//! Quản lý máy ảo Arch Linux (QEMU/KVM) cho từng agent.
//!
//! - Mỗi VM là một overlay qcow2 riêng trên image Arch gốc (image gốc không bị sửa).
//! - Khởi tạo người dùng `agent` (sudo không cần mật khẩu) qua cloud-init NoCloud (ISO `cidata`).
//! - Điều khiển: SSH (lệnh, ghi file) và QMP (tạm dừng `stop` / tiếp tục `cont` / thoát `quit`).
//! - `Slots` giới hạn số VM đang chạy đồng thời và tổng số VM tồn tại.

use crate::config::Config;
use crate::json;
use crate::util::{command_exists, now_nanos, run_timeout, shell_quote, Output};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Giới hạn tài nguyên
// ---------------------------------------------------------------------------

pub struct Slots {
    max_running: usize,
    max_vms: usize,
    state: Mutex<SlotState>,
    cv: Condvar,
}

struct SlotState {
    running: usize,
    live: usize,
}

impl Slots {
    pub fn new(max_running: usize, max_vms: usize) -> Slots {
        Slots {
            max_running: max_running.max(1),
            max_vms: max_vms.max(1),
            state: Mutex::new(SlotState { running: 0, live: 0 }),
            cv: Condvar::new(),
        }
    }

    /// Giữ một chỗ cho một VM tồn tại (kể cả khi đang tạm dừng). Không chờ: trả false nếu đầy.
    pub fn reserve_live(&self) -> bool {
        let mut st = self.state.lock().unwrap();
        if st.live >= self.max_vms {
            return false;
        }
        st.live += 1;
        true
    }

    pub fn release_live(&self) {
        let mut st = self.state.lock().unwrap();
        st.live = st.live.saturating_sub(1);
        self.cv.notify_all();
    }

    /// Chờ đến khi có slot VM đang chạy. Agent chỉ giữ slot khi VM của nó đang chạy.
    pub fn acquire_running(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap();
        while st.running >= self.max_running {
            let now = Instant::now();
            if now >= deadline {
                return Err("hết thời gian chờ slot VM đang chạy (RUSTNESS_MAX_RUNNING_VMS)".into());
            }
            let (guard, _) = self.cv.wait_timeout(st, deadline - now).unwrap();
            st = guard;
        }
        st.running += 1;
        Ok(())
    }

    pub fn release_running(&self) {
        let mut st = self.state.lock().unwrap();
        st.running = st.running.saturating_sub(1);
        self.cv.notify_all();
    }
}

// ---------------------------------------------------------------------------
// Máy ảo
// ---------------------------------------------------------------------------

pub struct Vm {
    pub name: String,
    pub ssh_port: u16,
    cfg: Config,
    dir: PathBuf,
    monitor: PathBuf,
    started: bool,
    paused: bool,
}

impl Vm {
    pub fn new(cfg: &Config, name: &str, ssh_port: u16) -> Vm {
        Vm {
            name: name.to_string(),
            ssh_port,
            cfg: cfg.clone(),
            dir: cfg.home.join("vms").join(name),
            monitor: std::env::temp_dir().join(format!("rustness-{}-{}.qmp", std::process::id(), name)),
            started: false,
            paused: false,
        }
    }

    fn pidfile(&self) -> PathBuf {
        self.dir.join("qemu.pid")
    }

    fn console_log(&self) -> PathBuf {
        self.dir.join("console.log")
    }

    /// Tạo overlay, seed cloud-init và khởi động QEMU ở chế độ daemon.
    pub fn boot(&mut self) -> Result<(), String> {
        if !self.cfg.base_image.exists() {
            return Err(format!(
                "không tìm thấy image gốc {} (chạy scripts/prepare-arch-image.sh)",
                self.cfg.base_image.display()
            ));
        }
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let base = self.cfg.base_image.canonicalize().map_err(|e| e.to_string())?;
        let disk = self.dir.join("disk.qcow2");
        let _ = std::fs::remove_file(&disk);
        let st = Command::new(&self.cfg.qemu_img_bin)
            .args(["create", "-q", "-f", "qcow2", "-F", "qcow2", "-b"])
            .arg(&base)
            .arg(&disk)
            .status()
            .map_err(|e| format!("không chạy được qemu-img: {}", e))?;
        if !st.success() {
            return Err("qemu-img create thất bại".into());
        }

        let seed = self.write_seed()?;
        let _ = std::fs::remove_file(&self.monitor);
        let _ = std::fs::remove_file(self.pidfile());

        let accel = if self.cfg.kvm { "kvm" } else { "tcg" };
        let cpu = if self.cfg.kvm { "host" } else { "max" };
        let mut cmd = Command::new(&self.cfg.qemu_bin);
        cmd.arg("-name")
            .arg(&self.name)
            .arg("-machine")
            .arg(format!("q35,accel={}", accel))
            .arg("-cpu")
            .arg(cpu)
            .arg("-m")
            .arg(self.cfg.vm_mem_mb.to_string())
            .arg("-smp")
            .arg(self.cfg.vm_cpus.to_string());
        if let Some(fw) = &self.cfg.firmware {
            cmd.arg("-drive")
                .arg(format!("if=pflash,format=raw,readonly=on,file={}", fw.display()));
        }
        cmd.arg("-drive")
            .arg(format!("file={},if=virtio,format=qcow2", disk.display()))
            .arg("-drive")
            .arg(format!("file={},media=cdrom,readonly=on", seed.display()))
            .arg("-netdev")
            .arg(format!("user,id=net0,hostfwd=tcp:127.0.0.1:{}-:22", self.ssh_port))
            .arg("-device")
            .arg("virtio-net-pci,netdev=net0")
            .arg("-device")
            .arg("virtio-rng-pci")
            .arg("-display")
            .arg("none")
            .arg("-qmp")
            .arg(format!("unix:{},server,nowait", self.monitor.display()))
            .arg("-serial")
            .arg(format!("file:{}", self.console_log().display()))
            .arg("-pidfile")
            .arg(self.pidfile())
            .arg("-daemonize")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Không dùng pipe ở đây: tiến trình con daemon sẽ giữ pipe và làm treo bộ đọc.
        let st = cmd
            .status()
            .map_err(|e| format!("không chạy được {}: {}", self.cfg.qemu_bin, e))?;
        if !st.success() {
            return Err(format!("QEMU khởi động thất bại (xem {})", self.console_log().display()));
        }
        self.started = true;
        self.paused = false;
        Ok(())
    }

    /// Tạo user-data/meta-data cloud-init và đóng gói thành ISO nhãn `cidata`.
    fn write_seed(&self) -> Result<PathBuf, String> {
        let seed_dir = self.dir.join("seed");
        std::fs::create_dir_all(&seed_dir).map_err(|e| e.to_string())?;
        let pub_path = format!("{}.pub", self.cfg.ssh_key.display());
        let pubkey = std::fs::read_to_string(&pub_path)
            .map_err(|e| format!("không đọc được khóa công khai {} (chạy 'rustness init'): {}", pub_path, e))?;
        let user_data = format!(
            "#cloud-config\nusers:\n  - name: agent\n    sudo: ALL=(ALL) NOPASSWD:ALL\n    shell: /bin/bash\n    lock_passwd: true\n    ssh_authorized_keys:\n      - {}\n",
            pubkey.trim()
        );
        let meta_data = format!(
            "instance-id: rn-{}-{}\nlocal-hostname: {}\n",
            self.name,
            now_nanos(),
            self.name
        );
        std::fs::write(seed_dir.join("user-data"), user_data).map_err(|e| e.to_string())?;
        std::fs::write(seed_dir.join("meta-data"), meta_data).map_err(|e| e.to_string())?;

        let iso = self.dir.join("seed.iso");
        let _ = std::fs::remove_file(&iso);
        let tool = ["genisoimage", "mkisofs", "xorriso"]
            .into_iter()
            .find(|t| command_exists(t))
            .ok_or("cần cài genisoimage (hoặc xorriso) để tạo seed cloud-init")?;
        let mut cmd = Command::new(tool);
        if tool == "xorriso" {
            cmd.args(["-as", "mkisofs"]);
        }
        cmd.args(["-output"])
            .arg(&iso)
            .args(["-volid", "cidata", "-joliet", "-rock", "user-data", "meta-data"])
            .current_dir(&seed_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let st = cmd.status().map_err(|e| format!("không chạy được {}: {}", tool, e))?;
        if !st.success() {
            return Err(format!("{} tạo seed ISO thất bại", tool));
        }
        Ok(iso)
    }

    fn ssh_command(&self) -> Command {
        let port = self.ssh_port.to_string();
        let key = self.cfg.ssh_key.to_string_lossy().into_owned();
        let mut c = Command::new("ssh");
        c.args([
            "-i",
            key.as_str(),
            "-p",
            port.as_str(),
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            "UserKnownHostsFile=/dev/null",
            "-o",
            "LogLevel=ERROR",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "ServerAliveInterval=15",
        ]);
        c.arg("agent@127.0.0.1");
        c
    }

    /// Chờ SSH sẵn sàng (cloud-init đã tạo user).
    pub fn wait_ssh(&self, timeout: Duration) -> Result<(), String> {
        let start = Instant::now();
        loop {
            if let Ok(o) = self.exec("true", Duration::from_secs(20)) {
                if o.status == Some(0) {
                    return Ok(());
                }
            }
            if start.elapsed() >= timeout {
                return Err(format!(
                    "VM {} không phản hồi SSH sau {} giây (xem {})",
                    self.name,
                    timeout.as_secs(),
                    self.console_log().display()
                ));
            }
            std::thread::sleep(Duration::from_secs(3));
        }
    }

    /// Chạy một lệnh shell trên VM.
    pub fn exec(&self, command: &str, timeout: Duration) -> Result<Output, String> {
        let mut cmd = self.ssh_command();
        cmd.arg(command);
        run_timeout(&mut cmd, None, timeout)
    }

    /// Ghi nội dung vào file trên VM (tạo thư mục cha nếu cần).
    pub fn write_file(&self, path: &str, data: &[u8], timeout: Duration) -> Result<Output, String> {
        let q = shell_quote(path);
        let mut cmd = self.ssh_command();
        cmd.arg(format!("mkdir -p -- \"$(dirname -- {0})\" && cat > {0}", q));
        run_timeout(&mut cmd, Some(data), timeout)
    }

    pub fn suspend(&mut self) -> Result<(), String> {
        if self.started && !self.paused {
            self.qmp("stop")?;
            self.paused = true;
        }
        Ok(())
    }

    pub fn resume(&mut self) -> Result<(), String> {
        if self.started && self.paused {
            self.qmp("cont")?;
            self.paused = false;
        }
        Ok(())
    }

    /// Tắt VM và dọn dẹp. Gọi được nhiều lần.
    pub fn destroy(&mut self) {
        if self.started {
            if self.qmp("quit").is_err() {
                self.kill_qemu();
            }
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(10) && self.pid_alive() {
                std::thread::sleep(Duration::from_millis(100));
            }
            if self.pid_alive() {
                self.kill_qemu();
            }
            self.started = false;
            self.paused = false;
        }
        let _ = std::fs::remove_file(&self.monitor);
        if !self.cfg.keep_vms {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn qemu_pid(&self) -> Option<String> {
        std::fs::read_to_string(self.pidfile())
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn pid_alive(&self) -> bool {
        match self.qemu_pid() {
            Some(p) => Command::new("kill")
                .args(["-0", p.as_str()])
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false),
            None => false,
        }
    }

    fn kill_qemu(&self) {
        if let Some(p) = self.qemu_pid() {
            let _ = Command::new("kill").args(["-9", p.as_str()]).status();
        }
    }

    fn qmp(&self, command: &str) -> Result<(), String> {
        let stream = UnixStream::connect(&self.monitor)
            .map_err(|e| format!("không kết nối được QMP {}: {}", self.monitor.display(), e))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .map_err(|e| e.to_string())?;
        let mut writer = stream.try_clone().map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(stream);
        let mut greeting = String::new();
        reader
            .read_line(&mut greeting)
            .map_err(|e| format!("QMP chào hỏi lỗi: {}", e))?;
        qmp_send(&mut writer, &mut reader, "qmp_capabilities")?;
        qmp_send(&mut writer, &mut reader, command)
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        self.destroy();
    }
}

fn qmp_send(w: &mut UnixStream, r: &mut BufReader<UnixStream>, cmd: &str) -> Result<(), String> {
    w.write_all(format!("{{\"execute\":\"{}\"}}\n", cmd).as_bytes())
        .map_err(|e| e.to_string())?;
    loop {
        let mut line = String::new();
        let n = r.read_line(&mut line).map_err(|e| format!("QMP đọc lỗi: {}", e))?;
        if n == 0 {
            return Err("QMP đã đóng kết nối".into());
        }
        if let Ok(v) = json::parse(&line) {
            if v.get("return").is_some() {
                return Ok(());
            }
            if let Some(e) = v.get("error") {
                return Err(format!("QMP {} lỗi: {}", cmd, e.to_json_string()));
            }
        }
    }
}
