//! 校验报告：结构化输出为 JSON，供人读也供机器比对。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileReport {
    pub path: String,
    pub size: u64,
    /// ok / skipped / failed
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blake3: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl FileReport {
    pub fn ok(path: impl Into<String>, size: u64, hash: Option<String>) -> Self {
        Self {
            path: path.into(),
            size,
            status: "ok".into(),
            blake3: hash,
            error: None,
        }
    }
    pub fn skipped(path: impl Into<String>, size: u64) -> Self {
        Self {
            path: path.into(),
            size,
            status: "skipped".into(),
            blake3: None,
            error: None,
        }
    }
    pub fn failed(path: impl Into<String>, size: u64, err: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            size,
            status: "failed".into(),
            blake3: None,
            error: Some(err.into()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub tool: String,
    pub version: String,
    /// receive / send
    pub direction: String,
    pub started_at: String,
    pub finished_at: String,
    pub duration_ms: u64,
    pub peer: String,
    pub peer_name: String,
    pub local_name: String,
    pub root: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dest_root: Option<String>,
    pub total_files: u32,
    pub total_bytes: u64,
    pub ok_files: u32,
    pub skipped_files: u32,
    pub failed_files: u32,
    pub transferred_bytes: u64,
    pub avg_mbps: f64,
    pub chunks: u64,
    pub retransmits: u64,
    pub chunk_hash_failures: u64,
    pub warnings: Vec<String>,
    pub ok: bool,
    pub files: Vec<FileReport>,
}

impl Report {
    pub fn finish(mut self) -> Self {
        self.ok_files = self.files.iter().filter(|f| f.status == "ok").count() as u32;
        self.skipped_files = self.files.iter().filter(|f| f.status == "skipped").count() as u32;
        self.failed_files = self.files.iter().filter(|f| f.status == "failed").count() as u32;
        self.transferred_bytes = self
            .files
            .iter()
            .filter(|f| f.status == "ok")
            .map(|f| f.size)
            .sum();
        let secs = (self.duration_ms as f64 / 1000.0).max(1e-6);
        self.avg_mbps = self.transferred_bytes as f64 / secs / (1024.0 * 1024.0);
        self.ok = self.failed_files == 0;
        self.finished_at = now_string();
        self
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}"))
    }

    pub fn save(&self, dir: &Path) -> Result<PathBuf> {
        let name = format!(
            "lfcopy-report-{}.json",
            chrono::Local::now().format("%Y%m%d-%H%M%S")
        );
        let path = dir.join(name);
        std::fs::write(&path, self.to_json())
            .with_context(|| format!("写入报告失败：{}", path.display()))?;
        Ok(path)
    }

    /// 给界面用的多行摘要。
    pub fn summary(&self) -> Vec<String> {
        let dir = if self.direction == "receive" {
            "接收"
        } else {
            "发送"
        };
        let mut v = vec![
            format!("方向：{dir}    对端：{} ({})", self.peer_name, self.peer),
            format!(
                "用量：{:.2} s，平均 {:.1} MiB/s，共 {} 个数据块（重传 {}，块校验失败 {}）",
                self.duration_ms as f64 / 1000.0,
                self.avg_mbps,
                self.chunks,
                self.retransmits,
                self.chunk_hash_failures
            ),
            format!(
                "文件：共 {} 个 / {}，成功 {}，跳过 {}，失败 {}",
                self.total_files,
                crate::util::fmt_bytes(self.total_bytes),
                self.ok_files,
                self.skipped_files,
                self.failed_files
            ),
        ];
        if let Some(d) = &self.dest_root {
            v.push(format!("保存目录：{d}"));
        }
        for f in self.files.iter().filter(|f| f.status == "failed").take(5) {
            v.push(format!(
                "失败：{} — {}",
                f.path,
                f.error.clone().unwrap_or_default()
            ));
        }
        for w in self.warnings.iter().take(5) {
            v.push(format!("注意：{w}"));
        }
        v
    }
}

pub fn now_string() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

pub fn elapsed_ms(start: std::time::Instant) -> u64 {
    start.elapsed().as_millis() as u64
}

