//! LSP base-protocol framing: `Content-Length` headers, a blank line, then
//! the JSON body.

use std::io;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Largest accepted message body. Far above any legitimate request (SQL
/// text, page requests), low enough that a corrupt header cannot exhaust
/// memory.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

/// Reads one framed message. Returns `Ok(None)` on a clean EOF between
/// messages.
pub async fn read_message<R>(reader: &mut R) -> io::Result<Option<Vec<u8>>>
where
    R: AsyncBufRead + Unpin,
{
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader.read_line(&mut line).await?;
        if read == 0 {
            return if content_length.is_none() {
                Ok(None)
            } else {
                Err(invalid("stream ended inside a message header"))
            };
        }
        let header = line.trim_end_matches(['\r', '\n']);
        if header.is_empty() {
            if content_length.is_none() {
                // Tolerate stray blank lines between messages.
                continue;
            }
            break;
        }
        let Some((name, value)) = header.split_once(':') else {
            return Err(invalid("malformed header line"));
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            let length: usize = value
                .trim()
                .parse()
                .map_err(|_| invalid("Content-Length is not a number"))?;
            if length > MAX_MESSAGE_BYTES {
                return Err(invalid("message exceeds the size limit"));
            }
            content_length = Some(length);
        }
        // Other headers (Content-Type) are ignored, as LSP allows.
    }

    let length = content_length.ok_or_else(|| invalid("missing Content-Length"))?;
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await?;
    Ok(Some(body))
}

/// Writes one framed message and flushes it.
pub async fn write_message<W>(writer: &mut W, body: &[u8]) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use tokio::io::BufReader;

    use super::*;

    async fn read_all(input: &[u8]) -> io::Result<Vec<Vec<u8>>> {
        let mut reader = BufReader::new(input);
        let mut out = Vec::new();
        while let Some(message) = read_message(&mut reader).await? {
            out.push(message);
        }
        Ok(out)
    }

    #[tokio::test]
    async fn round_trips_messages() {
        let mut buf = Vec::new();
        write_message(&mut buf, b"{\"a\":1}").await.unwrap();
        write_message(&mut buf, "{\"é\":2}".as_bytes())
            .await
            .unwrap();
        let messages = read_all(&buf).await.unwrap();
        assert_eq!(
            messages,
            [b"{\"a\":1}".to_vec(), "{\"é\":2}".as_bytes().to_vec()]
        );
    }

    #[tokio::test]
    async fn accepts_extra_headers_and_any_case() {
        let input = b"content-length: 2\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n{}";
        assert_eq!(read_all(input).await.unwrap(), [b"{}".to_vec()]);
    }

    #[tokio::test]
    async fn rejects_malformed_frames() {
        assert!(read_all(b"Content-Length: x\r\n\r\n").await.is_err());
        assert!(read_all(b"Nope\r\n\r\n").await.is_err());
        assert!(read_all(b"Content-Length: 10\r\n\r\n{}").await.is_err());
        let huge = format!("Content-Length: {}\r\n\r\n", MAX_MESSAGE_BYTES + 1);
        assert!(read_all(huge.as_bytes()).await.is_err());
    }
}
