use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Multipart, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::File,
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc;
use tokio_util::io::ReaderStream;
use tower_http::cors::CorsLayer;

const JOBS_DIR: &str = "jobs";
const CMT_MAGIC: &[u8; 4] = b"CMT1";
const MAX_NAME_BYTES: usize = 1024;
const JOB_TTL: Duration = Duration::from_secs(2 * 60 * 60); // 2 hours

static JOB_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
struct AppState {
    jobs: Arc<Mutex<HashMap<String, JobEntry>>>,
}

struct JobEntry {
    path: PathBuf,
    download_name: String,
    created_at: Instant,
}

#[derive(Serialize)]
struct JobResponse {
    status: String,
    job_id: String,
    download_url: String,
    filename: String,
    download_name: String,
    input_size: u64,
    output_size: u64,
    ratio: f32,
    legacy_format: bool,
    message: String,
}

#[derive(Deserialize)]
struct DownloadQuery {
    id: String,
}

#[tokio::main]
async fn main() {
    // Start with a clean jobs directory so orphaned temp files don't linger across restarts
    let _ = std::fs::remove_dir_all(JOBS_DIR);
    std::fs::create_dir_all(JOBS_DIR).expect("failed to create jobs directory");

    let state = AppState {
        jobs: Arc::new(Mutex::new(HashMap::new())),
    };

    let port = std::env::var("PORT")
        .unwrap_or_else(|_| "8080".to_string())
        .parse::<u16>()
        .unwrap_or(8080);
    let addr = SocketAddr::from(([0, 0, 0, 0], port));

    let app = Router::new()
        .route("/", get(serve_dashboard))
        .route(
            "/api/health",
            get(|| async { "Compact Transcoder Engine Online" }),
        )
        .route("/api/compress", post(handle_compress))
        .route("/api/decompress", post(handle_decompress))
        .route("/api/download", get(handle_download))
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024 * 1024)) // Allow up to 64GB payloads
        .layer(CorsLayer::permissive())
        .with_state(state);

    println!("Starting Compact Studio (Streaming Engine) on http://{}", addr);
    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

async fn serve_dashboard() -> Html<&'static str> {
    Html(include_str!("../index.html"))
}

fn make_job_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = JOB_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}_{}", nanos, seq)
}

