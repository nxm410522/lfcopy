//! 源文件遍历、清单构造、目标路径校验与落盘映射。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use walkdir::WalkDir;

use crate::proto::FileEntry;

/// 单条相对路径的长度上限，防止构造超长路径。
pub const MAX_REL_PATH: usize = 3000;
/// 单次清单允许的最大条目数。
pub const MAX_ENTRIES: usize = 1_000_000;

/// 接收端判定"已存在且一致"时允许的时间戳误差（毫秒）。
/// NTFS 100ns、FAT 2s、部分网络盘 1s，统一按 2s 容忍。
pub const MTIME_TOLERANCE_MS: i64 = 2000;

#[derive(Debug, Clone, Default)]
pub struct Manifest {
    /// 展示名称，不参与落盘路径计算。
    pub root: String,
    pub entries: Vec<FileEntry>,
    /// 与 `entries` 一一对应的本地源路径。
    pub sources: Vec<PathBuf>,
    pub total_bytes: u64,
    pub warnings: Vec<String>,
}

impl Manifest {
    pub fn file_count(&self) -> u32 {
        self.entries.iter().filter(|e| !e.dir).count() as u32
    }
}

/// 扫描用户选中的文件/文件夹，生成扁平化清单。
///
/// 扁平化规则：文件直接落在接收根目录下；文件夹保留自身目录层级。
/// 因此混选「a.txt」和「photos 文件夹」时，接收端得到 `<目标>/a.txt` 与
/// `<目标>/photos/...`。
pub fn build_manifest(selected: &[PathBuf]) -> Result<Manifest> {
    if selected.is_empty() {
        bail!("未选择任何文件或文件夹");
    }

    let mut m = Manifest::default();
    let mut taken: HashSet<String> = HashSet::new();

    for sel in selected {
        let abs = absolute(sel)?;
        let meta = std::fs::symlink_metadata(&abs)
            .with_context(|| format!("无法读取 {}", abs.display()))?;
        if meta.file_type().is_symlink() {
            m.warnings
                .push(format!("跳过符号链接（不跟随）：{}", abs.display()));
            continue;
        }
        let Some(name) = top_name(&abs) else {
            m.warnings.push(format!(
                "跳过无法确定名称的路径（如盘符根目录）：{}",
                abs.display()
            ));
            continue;
        };

        if meta.is_dir() {
            add_entry(
                &mut m,
                &mut taken,
                name.clone(),
                abs.clone(),
                0,
                mtime_ms(&meta),
                true,
            );
            let walker = WalkDir::new(&abs)
                .follow_links(false)
                .sort_by_file_name()
                .into_iter();
            for item in walker {
                let entry = match item {
                    Ok(e) => e,
                    Err(e) => {
                        m.warnings.push(format!("遍历出错：{e}"));
                        continue;
                    }
                };
                if entry.depth() == 0 {
                    continue;
                }
                let rel = match entry.path().strip_prefix(&abs) {
                    Ok(r) => r,
                    Err(_) => continue,
                };
                let Some(rel) = rel_to_slash(rel) else {
                    m.warnings.push(format!(
                        "跳过文件名无法编码的项：{}",
                        entry.path().display()
                    ));
                    continue;
                };
                let full = format!("{name}/{rel}");

                let md = match entry.metadata() {
                    Ok(md) => md,
                    Err(e) => {
                        m.warnings.push(format!("无法读取元数据：{e}"));
                        continue;
                    }
                };
                if md.is_dir() {
                    add_entry(
                        &mut m,
                        &mut taken,
                        full,
                        entry.path().to_path_buf(),
                        0,
                        mtime_of(md.modified()),
                        true,
                    );
                } else if md.is_file() {
                    add_entry(
                        &mut m,
                        &mut taken,
                        full,
                        entry.path().to_path_buf(),
                        md.len(),
                        mtime_of(md.modified()),
                        false,
                    );
                } else {
                    m.warnings.push(format!(
                        "跳过特殊文件（非普通文件）：{}",
                        entry.path().display()
                    ));
                }
            }
        } else if meta.is_file() {
            add_entry(
                &mut m,
                &mut taken,
                name,
                abs.clone(),
                meta.len(),
                mtime_ms(&meta),
                false,
            );
        } else {
            m.warnings
                .push(format!("跳过特殊文件：{}", abs.display()));
        }
    }

    if m.entries.is_empty() {
        bail!("所选路径中没有可发送的文件");
    }
    if m.entries.len() > MAX_ENTRIES {
        bail!("文件数量 {} 超过上限 {MAX_ENTRIES}", m.entries.len());
    }
    m.total_bytes = m.entries.iter().filter(|e| !e.dir).map(|e| e.size).sum();
    m.root = pick_root(selected, &m);
    Ok(m)
}

