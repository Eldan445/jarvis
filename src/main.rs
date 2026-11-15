use axum::{
    extract::{DefaultBodyLimit, Multipart},
    response::Html,
    routing::{get, post},
    Json, Router,
};
use serde::Serialize;
use std::fs::File;
use std::io::Write;
use std::net::SocketAddr;
use tower_http::cors::CorsLayer;

#[derive(Serialize)]
struct CompressResponse {
    status: String,
    filename: String,
    original_size: usize,
    compressed_size: usize,
    ratio: f32,
}

#[tokio::main]
async fn main() {
    let port = std::env::var("PORT")
        .unwrap_or_else(|_| "8080".to_string())
        .parse::<u16>()
        .unwrap_or(8080);
    let addr = SocketAddr::from(([0, 0, 0, 0], port));

    let app = Router::new()
        .route("/", get(serve_dashboard))
        .route("/api/health", get(|| async { "Compact Transcoder Engine Online" }))
        .route("/api/compress", post(handle_streaming_compression))
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024 * 1024)) // Allow up to 64GB payloads
        .layer(CorsLayer::permissive());

    println!("Starting Compact Studio (Streaming Engine) on http://{}", addr);
    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

async fn serve_dashboard() -> Html<&'static str> {
    Html(include_str!("../index.html"))
}

async fn handle_streaming_compression(mut multipart: Multipart) -> Json<CompressResponse> {
    let mut file_name = "archive.cmt".to_string();
    let mut original_size: usize = 0;

    let output_file = match File::create("archive.cmt") {
        Ok(f) => f,
        Err(_) => {
            return Json(CompressResponse {
                status: "error_file_create".to_string(),
                filename: file_name,
                original_size: 0,
                compressed_size: 0,
                ratio: 0.0,
            })
        }
    };

    let mut zstd_encoder = match zstd::stream::Encoder::new(output_file, 3) {
        Ok(enc) => enc,
        Err(_) => {
            return Json(CompressResponse {
                status: "error_encoder_init".to_string(),
                filename: file_name,
                original_size: 0,
                compressed_size: 0,
                ratio: 0.0,
            })
        }
    };

    while let Ok(Some(field)) = multipart.next_field().await {
        if let Some(name) = field.file_name() {
            if !name.is_empty() {
                file_name = name.to_string();
            }
        }

        let mut field_stream = field;
        // Fixed type match using Ok(Some(chunk))
        while let Ok(Some(chunk)) = field_stream.chunk().await {
            original_size += chunk.len();
            if zstd_encoder.write_all(&chunk).is_err() {
                break;
            }
        }
    }

    if zstd_encoder.finish().is_err() {
        return Json(CompressResponse {
            status: "error_compression_finish".to_string(),
            filename: file_name,
            original_size,
            compressed_size: 0,
            ratio: 0.0,
        });
    }

    let compressed_size = std::fs::metadata("archive.cmt")
        .map(|m| m.len() as usize)
        .unwrap_or(0);

    let ratio = if original_size > 0 {
        1.0 - (compressed_size as f32 / original_size as f32)
    } else {
        0.0
    };

    Json(CompressResponse {
        status: "success".to_string(),
        filename: file_name,
        original_size,
        compressed_size,
        ratio,
    })
}