fn cleanup_expired_jobs(state: &AppState) {
    let mut expired_paths = Vec::new();
    if let Ok(mut jobs) = state.jobs.lock() {
        let now = Instant::now();
        jobs.retain(|_, entry| {
            if now.duration_since(entry.created_at) > JOB_TTL {
                expired_paths.push(entry.path.clone());
                false
            } else {
                true
            }
        });
    }
    for path in expired_paths {
        let _ = std::fs::remove_file(path);
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn sanitize_filename(raw: &str) -> String {
    let base = raw.rsplit(|c| c == '/' || c == '\\').next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|c| {
            !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') && !c.is_control()
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches('.');
    let limited = truncate_utf8(trimmed, MAX_NAME_BYTES).trim().trim_end_matches('.');
    if limited.is_empty() || limited == "." || limited == ".." {
        "file.bin".to_string()
    } else {
        limited.to_string()
    }
}

fn legacy_output_name(uploaded: &str) -> String {
    let base = sanitize_filename(uploaded);
    let stripped = match base.rsplit_once('.') {
        Some((stem, ext)) if ext.eq_ignore_ascii_case("cmt") && !stem.is_empty() => stem,
        Some(("", ext)) if ext.eq_ignore_ascii_case("cmt") => "restored_file",
        _ => base.as_str(),
    };
    if stripped.contains('.') {
        sanitize_filename(stripped)
    } else {
        sanitize_filename(&format!("{}_restored.bin", stripped))
    }
}

fn content_disposition(filename: &str) -> String {
    let ascii_fallback: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let ascii_fallback = ascii_fallback.trim();
    let ascii_fallback = if ascii_fallback.is_empty() {
        "download.bin"
    } else {
        ascii_fallback
    };

    let mut encoded = String::with_capacity(filename.len());
    for &b in filename.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{:02X}", b));
        }
    }

    format!(
        "attachment; filename=\"{}\"; filename*=UTF-8''{}",
        ascii_fallback, encoded
    )
}

fn json_error(status: StatusCode, code: &str, message: impl Into<String>) -> (StatusCode, Json<JobResponse>) {
    (
        status,
        Json(JobResponse {
            status: code.to_string(),
            job_id: String::new(),
            download_url: String::new(),
            filename: String::new(),
            download_name: String::new(),
            input_size: 0,
            output_size: 0,
            ratio: 0.0,
            legacy_format: false,
            message: message.into(),
        }),
    )
}

async fn handle_compress(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> (StatusCode, Json<JobResponse>) {
    cleanup_expired_jobs(&state);

    loop {
        let mut field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "error_no_file",
                    "No file was uploaded.",
                );
            }
            Err(e) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "error_multipart",
                    format!("Upload stream failed: {}", e),
                );
            }
        };

        if field.file_name().is_none() && field.name() != Some("file") {
            continue;
        }

        let clean_name = sanitize_filename(field.file_name().unwrap_or("file.bin"));
        let job_id = make_job_id();
        let out_path = PathBuf::from(JOBS_DIR).join(format!("{}.cmt", job_id));
        let download_name = format!("{}.cmt", clean_name);

        let (tx, mut rx) = mpsc::channel::<Bytes>(8);
        let out_for_task = out_path.clone();
        let name_for_header = clean_name.clone();

        let encode_task = tokio::task::spawn_blocking(move || -> std::io::Result<u64> {
            let file = File::create(&out_for_task)?;
            let mut writer = BufWriter::new(file);

            // CMT1 header: 4-byte magic + 2-byte LE filename length + UTF-8 filename
            let name_bytes = name_for_header.as_bytes();
            let name_len = name_bytes.len() as u16;
            writer.write_all(CMT_MAGIC)?;
            writer.write_all(&name_len.to_le_bytes())?;
            writer.write_all(name_bytes)?;

            let mut encoder = zstd::stream::Encoder::new(writer, 3)?;
            while let Some(chunk) = rx.blocking_recv() {
                encoder.write_all(&chunk)?;
            }
            let mut writer = encoder.finish()?;
            writer.flush()?;
            Ok(std::fs::metadata(&out_for_task)?.len())
        });

        let mut input_size: u64 = 0;
        let mut upload_err: Option<String> = None;

        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    input_size += chunk.len() as u64;
                    if tx.send(chunk).await.is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    upload_err = Some(format!("Interrupted while reading upload: {}", e));
                    break;
                }
            }
        }

        drop(tx);
        let encode_result = encode_task.await;

        if let Some(err) = upload_err {
            let _ = std::fs::remove_file(&out_path);
            return json_error(StatusCode::BAD_REQUEST, "error_upload_chunk", err);
        }

        let output_size = match encode_result {
            Ok(Ok(size)) => size,
            Ok(Err(e)) => {
                let _ = std::fs::remove_file(&out_path);
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "error_compress",
                    format!("Compression failed: {}", e),
                );
            }
            Err(e) => {
                let _ = std::fs::remove_file(&out_path);
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "error_task_join",
                    format!("Compression worker failed: {}", e),
                );
            }
        };

        if input_size == 0 {
            let _ = std::fs::remove_file(&out_path);
            return json_error(
                StatusCode::BAD_REQUEST,
                "error_empty_file",
                "Uploaded file is empty.",
            );
        }

        let ratio = 1.0 - (output_size as f32 / input_size as f32);
        if let Ok(mut jobs) = state.jobs.lock() {
            jobs.insert(
                job_id.clone(),
                JobEntry {
                    path: out_path,
                    download_name: download_name.clone(),
                    created_at: Instant::now(),
                },
            );
        }

        return (
            StatusCode::OK,
            Json(JobResponse {
                status: "success".to_string(),
                download_url: format!("/api/download?id={}", job_id),
                job_id,
                filename: clean_name,
                download_name,
                input_size,
                output_size,
                ratio,
                legacy_format: false,
                message: "Compression complete.".to_string(),
            }),
        );
    }
}

