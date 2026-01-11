use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Multipart, Path, Query, State},
    http::{header, StatusCode},
    response::{Html, Response},
    routing::{get, post},
    Router,
};
use futures::TryStreamExt;
use bytes::Bytes;
use chrono::{DateTime, Local};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::PathBuf,
};
use tokio::io::AsyncWriteExt;
use tower_http::cors::CorsLayer;
use zip::write::{FileOptions, ZipWriter};

#[derive(Clone)]
struct AppState {
    base_dir: PathBuf,
    chat_dir: PathBuf,
}

#[derive(Deserialize)]
struct ListQuery {
    path: Option<String>,
}

#[derive(Serialize)]
struct FileInfo {
    name: String,
    path: String,
    is_dir: bool,
    size: Option<u64>,
}

#[derive(Serialize)]
struct ChatMessage {
    id: String,
    content: String,
    time: String,
    title: Option<String>,
}

#[derive(Deserialize)]
struct ChatRequest {
    content: String,
    #[serde(default)]
    title: Option<String>,
}

#[derive(Serialize)]
struct ApiResponse<T> {
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[tokio::main]
async fn main() {
    // 加载 .env 文件（如果存在）
    if let Err(e) = dotenvy::dotenv() {
        eprintln!("注意: 无法加载 .env 文件: {}（将使用环境变量或默认值）", e);
    }

    // 读取端口配置（默认 3000）
    let port = std::env::var("PORT")
        .unwrap_or_else(|_| "3000".to_string())
        .parse::<u16>()
        .unwrap_or_else(|_| {
            eprintln!("警告: PORT 环境变量无效，使用默认端口 3000");
            3000
        });

    // 读取服务目录配置（默认当前目录）
    let base_dir = std::env::var("BASE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap());

    // 读取聊天记录目录配置（默认 base_dir/chats）
    let chat_dir = std::env::var("CHAT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| base_dir.join("chats"));

    // 确保目录存在
    if let Err(e) = std::fs::create_dir_all(&base_dir) {
        eprintln!("错误: 无法创建服务目录 {}: {}", base_dir.display(), e);
        std::process::exit(1);
    }

    if let Err(e) = std::fs::create_dir_all(&chat_dir) {
        eprintln!("警告: 无法创建聊天记录目录 {}: {}", chat_dir.display(), e);
    }

    let bind_addr = format!("0.0.0.0:{}", port);
    println!("文件服务启动在: http://{}", bind_addr);
    println!("服务目录: {}", base_dir.display());
    println!("聊天记录目录: {}", chat_dir.display());

    let state = AppState { base_dir, chat_dir };

    let app = Router::new()
        .route("/", get(index))
        .route("/api/list", get(list_files))
        .route("/api/download/*path", get(download_file))
        .route("/api/upload", post(upload_file))
        .route("/api/chat", post(save_chat))
        .route("/api/chats", get(list_chats))
        .layer(DefaultBodyLimit::max(1024 * 1024 * 1024)) // 设置最大请求体大小为1GB
        .layer(CorsLayer::permissive())
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .unwrap_or_else(|e| {
            eprintln!("错误: 无法绑定地址 {}: {}", bind_addr, e);
            std::process::exit(1);
        });
    
    println!("服务器已启动，按 Ctrl+C 停止");
    axum::serve(listener, app).await.unwrap();
}

async fn index() -> Html<&'static str> {
    Html(include_str!("../static/index.html"))
}

async fn list_files(
    State(state): State<AppState>,
    Query(params): Query<ListQuery>,
) -> Result<axum::Json<Vec<FileInfo>>, StatusCode> {
    let target_path = if let Some(ref path) = params.path {
        state.base_dir.join(path)
    } else {
        state.base_dir.clone()
    };

    if !is_safe_path(&target_path, &state.base_dir) {
        return Err(StatusCode::FORBIDDEN);
    }

    let mut files = Vec::new();

    match std::fs::read_dir(&target_path) {
        Ok(entries) => {
            for entry in entries {
                if let Ok(entry) = entry {
                    let path = entry.path();
                    let metadata = match path.metadata() {
                        Ok(m) => m,
                        Err(_) => continue,
                    };

                    let is_dir = metadata.is_dir();
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("")
                        .to_string();

                    let relative_path = match path.strip_prefix(&state.base_dir) {
                        Ok(p) => p.to_string_lossy().to_string(),
                        Err(_) => continue,
                    };

                    files.push(FileInfo {
                        name,
                        path: relative_path,
                        is_dir,
                        size: if is_dir { None } else { Some(metadata.len()) },
                    });
                }
            }
        }
        Err(_) => return Err(StatusCode::NOT_FOUND),
    }

    files.sort_by(|a, b| {
        match (a.is_dir, b.is_dir) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.name.cmp(&b.name),
        }
    });

    Ok(axum::Json(files))
}

async fn download_file(
    State(state): State<AppState>,
    Path(path): Path<String>,
) -> Result<Response, StatusCode> {
    let file_path = state.base_dir.join(&path);

    if !is_safe_path(&file_path, &state.base_dir) {
        return Err(StatusCode::FORBIDDEN);
    }

    let metadata = match std::fs::metadata(&file_path) {
        Ok(m) => m,
        Err(_) => return Err(StatusCode::NOT_FOUND),
    };

    if metadata.is_file() {
        download_single_file(&file_path).await
    } else if metadata.is_dir() {
        download_directory(&file_path, &state.base_dir).await
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}

async fn download_single_file(file_path: &PathBuf) -> Result<Response, StatusCode> {
    let file_name = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");

    match tokio::fs::read(file_path).await {
        Ok(content) => {
            let response = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{}\"", file_name),
                )
                .body(Body::from(content))
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            Ok(response)
        }
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn download_directory(
    dir_path: &PathBuf,
    base_dir: &PathBuf,
) -> Result<Response, StatusCode> {
    let dir_name = dir_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("directory");

    // 在内存中创建zip
    let zip_buffer = tokio::task::spawn_blocking({
        let dir_path = dir_path.clone();
        let base_dir = base_dir.clone();
        move || -> Result<Vec<u8>, String> {
            let mut zip_buffer = Vec::new();
            {
                let mut zip = ZipWriter::new(std::io::Cursor::new(&mut zip_buffer));
                let options = FileOptions::default().compression_method(zip::CompressionMethod::Deflated);
                add_dir_to_zip(&mut zip, &dir_path, &base_dir, options)
                    .map_err(|e| e.to_string())?;
                zip.finish().map_err(|e| e.to_string())?;
            }
            Ok(zip_buffer)
        }
    })
    .await
    .map_err(|e| {
        eprintln!("压缩任务失败: {}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?
    .map_err(|e| {
        eprintln!("压缩目录失败: {}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    let response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/zip")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{}.zip\"", dir_name),
        )
        .body(Body::from(zip_buffer))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    Ok(response)
}

fn add_dir_to_zip(
    zip: &mut ZipWriter<std::io::Cursor<&mut Vec<u8>>>,
    dir_path: &PathBuf,
    base_dir: &PathBuf,
    options: FileOptions,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let entries = std::fs::read_dir(dir_path)?;

    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let metadata = path.metadata()?;

        let relative_path = path
            .strip_prefix(base_dir)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");

        if metadata.is_file() {
            let mut file = std::fs::File::open(&path)?;
            zip.start_file(&relative_path, options)?;
            std::io::copy(&mut file, zip)?;
        } else if metadata.is_dir() {
            if !relative_path.ends_with('/') {
                zip.add_directory(format!("{}/", relative_path), options)?;
            }
            add_dir_to_zip(zip, &path, base_dir, options)?;
        }
    }

    Ok(())
}

async fn upload_file(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Result<axum::Json<ApiResponse<HashMap<String, String>>>, StatusCode> {
    let mut result = HashMap::new();

    while let Some(field) = multipart.next_field().await.map_err(|_| StatusCode::BAD_REQUEST)? {
        let file_name = field.file_name().unwrap_or("").to_string();

        if file_name.is_empty() {
            continue;
        }

        // 检查文件名是否包含路径遍历字符
        if file_name.contains("..") || file_name.contains('/') || file_name.contains('\\') {
            result.insert(file_name.clone(), "文件名包含非法字符".to_string());
            continue;
        }

        // 构建目标路径（直接在base_dir下）
        // 由于文件名已经检查不包含路径遍历字符，使用join方法应该是安全的
        let target_path = state.base_dir.join(&file_name);

        // 使用流式处理上传大文件，避免将整个文件加载到内存
        match tokio::fs::File::create(&target_path).await {
            Ok(mut file) => {
                let mut stream = field.into_stream();
                let mut total_written = 0u64;
                let mut stream_error = None;

                // 逐块读取流并写入文件
                while let Some(chunk_result) = stream.next().await {
                    match chunk_result {
                        Ok(chunk) => {
                            let len = chunk.len() as u64;
                            match file.write_all(&chunk).await {
                                Ok(_) => {
                                    total_written += len;
                                }
                                Err(e) => {
                                    stream_error = Some(format!("写入失败: {} ({})", e, e.kind()));
                                    eprintln!("文件写入错误 {}: {}", file_name, stream_error.as_ref().unwrap());
                                    break;
                                }
                            }
                        }
                        Err(e) => {
                            stream_error = Some(format!("读取数据流失败: {}", e));
                            eprintln!("数据流读取错误 {}: {}", file_name, stream_error.as_ref().unwrap());
                            break;
                        }
                    }
                }

                match stream_error {
                    Some(error_msg) => {
                        result.insert(file_name.clone(), error_msg);
                    }
                    None => {
                        // 确保文件被刷新到磁盘
                        match file.sync_all().await {
                            Ok(_) => {
                                eprintln!("文件上传成功 {}: {} 字节 ({:.2} MB)", file_name, total_written, total_written as f64 / 1024.0 / 1024.0);
                                result.insert(file_name.clone(), format!("上传成功 ({} 字节, {:.2} MB)", total_written, total_written as f64 / 1024.0 / 1024.0));
                            }
                            Err(e) => {
                                let error_msg = format!("同步文件失败: {} ({})", e, e.kind());
                                eprintln!("文件同步错误 {}: {}", file_name, error_msg);
                                result.insert(file_name.clone(), error_msg);
                            }
                        }
                    }
                }
            }
            Err(e) => {
                let error_msg = format!("创建文件失败: {} ({})", e, e.kind());
                eprintln!("文件创建错误 {}: {}", file_name, error_msg);
                result.insert(file_name.clone(), error_msg);
            }
        }
    }

    Ok(axum::Json(ApiResponse {
        success: true,
        data: Some(result),
        error: None,
    }))
}

async fn save_chat(
    State(state): State<AppState>,
    axum::Json(req): axum::Json<ChatRequest>,
) -> Result<axum::Json<ApiResponse<String>>, StatusCode> {
    if req.content.trim().is_empty() {
        return Ok(axum::Json(ApiResponse {
            success: false,
            data: None,
            error: Some("内容不能为空".to_string()),
        }));
    }

    let now: DateTime<Local> = Local::now();
    // 使用格式 YYYYMMDDHHMMSS (无下划线) 以便与解析逻辑匹配
    let timestamp = now.format("%Y%m%d%H%M%S");
    let title = req.title.clone().filter(|t| !t.trim().is_empty());
    
    let filename = format!("{}.txt", timestamp);
    let file_path = state.chat_dir.join(&filename);

    let content = req.content;

    match tokio::fs::write(&file_path, &content).await {
        Ok(_) => Ok(axum::Json(ApiResponse {
            success: true,
            data: Some(filename),
            error: None,
        })),
        Err(e) => {
            eprintln!("保存聊天记录失败: {}", e);
            Ok(axum::Json(ApiResponse {
                success: false,
                data: None,
                error: Some(format!("保存失败: {}", e)),
            }))
        }
    }
}

async fn list_chats(State(state): State<AppState>) -> Result<axum::Json<Vec<ChatMessage>>, StatusCode> {
    let mut chats = Vec::new();

    match std::fs::read_dir(&state.chat_dir) {
        Ok(entries) => {
            for entry in entries {
                if let Ok(entry) = entry {
                    let path = entry.path();
                    if path.is_file() {
                        if let Some(ext) = path.extension() {
                            if ext == "txt" {
                                if let Ok(content) = tokio::fs::read_to_string(&path).await {
                                    let filename = path
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("")
                                        .to_string();

                                    // 从文件名提取时间戳 (格式: YYYYMMDDHHMMSS.txt 或 YYYYMMDD_HHMMSS.txt)
                                    let time_str = {
                                        let timestamp = filename.trim_end_matches(".txt");
                                        // 移除下划线（支持旧格式）
                                        let timestamp_clean = timestamp.replace('_', "");
                                        
                                        if timestamp_clean.len() == 14 && timestamp_clean.chars().all(|c| c.is_ascii_digit()) {
                                            format!(
                                                "{}-{}-{} {}:{}:{}",
                                                &timestamp_clean[0..4],
                                                &timestamp_clean[4..6],
                                                &timestamp_clean[6..8],
                                                &timestamp_clean[8..10],
                                                &timestamp_clean[10..12],
                                                &timestamp_clean[12..14]
                                            )
                                        } else {
                                            "未知时间".to_string()
                                        }
                                    };

                                    chats.push(ChatMessage {
                                        id: filename.clone(),
                                        content,
                                        time: time_str,
                                        title: None,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
        Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
    }

    // 按时间正序排列（最早的在上，最新的在下）
    chats.sort_by(|a, b| a.id.cmp(&b.id));

    Ok(axum::Json(chats))
}

fn is_safe_path(path: &PathBuf, base: &PathBuf) -> bool {
    path.canonicalize()
        .and_then(|p| base.canonicalize().map(|b| p.starts_with(b)))
        .unwrap_or(false)
}

fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ if c.is_control() => '_',
            _ => c,
        })
        .take(50)
        .collect()
}