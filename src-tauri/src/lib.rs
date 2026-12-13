mod processor;

use std::fs;
use std::path::PathBuf;
use processor::{ProcessOptions, ProcessResult, ScannedFile};

fn get_settings_path() -> PathBuf {
    let base = dirs::data_dir().unwrap_or_else(|| PathBuf::from("."));
    let dir = base.join("com.pixelslim.desktop");
    if !dir.exists() {
        let _ = fs::create_dir_all(&dir);
    }
    dir.join("settings.json")
}

#[tauri::command]
async fn process_image(file_path: String, options: ProcessOptions) -> Result<ProcessResult, String> {
    tauri::async_runtime::spawn_blocking(move || processor::process_image_file(&file_path, &options))
        .await
        .map_err(|e| format!("Worker task failed: {}", e))?
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PathMetadata {
    pub path: String,
    pub name: String,
    pub size: u64,
}

#[tauri::command]
async fn inspect_paths(paths: Vec<String>) -> Vec<PathMetadata> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut list = Vec::new();
        let supported_exts = ["png", "jpg", "jpeg", "webp", "svg", "gif", "avif"];

        for p_str in paths {
            let path = std::path::Path::new(&p_str);
            if !path.exists() {
                continue;
            }
            if path.is_dir() {
                let scanned = processor::scan_dir_for_images(&p_str);
                for s in scanned {
                    list.push(PathMetadata {
                        path: s.path,
                        name: s.name,
                        size: s.size,
                    });
                }
            } else if path.is_file() {
                if let Some(ext) = path.extension().and_then(|s| s.to_str()).map(|s| s.to_lowercase()) {
                    if supported_exts.contains(&ext.as_str()) {
                        let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
                        list.push(PathMetadata {
                            path: p_str,
                            name,
                            size,
                        });
                    }
                }
            }
        }
        list
    })
    .await
    .unwrap_or_default()
}

#[tauri::command]
async fn scan_directory(dir_path: String) -> Vec<ScannedFile> {
    tauri::async_runtime::spawn_blocking(move || processor::scan_dir_for_images(&dir_path))
        .await
        .unwrap_or_default()
}

#[tauri::command]
async fn select_directory() -> Option<String> {
    let folder = rfd::AsyncFileDialog::new()
        .set_title("Select Output Folder")
        .pick_folder()
        .await;
    folder.map(|f| f.path().to_string_lossy().to_string())
}

#[tauri::command]
async fn open_files_dialog() -> Vec<String> {
    let files = rfd::AsyncFileDialog::new()
        .set_title("Select Images")
        .add_filter("Images", &["png", "jpg", "jpeg", "webp", "svg", "gif", "avif"])
        .pick_files()
        .await;
    match files {
        Some(list) => list.into_iter().map(|f| f.path().to_string_lossy().to_string()).collect(),
        None => Vec::new(),
    }
}

#[tauri::command]
fn load_settings() -> serde_json::Value {
    let path = get_settings_path();
    if path.exists() {
        if let Ok(content) = fs::read_to_string(&path) {
            if let Ok(val) = serde_json::from_str(&content) {
                return val;
            }
        }
    }
    serde_json::json!({
        "targetFormat": "original",
        "compressionMode": "smart",
        "targetSize": 500,
        "targetUnit": "KB",
        "quality": 82,
        "lossless": false,
        "maxWidth": "",
        "svgMode": "posterize",
        "destType": "same",
        "suffix": "",
        "outputDir": "",
        "replaceOriginal": false,
        "autoProcessSingle": false,
        "theme": "system"
    })
}

#[tauri::command]
fn save_settings(settings: serde_json::Value) -> Result<bool, String> {
    let path = get_settings_path();
    let json_str = serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?;
    fs::write(&path, json_str).map_err(|e| e.to_string())?;
    Ok(true)
}

#[tauri::command]
fn reveal_in_finder(file_path: String) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg("-R")
            .arg(&file_path)
            .spawn();
    }
}

#[tauri::command]
async fn write_clipboard_image(file_path: String) -> bool {
    tauri::async_runtime::spawn_blocking(move || {
        #[cfg(target_os = "macos")]
        {
            let path = std::path::Path::new(&file_path);
            if !path.exists() {
                return false;
            }
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_lowercase())
                .unwrap_or_default();

            if ext == "svg" {
                if let Ok(svg_text) = fs::read_to_string(path) {
                    return write_clipboard_text_sync(&svg_text);
                }
                return false;
            }

            // AppleScript `read ... as «class PNGf»` requires an actual PNG file on disk.
            // For non-PNG formats (WebP, JPEG, AVIF, GIF), decode to a temp PNG first.
            let mut temp_png: Option<PathBuf> = None;
            let png_path_str = if ext == "png" {
                file_path.clone()
            } else {
                let Ok(img) = processor::decode_to_dynamic_image(path) else {
                    return false;
                };
                let cache_dir = dirs::data_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join("com.pixelslim.desktop")
                    .join("clipboard_cache");
                let _ = fs::create_dir_all(&cache_dir);
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                let tmp = cache_dir.join(format!("copy-{}.png", ts));
                if img.save_with_format(&tmp, image::ImageFormat::Png).is_err() {
                    return false;
                }
                let s = tmp.to_string_lossy().to_string();
                temp_png = Some(tmp);
                s
            };

            let script = format!(
                "set the clipboard to (read (POSIX file \"{}\") as «class PNGf»)",
                png_path_str.replace('"', "\\\"")
            );
            let ok = std::process::Command::new("osascript")
                .arg("-e")
                .arg(&script)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);

            if let Some(tmp) = temp_png {
                let _ = fs::remove_file(tmp);
            }
            ok
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = file_path;
            false
        }
    })
    .await
    .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn write_clipboard_text_sync(text: &str) -> bool {
    use std::io::Write;
    if let Ok(mut child) = std::process::Command::new("pbcopy")
        .stdin(std::process::Stdio::piped())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        return child.wait().map(|s| s.success()).unwrap_or(false);
    }
    false
}

