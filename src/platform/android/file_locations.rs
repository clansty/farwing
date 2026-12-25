use std::path::PathBuf;

pub(crate) fn user_dir(key: &str, default: &str) -> Option<PathBuf> {
    // 使用真实路径避免 /sdcard 符号链接触发文件传输的 symlink 安全校验拒绝。
    let base = PathBuf::from("/storage/emulated/0");
    Some(match key {
        "DOWNLOAD" => base.join("Download"),
        "PICTURES" => base.join("Pictures"),
        "MOVIES" | "VIDEOS" => base.join("Movies"),
        "MUSIC" => base.join("Music"),
        "DOCUMENTS" => base.join("Documents"),
        _ => base.join(default),
    })
}

pub(crate) fn known_folders() -> Vec<(PathBuf, &'static str, &'static str)> {
    vec![
        (PathBuf::from("/storage/emulated/0/Download"), "下载", "downloads"),
        (PathBuf::from("/storage/emulated/0/DCIM"), "相册", "pictures"),
        (PathBuf::from("/storage/emulated/0/Documents"), "文档", "documents"),
        (PathBuf::from("/storage/emulated/0"), "内部存储", "home"),
    ]
}
