//! Nhật ký sự kiện: ghi JSON Lines vào file và in tóm tắt ra stderr.

use crate::json::{self, Json};
use crate::util::{now_secs, truncate};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

pub struct Logger {
    file: Mutex<File>,
}

impl Logger {
    pub fn open(path: &Path) -> Result<Logger, String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| format!("không mở được nhật ký {}: {}", path.display(), e))?;
        Ok(Logger { file: Mutex::new(file) })
    }

    pub fn event(&self, agent: &str, kind: &str, detail: &str) {
        let line = json::obj(vec![
            ("ts", Json::Num(now_secs() as f64)),
            ("agent", json::s(agent)),
            ("kind", json::s(kind)),
            ("detail", json::s(detail)),
        ])
        .to_json_string();
        if let Ok(mut f) = self.file.lock() {
            let _ = writeln!(f, "{}", line);
        }
        eprintln!("[{:>3}] {:<9} {}", agent, kind, truncate(&detail.replace('\n', " ⏎ "), 240));
    }
}
