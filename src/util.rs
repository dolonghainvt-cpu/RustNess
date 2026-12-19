//! Tiện ích dùng chung: chạy tiến trình có timeout, quoting shell, ghi file riêng tư.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn now_nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

/// Đặt chuỗi vào dấu nháy đơn an toàn cho shell POSIX.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Cắt chuỗi quá dài, giữ đầu và cuối.
pub fn truncate(s: &str, max: usize) -> String {
    let total = s.chars().count();
    if total <= max {
        return s.to_string();
    }
    let half = max / 2;
    let head: String = s.chars().take(half).collect();
    let tail: String = s.chars().skip(total - half).collect();
    format!("{}\n...[đã bỏ {} ký tự]...\n{}", head, total - 2 * half, tail)
}

/// Ghi file với quyền 0600 (dùng cho khóa/cấu hình chứa bí mật).
pub fn write_private(path: &Path, data: &[u8]) -> Result<(), String> {
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("không ghi được {}: {}", path.display(), e))?;
    f.write_all(data).map_err(|e| e.to_string())
}

/// Kiểm tra một lệnh có trong PATH (hoặc là đường dẫn tồn tại) không.
pub fn command_exists(name: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {} >/dev/null 2>&1", shell_quote(name)))
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub struct Output {
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

/// Chạy lệnh, đưa `stdin_data` vào stdin (nếu có), và giết tiến trình khi quá `timeout`.
pub fn run_timeout(cmd: &mut Command, stdin_data: Option<&[u8]>, timeout: Duration) -> Result<Output, String> {
    let prog = cmd.get_program().to_string_lossy().into_owned();
    cmd.stdin(if stdin_data.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("không chạy được {}: {}", prog, e))?;

    if let Some(data) = stdin_data {
        if let Some(mut stdin) = child.stdin.take() {
            let data = data.to_vec();
            thread::spawn(move || {
                let _ = stdin.write_all(&data);
            });
        }
    }

    let mut out_pipe = child.stdout.take().ok_or("không có stdout")?;
    let mut err_pipe = child.stderr.take().ok_or("không có stderr")?;
    let t_out = thread::spawn(move || {
        let mut v = Vec::new();
        let _ = out_pipe.read_to_end(&mut v);
        v
    });
    let t_err = thread::spawn(move || {
        let mut v = Vec::new();
        let _ = err_pipe.read_to_end(&mut v);
        v
    });

    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code(),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    timed_out = true;
                    let _ = child.kill();
                    break child.wait().ok().and_then(|s| s.code());
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(format!("lỗi chờ tiến trình {}: {}", prog, e)),
        }
    };
    let stdout = t_out.join().unwrap_or_default();
    let stderr = t_err.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        timed_out,
    })
}
