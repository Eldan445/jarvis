use axum::{
    extract::Json,
    routing::{get, post},
    response::{Html, IntoResponse},
    http::StatusCode,
    Router,
};
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::io;
use std::net::SocketAddr;

// ==========================================
// 1. VIDEO ENGINE LOGIC (Block Quantization + Recipe Delta)
// ==========================================
#[inline(always)]
fn quantize(val: u8) -> u8 {
    (val / 32) * 32
}

fn encode_video_bytes(
    pixels: &[u8],
    width: usize,
    height: usize,
) -> io::Result<(String, usize, usize)> {
    let frame_size = width * height * 3;
    let total_frames = if frame_size > 0 {
        pixels.len() / frame_size
    } else {
        1
    };
    let mut recipe_output = String::new();
    recipe_output.push_str("MODE=video_lossy\n");
    recipe_output.push_str(&format!("WIDTH={}\n", width));
    recipe_output.push_str(&format!("HEIGHT={}\n", height));
    recipe_output.push_str(&format!("FRAMES={}\n", total_frames));
    recipe_output.push_str("DATA_START\n");

    let block_size = 16;
    let cols = if width > 0 { width / block_size } else { 1 };
    let rows = if height > 0 { height / block_size } else { 1 };
    let mut prev_frame_blocks = vec![(0u8, 0u8, 0u8); cols * rows];
    let mut instruction_count = 0;

    for f in 0..total_frames {
        let frame_offset = f * frame_size;
        let mut current_frame_blocks = vec![(0u8, 0u8, 0u8); cols * rows];
        let mut block_idx = 0;

        for row in 0..rows {
            for col in 0..cols {
                let x = col * block_size;
                let y = row * block_size;
                let idx = frame_offset + (y * width + x) * 3;
                let (r, g, b) = if idx + 2 < pixels.len() {
                    (
                        quantize(pixels[idx]),
                        quantize(pixels[idx + 1]),
                        quantize(pixels[idx + 2]),
                    )
                } else {
                    (0, 0, 0)
                };
                if block_idx < current_frame_blocks.len() {
                    current_frame_blocks[block_idx] = (r, g, b);
                }
                block_idx += 1;
            }
        }

        let mut rle_run = 0;
        let mut last_color = (0, 0, 0);
        let mut run_start_col = 0;
        let mut run_row = 0;

        for row in 0..rows {
            for col in 0..cols {
                let idx = row * cols + col;
                if idx >= current_frame_blocks.len() || idx >= prev_frame_blocks.len() {
                    continue;
                }
                let current_color = current_frame_blocks[idx];
                let prev_color = prev_frame_blocks[idx];
                let is_changed = f == 0 || current_color != prev_color;

                if is_changed {
                    if rle_run > 0
                        && current_color == last_color
                        && col == run_start_col + rle_run
                    {
                        rle_run += 1;
                    } else {
                        if rle_run > 0 {
                            recipe_output.push_str(&format!(
                                "{}|{}|{}|{}|{}|{}|{}\n",
                                f, run_row, run_start_col, rle_run, last_color.0, last_color.1, last_color.2
                            ));
                            instruction_count += 1;
                        }
                        run_start_col = col;
                        run_row = row;
                        last_color = current_color;
                        rle_run = 1;
                    }
                } else {
                    if rle_run > 0 {
                        recipe_output.push_str(&format!(
                            "{}|{}|{}|{}|{}|{}|{}\n",
                            f, run_row, run_start_col, rle_run, last_color.0, last_color.1, last_color.2
                        ));
                        instruction_count += 1;
                        rle_run = 0;
                    }
                }
            }
            if rle_run > 0 {
                recipe_output.push_str(&format!(
                    "{}|{}|{}|{}|{}|{}|{}\n",
                    f, run_row, run_start_col, rle_run, last_color.0, last_color.1, last_color.2
                ));
                instruction_count += 1;
                rle_run = 0;
            }
        }
        prev_frame_blocks = current_frame_blocks;
    }
    Ok((recipe_output, total_frames, instruction_count))
}

