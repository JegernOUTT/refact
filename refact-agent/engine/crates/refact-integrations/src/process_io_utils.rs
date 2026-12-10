use std::path::Path;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::Mutex as AMutex;

pub use refact_core::net_utils::is_someone_listening_on_that_tcp_port;
pub async fn read_file_with_cursor(
    file_path: &Path,
    cursor: Arc<AMutex<u64>>,
) -> Result<(String, usize), String> {
    let file = tokio::fs::OpenOptions::new()
        .read(true)
        .open(file_path)
        .await
        .map_err(|e| format!("Failed to read file: {}", e))?;
    let mut cursor_locked = cursor.lock().await;
    let mut file = tokio::io::BufReader::new(file);
    file.seek(tokio::io::SeekFrom::Start(*cursor_locked))
        .await
        .map_err(|e| format!("Failed to seek: {}", e))?;
    let mut buffer = String::new();
    let bytes_read = file
        .read_to_string(&mut buffer)
        .await
        .map_err(|e| format!("Failed to read to buffer: {}", e))?;
    if bytes_read > 0 {
        *cursor_locked += bytes_read as u64;
    }
    Ok((buffer, bytes_read))
}

pub trait AnsiStrippable {
    fn to_string_lossy_and_strip_ansi(&self) -> String;
}

impl AnsiStrippable for [u8] {
    fn to_string_lossy_and_strip_ansi(&self) -> String {
        String::from_utf8_lossy(&strip_ansi_escapes::strip(self)).to_string()
    }
}
