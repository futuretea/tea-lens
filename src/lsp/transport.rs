use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::error::AppError;

/// Safety cap for a single LSP JSON-RPC payload (32 MiB).
pub const MAX_LSP_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_HEADER_LINES: usize = 32;
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;

/// Read one `Content-Length` framed JSON-RPC message from an LSP stream.
/// Returns `Ok(None)` cleanly on EOF before any header line.
pub async fn read_lsp_message<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<Value>, AppError> {
    let Some(len) = read_content_length_header(reader).await? else {
        return Ok(None);
    };
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await.map_err(|e| {
        AppError::daemon(
            "lsp_read",
            format!("Failed reading LSP body: {e}"),
            true,
            None,
        )
    })?;

    let value: Value = serde_json::from_slice(&buf).map_err(|e| {
        AppError::daemon(
            "lsp_json",
            format!("Invalid JSON from LSP server: {e}"),
            false,
            None,
        )
    })?;
    Ok(Some(value))
}

async fn read_content_length_header<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<usize>, AppError> {
    let mut content_length: Option<usize> = None;
    let mut header_count = 0usize;

    loop {
        let mut line = String::new();
        let n = reader
            .take((MAX_HEADER_LINE_BYTES + 1) as u64)
            .read_line(&mut line)
            .await
            .map_err(|e| {
                AppError::daemon(
                    "lsp_read",
                    format!("Failed reading LSP header: {e}"),
                    true,
                    None,
                )
            })?;
        if line.len() > MAX_HEADER_LINE_BYTES {
            return Err(AppError::daemon(
                "lsp_protocol",
                format!("LSP header line exceeded {MAX_HEADER_LINE_BYTES} byte cap."),
                false,
                None,
            ));
        }
        if n == 0 {
            if header_count == 0 {
                return Ok(None);
            }
            return Err(AppError::daemon(
                "lsp_eof",
                "LSP server closed stdout mid-header.",
                true,
                None,
            ));
        }

        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if content_length.is_some() {
                return Ok(content_length);
            }
            continue;
        }

        header_count += 1;
        if header_count > MAX_HEADER_LINES {
            return Err(AppError::daemon(
                "lsp_protocol",
                "Too many LSP header lines without blank terminator.",
                false,
                None,
            ));
        }
        if let Some(len) = parse_content_length_line(trimmed)? {
            content_length = Some(len);
        }
    }
}

fn parse_content_length_line(trimmed: &str) -> Result<Option<usize>, AppError> {
    let Some((name, val)) = trimmed.split_once(':') else {
        return Ok(None);
    };
    if !name.trim().eq_ignore_ascii_case("Content-Length") {
        return Ok(None);
    }
    let len = val.trim().parse::<usize>().map_err(|_| {
        AppError::daemon(
            "lsp_protocol",
            format!("Invalid LSP Content-Length header `{}`", val.trim()),
            false,
            None,
        )
    })?;
    if len > MAX_LSP_MESSAGE_BYTES {
        return Err(AppError::daemon(
            "lsp_oversized",
            format!("LSP payload length {len} exceeds {MAX_LSP_MESSAGE_BYTES} byte cap."),
            false,
            None,
        ));
    }
    Ok(Some(len))
}

/// Write one `Content-Length` framed JSON-RPC message to an LSP stream.
pub async fn write_lsp_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &Value,
) -> Result<(), AppError> {
    let body = serde_json::to_vec(payload)
        .map_err(|e| AppError::backend(format!("Failed to serialize LSP message: {e}"), None))?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer.write_all(header.as_bytes()).await.map_err(|e| {
        AppError::daemon(
            "lsp_write",
            format!("Failed writing LSP header: {e}"),
            true,
            None,
        )
    })?;
    writer.write_all(&body).await.map_err(|e| {
        AppError::daemon(
            "lsp_write",
            format!("Failed writing LSP body: {e}"),
            true,
            None,
        )
    })?;
    writer.flush().await.map_err(|e| {
        AppError::daemon(
            "lsp_flush",
            format!("Failed flushing LSP stream: {e}"),
            true,
            None,
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn roundtrips_lsp_content_length_frame() {
        let mut wire = Vec::new();
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"});
        write_lsp_message(&mut wire, &msg).await.unwrap();

        let mut reader = BufReader::new(wire.as_slice());
        let decoded = read_lsp_message(&mut reader).await.unwrap().unwrap();
        assert_eq!(decoded, msg);
        assert!(read_lsp_message(&mut reader).await.unwrap().is_none());
    }
}