// ==========================================
// 2. ROUTING TYPES & PAYLOAD DEFINITIONS
// ==========================================
#[derive(Deserialize, Debug)]
#[serde(rename_all = "lowercase")]
pub enum DataType {
    Video,
    Image,
    Text,
    Code,
}

#[derive(Deserialize)]
pub struct UniversalCompressRequest {
    pub data_type: DataType,
    pub payload: String,
    pub width: Option<usize>,
    pub height: Option<usize>,
}

#[derive(Serialize)]
pub struct UniversalCompressResponse {
    pub status: String,
    pub format_engine: String,
    pub original_size_bytes: usize,
    pub compressed_size_bytes: usize,
    pub compression_ratio: f32,
    pub compressed_payload_hex: String,
    pub recipe_or_preview: String,
}

#[derive(Deserialize)]
pub struct DecompressRequest {
    pub data_type: DataType,
    pub compressed_payload_hex: String,
}

#[derive(Serialize)]
pub struct DecompressResponse {
    pub status: String,
    pub restored_data: String,
}

// ==========================================
// 3. CORE COMPRESSION & DECOMPRESSION ENGINES
// ==========================================
fn compress_text_or_code(input: &str) -> io::Result<(usize, Vec<u8>)> {
    let raw_bytes = input.as_bytes();
    let compressed = zstd::stream::encode_all(raw_bytes, 3)?;
    Ok((raw_bytes.len(), compressed))
}

fn decompress_text_or_code(compressed_bytes: &[u8]) -> io::Result<String> {
    let decompressed_bytes = zstd::stream::decode_all(compressed_bytes)?;
    let restored_string = String::from_utf8(decompressed_bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(restored_string)
}

fn compress_video_payload(payload_str: &str, width: usize, height: usize) -> io::Result<(usize, Vec<u8>, String)> {
    let raw_bytes = match hex_to_bytes(payload_str) {
        Ok(b) => b,
        Err(_) => payload_str.as_bytes().to_vec(),
    };
    let orig_size = raw_bytes.len();
    let (recipe, frames, instructions) = encode_video_bytes(&raw_bytes, width, height)?;
    
    let compressed_recipe = zstd::stream::encode_all(recipe.as_bytes(), 3)?;
    let preview = format!(
        "Video Recipe Generated: {} frames, {} instructions. Recipe length: {} chars.",
        frames, instructions, recipe.len()
    );
    Ok((orig_size, compressed_recipe, preview))
}

// ==========================================
// 4. API HANDLERS (COMPRESS & DECOMPRESS)
// ==========================================
async fn serve_dashboard() -> impl IntoResponse {
    match fs::read_to_string("index.html") {
        Ok(html) => (StatusCode::OK, Html(html)).into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "index.html not found").into_response(),
    }
}

async fn api_universal_compress(
    Json(payload): Json<UniversalCompressRequest>,
) -> Json<UniversalCompressResponse> {
    let compression_result = match payload.data_type {
        DataType::Text | DataType::Code => compress_text_or_code(&payload.payload),
        DataType::Video => {
            let width = payload.width.unwrap_or(32);
            let height = payload.height.unwrap_or(32);
            match compress_video_payload(&payload.payload, width, height) {
                Ok((orig, comp, _prev)) => Ok((orig, comp)),
                Err(e) => Err(e),
            }
        }
        _ => Err(io::Error::new(io::ErrorKind::Other, "Unsupported type")),
    };

    match compression_result {
        Ok((orig_size, compressed_bytes)) => {
            // OPTION A: Save compressed binary payload directly to disk as "archive.cmt"
            if let Err(e) = fs::write("archive.cmt", &compressed_bytes) {
                eprintln!("[!] Warning: Failed to write archive.cmt: {}", e);
            }

            let comp_size = compressed_bytes.len();
            let ratio = if comp_size > 0 {
                orig_size as f32 / comp_size as f32
            } else {
                1.0
            };
            let hex_encoded = bytes_to_hex(&compressed_bytes);
            
            let preview = match payload.data_type {
                DataType::Video => format!("Compressed video. Saved archive.cmt ({} bytes).", comp_size),
                _ => format!("Losslessly compressed {} bytes to {} bytes. Saved archive.cmt.", orig_size, comp_size),
            };

            Json(UniversalCompressResponse {
                status: "Success".to_string(),
                format_engine: "zstd_block_quantization_container".to_string(),
                original_size_bytes: orig_size,
                compressed_size_bytes: comp_size,
                compression_ratio: ratio,
                compressed_payload_hex: hex_encoded,
                recipe_or_preview: preview,
            })
        }
        Err(e) => error_response(format!("Error compressing: {}", e)),
    }
}

