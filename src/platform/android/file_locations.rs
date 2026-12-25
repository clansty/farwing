use std::path::PathBuf;

pub(crate) fn user_dir(key: &str, default: &str) -> Option<PathBuf> {
    let base = PathBuf::from("/sdcard");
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
        (PathBuf::from("/sdcard/Download"), "下载", "downloads"),
        (PathBuf::from("/sdcard/DCIM"), "相册", "pictures"),
        (PathBuf::from("/sdcard/Documents"), "文档", "documents"),
        (PathBuf::from("/sdcard"), "内部存储", "home"),
    ]
}
