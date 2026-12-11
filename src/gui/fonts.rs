//! 中文字体加载：egui 默认字体没有 CJK 字形，需要从系统字体里挑一个。

/// 候选字体（路径，TTF/OTF 集合内的索引）。
const CANDIDATES: &[(&str, u32)] = &[
    ("C:/Windows/Fonts/msyh.ttc", 0),
    ("C:/Windows/Fonts/msyh.ttf", 0),
    ("C:/Windows/Fonts/msyhbd.ttc", 0),
    ("C:/Windows/Fonts/simhei.ttf", 0),
    ("C:/Windows/Fonts/simsun.ttc", 0),
    ("C:/Windows/Fonts/msjh.ttc", 0),
    ("/System/Library/Fonts/PingFang.ttc", 0),
    ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 0),
    ("/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc", 0),
    ("/usr/share/fonts/truetype/wqy/wqy-microhei.ttc", 0),
];

/// 安装 CJK 回退字体，返回实际使用的字体路径。
///
/// 用 `FontPriority::Lowest` 挂到两个字体族末尾：
/// 拉丁字符仍用 egui 自带字体，只有缺字形时才回退到中文字体。
pub fn install(ctx: &egui::Context) -> Option<String> {
    for (path, index) in CANDIDATES {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let mut data = egui::FontData::from_owned(bytes);
        data.index = *index;
        ctx.add_font(egui::FontInsert::new(
            "cjk-fallback",
            data,
            vec![
                egui::InsertFontFamily {
                    family: egui::FontFamily::Proportional,
                    priority: egui::FontPriority::Lowest,
                },
                egui::InsertFontFamily {
                    family: egui::FontFamily::Monospace,
                    priority: egui::FontPriority::Lowest,
                },
            ],
        ));
        eprintln!("lfcopy: 已加载中文字体 {path}");
        return Some((*path).to_string());
    }
    eprintln!("lfcopy: 警告：未找到中文字体，界面中文可能显示为方块");
    None
}
