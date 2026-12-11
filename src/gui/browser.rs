//! 内置文件浏览器：列本地目录，可勾选文件/文件夹，也可作为"选保存目录"用。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// 选择要发送的文件/文件夹。
    Source,
    /// 选择一个目录。
    Dir,
}

pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
}

pub struct Browser {
    pub mode: Mode,
    pub cwd: PathBuf,
    pub entries: Vec<Entry>,
    pub selected: BTreeSet<PathBuf>,
    pub selected_bytes: u64,
    pub error: Option<String>,
    pub filter: String,
    path_edit: String,
    need_reload: bool,
}

enum Act {
    Toggle(usize),
    Nav(PathBuf),
    ClearSelection,
}

impl Browser {
    pub fn new(mode: Mode, start: impl AsRef<Path>) -> Self {
        let cwd = normalize_start(start.as_ref());
        let mut b = Self {
            mode,
            path_edit: cwd.display().to_string(),
            cwd,
            entries: Vec::new(),
            selected: BTreeSet::new(),
            selected_bytes: 0,
            error: None,
            filter: String::new(),
            need_reload: true,
        };
        b.reload();
        b
    }

    pub fn reload(&mut self) {
        self.need_reload = false;
        self.entries.clear();
        self.error = None;
        let rd = match std::fs::read_dir(&self.cwd) {
            Ok(rd) => rd,
            Err(e) => {
                self.error = Some(format!("无法读取 {}：{e}", self.cwd.display()));
                return;
            }
        };
        for item in rd {
            let Ok(item) = item else { continue };
            let path = item.path();
            let name = item.file_name().to_string_lossy().into_owned();
            let md = match std::fs::metadata(&path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            self.entries.push(Entry {
                path,
                name,
                is_dir: md.is_dir(),
                size: if md.is_dir() { 0 } else { md.len() },
                mtime: crate::manifest::mtime_ms(&md),
            });
        }
        self.entries
            .sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    }

    pub fn go(&mut self, path: PathBuf) {
        if !path.is_dir() {
            self.error = Some(format!("不是目录：{}", path.display()));
            return;
        }
        self.cwd = path;
        self.path_edit = self.cwd.display().to_string();
        self.filter.clear();
        self.reload();
    }

    pub fn clear_selection(&mut self) {
        self.selected.clear();
        self.selected_bytes = 0;
    }

    fn toggle(&mut self, idx: usize) {
        let Some(e) = self.entries.get(idx) else {
            return;
        };
        let (path, size) = (e.path.clone(), e.size);
        if self.selected.remove(&path) {
            self.selected_bytes = self.selected_bytes.saturating_sub(size);
        } else {
            self.selected.insert(path);
            self.selected_bytes = self.selected_bytes.saturating_add(size);
        }
    }

    /// 画浏览器；目录模式下用户点"选择此目录"时返回该目录。
    pub fn ui(&mut self, ui: &mut egui::Ui) -> Option<PathBuf> {
        let mut picked = None;
        let mut acts: Vec<Act> = Vec::new();

        ui.horizontal(|ui| {
            if ui.button("⬆ 上级").on_hover_text("返回上一级目录").clicked()
                && let Some(p) = self.cwd.parent() {
                    acts.push(Act::Nav(p.to_path_buf()));
                }
            if ui.button("⟳ 刷新").clicked() {
                self.need_reload = true;
            }
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.path_edit)
                    .desired_width(f32::INFINITY)
                    .hint_text("输入路径后回车跳转"),
            );
            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                let p = PathBuf::from(self.path_edit.trim());
                acts.push(Act::Nav(p));
            }
        });

        ui.horizontal(|ui| {
            ui.label("过滤：");
            ui.add(
                egui::TextEdit::singleline(&mut self.filter)
                    .desired_width(180.0)
                    .hint_text("文件名包含…"),
            );
            if let Some(drive) = drive_of(&self.cwd) {
                egui::ComboBox::from_id_salt("drive-pick")
                    .selected_text(drive.clone())
                    .show_ui(ui, |ui| {
                        for r in crate::util::roots() {
                            let label = r.display().to_string();
                            if ui.selectable_label(label == drive, &label).clicked() {
                                acts.push(Act::Nav(r));
                            }
                        }
                    });
            }
        });

        if let Some(err) = &self.error {
            ui.colored_label(egui::Color32::from_rgb(220, 90, 90), err);
        }

        let filter = self.filter.to_lowercase();
        let visible: Vec<usize> = (0..self.entries.len())
            .filter(|&i| filter.is_empty() || self.entries[i].name.to_lowercase().contains(&filter))
            .collect();

        let row_h = 22.0;
        let avail_h = (ui.available_height() - 34.0).max(80.0);
        let entries = &self.entries;
        let selected = &self.selected;
        let mode = self.mode;

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_min_height(avail_h);
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .max_height(avail_h)
                .show_rows(ui, row_h, visible.len(), |ui, range| {
                    for &i in &visible[range] {
                        let e = &entries[i];
                        ui.horizontal(|ui| {
                            if mode == Mode::Source {
                                let mut checked = selected.contains(&e.path);
                                if ui.checkbox(&mut checked, "").changed() {
                                    acts.push(Act::Toggle(i));
                                }
                            }
                            let icon = if e.is_dir { "📁" } else { "📄" };
                            let label = format!("{icon} {}", e.name);
                            if e.is_dir {
                                if ui
                                    .add(egui::Button::new(label).frame(false))
                                    .on_hover_text("进入目录")
                                    .clicked()
                                {
                                    acts.push(Act::Nav(e.path.clone()));
                                }
                            } else if mode == Mode::Source {
                                let is_sel = selected.contains(&e.path);
                                if ui.selectable_label(is_sel, label).clicked() {
                                    acts.push(Act::Toggle(i));
                                }
                            } else {
                                ui.label(label);
                            }
                            if !e.is_dir {
                                ui.label(
                                    egui::RichText::new(crate::util::fmt_bytes(e.size))
                                        .weak()
                                        .small(),
                                );
                            }
                            if e.mtime > 0 {
                                ui.label(
                                    egui::RichText::new(crate::util::fmt_mtime(e.mtime))
                                        .weak()
                                        .small(),
                                );
                            }
                        });
                    }
                });
        });

        ui.horizontal(|ui| {
            match self.mode {
                Mode::Source => {
                    let n = self.selected.len();
                    ui.label(format!(
                        "已选 {n} 项 / {}",
                        crate::util::fmt_bytes(self.selected_bytes)
                    ));
                    if n > 0 && ui.button("清空选择").clicked() {
                        acts.push(Act::ClearSelection);
                    }
                }
                Mode::Dir => {
                    ui.label(format!("保存到：{}", self.cwd.display()));
                    if ui.button("✔ 选择此目录").clicked() {
                        picked = Some(self.cwd.clone());
                    }
                }
            }
        });

        for a in acts {
            match a {
                Act::Toggle(i) => self.toggle(i),
                Act::Nav(p) => {
                    let p = if p.is_absolute() {
                        p
                    } else {
                        self.cwd.join(p)
                    };
                    self.go(p);
                }
                Act::ClearSelection => self.clear_selection(),
            }
        }
        if self.need_reload {
            self.reload();
        }
        picked
    }
}

fn normalize_start(p: &Path) -> PathBuf {
    if p.is_dir() {
        p.to_path_buf()
    } else {
        crate::util::home_dir()
    }
}

fn drive_of(p: &Path) -> Option<String> {
    if cfg!(windows) {
        let first = p.components().next()?;
        Some(format!("{}\\", first.as_os_str().to_string_lossy()))
    } else {
        Some("/".to_string())
    }
}