#[tauri::command]
fn write_clipboard_text(text: String) -> bool {
    #[cfg(target_os = "macos")]
    {
        write_clipboard_text_sync(&text)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = text;
        false
    }
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardImageInfo {
    pub file_path: String,
    pub file_name: String,
    pub size: u64,
}

fn cleanup_clipboard_cache(cache_dir: &std::path::Path) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    let max_age = std::time::Duration::from_secs(60 * 60 * 24);
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = entry.metadata() {
            if let Ok(modified) = meta.modified() {
                if now.duration_since(modified).unwrap_or_default() > max_age {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }
}

#[tauri::command]
async fn read_clipboard_image() -> Option<ClipboardImageInfo> {
    tauri::async_runtime::spawn_blocking(move || {
        #[cfg(target_os = "macos")]
        {
            let cache_dir = dirs::data_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("com.pixelslim.desktop")
                .join("clipboard_cache");
            let _ = fs::create_dir_all(&cache_dir);
            cleanup_clipboard_cache(&cache_dir);
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let file_name = format!("screenshot-{}.png", timestamp);
            let file_path = cache_dir.join(&file_name);
            let file_path_str = file_path.to_string_lossy().to_string();

            // Try PNG clipboard class first; fall back to TIFF (Preview/Safari) via sips
            let script = format!(
                r#"try
    set pngData to (the clipboard as «class PNGf»)
    set fRef to open for access (POSIX file "{p}") with write permission
    set eof fRef to 0
    write pngData to fRef
    close access fRef
    return "png"
on error
    try
        set tiffData to (the clipboard as «class TIFF»)
        set fRef to open for access (POSIX file "{p}.tiff") with write permission
        set eof fRef to 0
        write tiffData to fRef
        close access fRef
        return "tiff"
    on error
        return "fail"
    end try
end try"#,
                p = file_path_str.replace('"', "\\\"")
            );

            if let Ok(output) = std::process::Command::new("osascript").arg("-e").arg(&script).output() {
                let kind = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if kind == "tiff" {
                    let tiff_path = format!("{}.tiff", file_path_str);
                    let _ = std::process::Command::new("sips")
                        .args(["-s", "format", "png", &tiff_path, "--out", &file_path_str])
                        .output();
                    let _ = fs::remove_file(&tiff_path);
                }
                if (kind == "png" || kind == "tiff") && file_path.exists() {
                    if let Ok(meta) = fs::metadata(&file_path) {
                        if meta.len() > 0 {
                            return Some(ClipboardImageInfo {
                                file_path: file_path_str,
                                file_name,
                                size: meta.len(),
                            });
                        }
                    }
                }
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

fn build_drag_preview_bytes(abs_path: &std::path::Path) -> Vec<u8> {
    if let Ok(img) = processor::decode_to_dynamic_image(abs_path) {
        let thumb = img.thumbnail(96, 96);
        let mut buf = Vec::new();
        if thumb
            .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .is_ok()
            && !buf.is_empty()
        {
            return buf;
        }
    }
    include_bytes!("../icons/128x128.png").to_vec()
}

#[tauri::command]
fn start_drag(app: tauri::AppHandle, window: tauri::Window, file_path: String) -> Result<(), String> {
    use tauri::Emitter;
    let path = std::path::Path::new(&file_path);
    if !path.exists() {
        return Err(format!("File does not exist: {}", file_path));
    }
    let abs_path = fs::canonicalize(path).map_err(|e| e.to_string())?;
    let preview = drag::Image::Raw(build_drag_preview_bytes(&abs_path));

    let app_for_cb = app.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    app.run_on_main_thread(move || {
        #[cfg(target_os = "linux")]
        let res = Err::<(), String>("Native file drag not implemented on Linux".to_string());
        #[cfg(not(target_os = "linux"))]
        let res = drag::start_drag(
            &window,
            drag::DragItem::Files(vec![abs_path]),
            preview,
            move |_result, _pos| {
                let _ = app_for_cb.emit("pixelslim://drag-out-ended", ());
            },
            drag::Options::default(),
        )
        .map_err(|e| e.to_string());
        let _ = tx.send(res);
    })
    .map_err(|e| e.to_string())?;

    rx.recv().map_err(|e| e.to_string())?
}

#[tauri::command]
fn get_app_version(app: tauri::AppHandle) -> String {
    app.package_info().version.to_string()
}

#[tauri::command]
fn open_url(url: String) -> Result<(), String> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err("Only http/https URLs are supported".to_string());
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&url)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", &url])
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(&url)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            process_image,
            inspect_paths,
            scan_directory,
            select_directory,
            open_files_dialog,
            load_settings,
            save_settings,
            reveal_in_finder,
            start_drag,
            read_clipboard_image,
            write_clipboard_image,
            write_clipboard_text,
            open_url,
            get_app_version
        ])
        .run(tauri::generate_context!())
        .expect("error while running PixelSlim application");
}