fn add_entry(
    m: &mut Manifest,
    taken: &mut HashSet<String>,
    path: String,
    src: PathBuf,
    size: u64,
    mtime_ms: i64,
    dir: bool,
) {
    // 大小写不敏感去重：Windows 目标盘上 a.txt 与 A.txt 是同一个文件。
    let mut candidate = path;
    if taken.contains(&candidate.to_lowercase()) {
        candidate = dedupe_name(&candidate, taken);
    }
    taken.insert(candidate.to_lowercase());
    m.entries.push(FileEntry {
        path: candidate,
        size,
        mtime_ms,
        dir,
    });
    m.sources.push(src);
}

/// 为同名项生成 `name (2).ext` 形式的新名称。
fn dedupe_name(path: &str, taken: &HashSet<String>) -> String {
    let (dir, file) = match path.rfind('/') {
        Some(i) => (&path[..=i], &path[i + 1..]),
        None => ("", path),
    };
    let (stem, ext) = match file.rfind('.') {
        Some(i) if i > 0 => (&file[..i], &file[i..]),
        _ => (file, ""),
    };
    for n in 2..10_000u32 {
        let cand = format!("{dir}{stem} ({n}){ext}");
        if !taken.contains(&cand.to_lowercase()) {
            return cand;
        }
    }
    format!("{path} (dup)")
}

fn pick_root(selected: &[PathBuf], m: &Manifest) -> String {
    if selected.len() == 1 {
        let p = absolute(&selected[0]).unwrap_or_default();
        if let Some(n) = top_name(&p) {
            return n;
        }
    }
    if m.entries.len() == 1 {
        return m.entries[0].path.clone();
    }
    format!("{} 项", selected.len())
}

fn top_name(p: &Path) -> Option<String> {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
}

fn rel_to_slash(p: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for c in p.components() {
        let s = c.as_os_str().to_str()?;
        if s.is_empty() {
            continue;
        }
        parts.push(s.to_owned());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// 解析为绝对路径但不强制存在（canonicalize 会要求存在且展开符号链接）。
pub fn absolute(p: &Path) -> Result<PathBuf> {
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(p))
    }
}

pub fn mtime_of(t: std::io::Result<SystemTime>) -> i64 {
    match t {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_millis() as i64,
            Err(e) => -(e.duration().as_millis() as i64),
        },
        Err(_) => 0,
    }
}

pub fn mtime_ms(md: &std::fs::Metadata) -> i64 {
    mtime_of(md.modified())
}

/// 把清单中的相对路径映射到接收根目录下，并校验每一段。
pub fn dest_path(root: &Path, rel: &str) -> Result<PathBuf> {
    if rel.is_empty() {
        bail!("空路径");
    }
    if rel.len() > MAX_REL_PATH {
        bail!("路径过长（{} 字节）", rel.len());
    }
    let mut out = root.to_path_buf();
    for part in rel.split(['/', '\\']) {
        validate_component(part)?;
        out.push(part);
    }
    Ok(out)
}

const RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

fn validate_component(c: &str) -> Result<()> {
    if c.is_empty() {
        bail!("相对路径包含空组件");
    }
    if c == "." || c == ".." {
        bail!("相对路径包含 `{c}`，已拒绝");
    }
    if c.chars().any(|ch| ch.is_control()) {
        bail!("文件名包含控制字符：{c:?}");
    }
    // 冒号既可能是 Windows 盘符也可能是 NTFS 数据流语法，一律拒绝。
    if c.contains(':') {
        bail!("文件名包含 `:`，已拒绝：{c}");
    }
    if cfg!(windows) {
        if c.chars().any(|ch| "<>\"|?*/\\".contains(ch)) {
            bail!("文件名包含 Windows 非法字符：{c}");
        }
        if c.ends_with(' ') || c.ends_with('.') {
            bail!("文件名以空格或点结尾，Windows 无法创建：{c}");
        }
        let stem = c.split('.').next().unwrap_or(c).to_ascii_uppercase();
        if RESERVED_NAMES.contains(&stem.as_str()) {
            bail!("文件名是 Windows 保留名：{c}");
        }
    }
    Ok(())
}