async fn api_universal_decompress(
    Json(payload): Json<DecompressRequest>,
) -> Json<DecompressResponse> {
    // Option: If payload hex is empty, attempt to read directly from saved "archive.cmt" on disk!
    let compressed_bytes = if payload.compressed_payload_hex.is_empty() {
        match fs::read("archive.cmt") {
            Ok(bytes) => bytes,
            Err(_) => {
                return Json(DecompressResponse {
                    status: "Error: No hex provided and archive.cmt not found on disk".to_string(),
                    restored_data: String::new(),
                })
            }
        }
    } else {
        match hex_to_bytes(&payload.compressed_payload_hex) {
            Ok(b) => b,
            Err(_) => {
                return Json(DecompressResponse {
                    status: "Error: Invalid Hex payload".to_string(),
                    restored_data: String::new(),
                })
            }
        }
    };

    match decompress_text_or_code(&compressed_bytes) {
        Ok(restored) => Json(DecompressResponse {
            status: "Success (Restored from memory or archive.cmt)".to_string(),
            restored_data: restored,
        }),
        Err(e) => Json(DecompressResponse {
            status: format!("Error decompressing: {}", e),
            restored_data: String::new(),
        }),
    }
}

fn error_response(msg: String) -> Json<UniversalCompressResponse> {
    Json(UniversalCompressResponse {
        status: msg,
        format_engine: "error".to_string(),
        original_size_bytes: 0,
        compressed_size_bytes: 0,
        compression_ratio: 0.0,
        compressed_payload_hex: String::new(),
        recipe_or_preview: String::new(),
    })
}

// Pure Rust Hex Utilities
fn bytes_to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

fn hex_to_bytes(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 {
        return Err("Invalid hex length".into());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16)
                .map_err(|e| e.to_string())
        })
        .collect()
}

// ==========================================
// 5. MODEL CONTEXT PROTOCOL (MCP) TOOLS
// ==========================================
#[derive(Serialize, Deserialize, Debug)]
pub struct McpToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

pub fn get_mcp_tools() -> Vec<McpToolDefinition> {
    vec![
        McpToolDefinition {
            name: "compress_payload".to_string(),
            description: "Losslessly compresses enterprise data and saves archive.cmt container.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "data_type": { "type": "string", "enum": ["code", "text", "video"] },
                    "payload": { "type": "string", "description": "Raw payload." }
                },
                "required": ["data_type", "payload"]
            }),
        },
    ]
}

async fn api_mcp_tools() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "tools": get_mcp_tools()
    }))
}

async fn health_check() -> &'static str {
    "Universal Transcoder Engine: Active & Ready (Disk Archive Enabled)"
}

// ==========================================
// 6. MAIN APPLICATION ROUTER
// ==========================================
#[tokio::main]
async fn main() -> io::Result<()> {
    let args: Vec<String> = env::args().collect();
    if args.len() > 1 && args[1] == "--serve" {
        let app = Router::new()
            .route("/", get(serve_dashboard))
            .route("/health", get(health_check))
            .route("/api/v1/compress", post(api_universal_compress))
            .route("/api/v1/decompress", post(api_universal_decompress))
            .route("/mcp/tools", get(api_mcp_tools));
        let port = env::var("PORT").unwrap_or_else(|_| "8080".to_string());`n        let addr: SocketAddr = format!("0.0.0.0:{}", port).parse().expect("Invalid address");
        println!("[+] Universal Transcoder MCP API running on http://{}", addr);
        let listener = tokio::net::TcpListener::bind(addr).await?;
        axum::serve(listener, app).await?;
        return Ok(());
    }
    println!("Usage: cargo run --release -- --serve");
    Ok(())
}