async fn handle_decompress(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> (StatusCode, Json<JobResponse>) {
    cleanup_expired_jobs(&state);

    let job_id = make_job_id();
    let temp_input_path = PathBuf::from(JOBS_DIR).join(format!("in_{}.tmp", job_id));
    let mut uploaded_name = "archive.cmt".to_string();
    let mut requested_name: Option<String> = None;
    let mut compressed_size: u64 = 0;
    let mut received_file = false;

    loop {
        let mut field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                let _ = std::fs::remove_file(&temp_input_path);
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "error_multipart",
                    format!("Upload stream failed: {}", e),
                );
            }
        };

        let field_name = field.name().unwrap_or("").to_string();
        if field_name == "output_name" {
            if let Ok(text) = field.text().await {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    requested_name = Some(trimmed.to_string());
                }
            }
            continue;
        }

        if received_file || (field.file_name().is_none() && field_name != "file") {
            continue;
        }

        if let Some(name) = field.file_name() {
            if !name.is_empty() {
                uploaded_name = name.to_string();
            }
        }

        let mut temp_file = match File::create(&temp_input_path) {
            Ok(f) => f,
            Err(e) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "error_temp_create",
                    format!("Could not create temp file: {}", e),
                );
            }
        };

        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    compressed_size += chunk.len() as u64;
                    if let Err(e) = temp_file.write_all(&chunk) {
                        drop(temp_file);
                        let _ = std::fs::remove_file(&temp_input_path);
                        return json_error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "error_temp_write",
                            format!("Failed writing upload to disk: {}", e),
                        );
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    drop(temp_file);
                    let _ = std::fs::remove_file(&temp_input_path);
                    return json_error(
                        StatusCode::BAD_REQUEST,
                        "error_upload_chunk",
                        format!("Interrupted while reading upload: {}", e),
                    );
                }
            }
        }

        if let Err(e) = temp_file.flush() {
            drop(temp_file);
            let _ = std::fs::remove_file(&temp_input_path);
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "error_temp_flush",
                format!("Failed flushing temp file: {}", e),
            );
        }

        received_file = true;
    }

    if !received_file {
        let _ = std::fs::remove_file(&temp_input_path);
        return json_error(
            StatusCode::BAD_REQUEST,
            "error_no_file",
            "No .cmt file was uploaded.",
        );
    }

    if compressed_size == 0 {
        let _ = std::fs::remove_file(&temp_input_path);
        return json_error(
            StatusCode::BAD_REQUEST,
            "error_empty_file",
            "Uploaded .cmt file is empty.",
        );
    }

    let out_path = PathBuf::from(JOBS_DIR).join(format!("out_{}.bin", job_id));
    let temp_for_task = temp_input_path.clone();
    let out_for_task = out_path.clone();
    let uploaded_for_task = uploaded_name.clone();

    let decode_result =
        tokio::task::spawn_blocking(move || -> std::io::Result<(String, bool, u64)> {
            let src = File::open(&temp_for_task)?;
            let mut reader = BufReader::new(src);

            let mut magic = [0u8; 4];
            reader.read_exact(&mut magic)?;

            let embedded_name: Option<String> = if &magic == CMT_MAGIC {
                let mut len_buf = [0u8; 2];
                reader.read_exact(&mut len_buf)?;
                let name_len = u16::from_le_bytes(len_buf) as usize;
                if name_len == 0 || name_len > MAX_NAME_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "Invalid filename length in .cmt header",
                    ));
                }
                let mut name_bytes = vec![0u8; name_len];
                reader.read_exact(&mut name_bytes)?;
                let decoded_name = String::from_utf8(name_bytes).map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "Invalid UTF-8 filename in .cmt header",
                    )
                })?;
                Some(sanitize_filename(&decoded_name))
            } else {
                // Backwards compatibility with older headerless pure-Zstd .cmt archives
                reader.seek(SeekFrom::Start(0))?;
                None
            };

            let is_legacy = embedded_name.is_none();
            let final_name = if let Some(req) = requested_name {
                sanitize_filename(&req)
            } else if let Some(orig) = embedded_name {
                orig
            } else {
                legacy_output_name(&uploaded_for_task)
            };

            let dst = File::create(&out_for_task)?;
            let mut writer = BufWriter::new(dst);
            zstd::stream::copy_decode(reader, &mut writer)?;
            writer.flush()?;

            let output_size = std::fs::metadata(&out_for_task)?.len();
            Ok((final_name, is_legacy, output_size))
        })
        .await;

    let _ = std::fs::remove_file(&temp_input_path);

    let (download_name, legacy_format, output_size) = match decode_result {
        Ok(Ok(res)) => res,
        Ok(Err(e)) => {
            let _ = std::fs::remove_file(&out_path);
            return json_error(
                StatusCode::BAD_REQUEST,
                "error_decompress",
                format!("Decompression failed (is this a valid .cmt file?): {}", e),
            );
        }
        Err(e) => {
            let _ = std::fs::remove_file(&out_path);
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "error_task_join",
                format!("Decompression worker failed: {}", e),
            );
        }
    };

    if let Ok(mut jobs) = state.jobs.lock() {
        jobs.insert(
            job_id.clone(),
            JobEntry {
                path: out_path,
                download_name: download_name.clone(),
                created_at: Instant::now(),
            },
        );
    }

    let message = if legacy_format {
        "Decompression complete (legacy .cmt without embedded filename)."
    } else {
        "Decompression complete."
    };

    (
        StatusCode::OK,
        Json(JobResponse {
            status: "success".to_string(),
            download_url: format!("/api/download?id={}", job_id),
            job_id,
            filename: uploaded_name,
            download_name,
            input_size: compressed_size,
            output_size,
            ratio: 0.0,
            legacy_format,
            message: message.to_string(),
        }),
    )
}

async fn handle_download(
    State(state): State<AppState>,
    Query(query): Query<DownloadQuery>,
) -> Response {
    cleanup_expired_jobs(&state);

    let entry = {
        let jobs = match state.jobs.lock() {
            Ok(map) => map,
            Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "Server error").into_response(),
        };
        jobs.get(&query.id).map(|e| (e.path.clone(), e.download_name.clone()))
    };

    let (path, download_name) = match entry {
        Some(pair) => pair,
        None => {
            return (StatusCode::NOT_FOUND, "Download expired or not found.").into_response();
        }
    };

    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => {
            return (StatusCode::NOT_FOUND, "File no longer available.").into_response();
        }
    };

    let file_len = file.metadata().await.ok().map(|m| m.len());
    let stream = ReaderStream::new(file);
    let body = Body::from_stream(stream);

    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Some(len) = file_len {
        if let Ok(val) = HeaderValue::from_str(&len.to_string()) {
            headers.insert(header::CONTENT_LENGTH, val);
        }
    }
    if let Ok(val) = HeaderValue::from_str(&content_disposition(&download_name)) {
        headers.insert(header::CONTENT_DISPOSITION, val);
    }

    (StatusCode::OK, headers, body).into_response()
}