/// 接收端预检结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    /// 需要传输。
    No,
    /// 已存在且大小、时间戳一致，跳过。
    Same,
}

pub fn skip_decision(dest: &Path, entry: &FileEntry) -> Skip {
    if entry.dir {
        return Skip::No;
    }
    let Ok(md) = std::fs::symlink_metadata(dest) else {
        return Skip::No;
    };
    if !md.is_file() || md.len() != entry.size {
        return Skip::No;
    }
    if entry.mtime_ms == 0 {
        return Skip::No;
    }
    let local = mtime_ms(&md);
    if (local - entry.mtime_ms).abs() <= MTIME_TOLERANCE_MS {
        Skip::Same
    } else {
        Skip::No
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal() {
        let root = Path::new("C:/dest");
        assert!(dest_path(root, "../evil").is_err());
        assert!(dest_path(root, "a/../../evil").is_err());
        assert!(dest_path(root, "/abs").is_err());
        assert!(dest_path(root, "C:/win").is_err());
        assert!(dest_path(root, "a//b").is_err());
        assert!(dest_path(root, "a\\..\\b").is_err());
    }

    #[test]
    fn accepts_normal_paths() {
        let root = Path::new("dest");
        assert_eq!(
            dest_path(root, "a/b.txt").unwrap(),
            Path::new("dest").join("a").join("b.txt")
        );
        assert!(dest_path(root, "中文 目录/文件 (1).txt").is_ok());
    }

    #[test]
    fn reserved_names_rejected_on_windows() {
        if cfg!(windows) {
            assert!(dest_path(Path::new("d"), "CON").is_err());
            assert!(dest_path(Path::new("d"), "aux.txt").is_err());
            assert!(dest_path(Path::new("d"), "a ").is_err());
        }
    }

    #[test]
    fn dedupe_produces_unique_names() {
        let mut taken = HashSet::new();
        taken.insert("a.txt".to_string());
        assert_eq!(dedupe_name("a.txt", &taken), "a (2).txt");
        assert_eq!(dedupe_name("dir/a.txt", &taken), "dir/a (2).txt");
    }

    #[test]
    fn manifest_of_temp_tree() {
        let dir = std::env::temp_dir().join(format!("lfcopy-manifest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), b"hello").unwrap();
        std::fs::write(dir.join("sub").join("b.txt"), b"world!").unwrap();
        std::fs::create_dir_all(dir.join("sub").join("empty")).unwrap();

        let m = build_manifest(std::slice::from_ref(&dir)).unwrap();
        assert_eq!(m.file_count(), 2);
        assert!(
            m.entries.iter().filter(|e| e.dir).count() >= 2,
            "应包含目录条目"
        );
        assert_eq!(m.total_bytes, 11);
        assert_eq!(m.sources.len(), m.entries.len());
        // 每个源路径都必须真实存在
        assert!(m.sources.iter().all(|p| p.exists()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dedupes_case_insensitive_collisions() {
        let dir = std::env::temp_dir().join(format!("lfcopy-dup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("x")).unwrap();
        std::fs::create_dir_all(dir.join("y")).unwrap();
        std::fs::write(dir.join("x").join("n.txt"), b"1").unwrap();
        std::fs::write(dir.join("y").join("N.txt"), b"2").unwrap();
        // 两个不同目录下的同名文件分别作为独立选择发送时，应自动改名。
        let m = build_manifest(&[dir.join("x").join("n.txt"), dir.join("y").join("N.txt")]).unwrap();
        let paths: Vec<String> = m.entries.iter().map(|e| e.path.clone()).collect();
        assert_eq!(paths.len(), 2);
        assert_ne!(paths[0].to_lowercase(), paths[1].to_lowercase());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
