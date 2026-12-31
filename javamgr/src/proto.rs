//! 与 Winc 主进程的通信协议：Content-Length 分帧的 JSON-RPC 消息。
//!
//! 读取用 [`read_frame`]（在读线程中调用），发送用 [`Sender`]（在主循环中调用）。
//! 帧格式与 LSP 相同：`Content-Length: N\r\n\r\n` 后跟 N 字节的 JSON 正文。

use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde_json::{Value, json};

/// 单条消息正文的上限，与 Winc 的 `MAX_BODY`（4 MiB）一致。
pub const MAX_BODY: usize = 4 << 20;

/// 从流中读取一帧：若干行头、一个空行、然后 `Content-Length` 字节的正文。
/// 流已关闭（对端退出）时返回 `Ok(None)`。
pub fn read_frame(reader: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut length: Option<usize> = None;
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            return Ok(None);
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some(value) = strip_header(line) {
            let parsed: usize = value
                .trim()
                .parse()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad Content-Length"))?;
            if parsed > MAX_BODY {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "frame exceeds limit",
                ));
            }
            length = Some(parsed);
        }
    }
    let length = length
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length"))?;
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    Ok(Some(body))
}

/// 返回头 `line` 中 Content-Length 的值，不是该头时为 `None`。头名不区分大小写。
fn strip_header(line: &str) -> Option<&str> {
    let (name, value) = line.split_once(':')?;
    name.eq_ignore_ascii_case("content-length")
        .then_some(value)
}

/// 向 Winc 发送消息的通道。多线程共享时锁内写，整帧原子写出。
pub struct Sender {
    inner: Mutex<Box<dyn Write + Send>>,
}

impl Sender {
    /// 包装一个写出流。
    pub fn new(writer: impl Write + Send + 'static) -> Self {
        Self {
            inner: Mutex::new(Box::new(writer)),
        }
    }

    /// 写出一条消息正文（加锁，整帧一次写出）。
    pub fn send_raw(&self, body: &[u8]) -> io::Result<()> {
        let mut writer = self.inner.lock().expect("sender mutex poisoned");
        write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
        writer.write_all(body)?;
        writer.flush()
    }

    /// 写出一行正文（MCP stdio 规约：行分隔）。
    pub fn send_line(&self, body: &[u8]) -> io::Result<()> {
        let mut writer = self.inner.lock().expect("sender mutex poisoned");
        writer.write_all(body)?;
        writer.write_all(b"\n")?;
        writer.flush()
    }

    /// 发送一条通知（无 id，不等应答）。
    pub fn notify(&self, method: &str, params: &Value) -> io::Result<()> {
        self.send_raw(
            json!({ "jsonrpc": "2.0", "method": method, "params": params })
                .to_string()
                .as_bytes(),
        )
    }

    /// 发送一个请求，返回请求标识（应答时原样带回）。
    pub fn request(&self, next_id: &AtomicU64, method: &str, params: &Value) -> io::Result<u64> {
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        self.send_raw(
            json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
                .to_string()
                .as_bytes(),
        )?;
        Ok(id)
    }

    /// 应答 Winc 的请求 `id`，结果为 `result`。
    #[allow(dead_code)]
    pub fn reply(&self, id: &Value, result: &Value) -> io::Result<()> {
        self.send_raw(
            json!({ "jsonrpc": "2.0", "id": id, "result": result })
                .to_string()
                .as_bytes(),
        )
    }

    /// 应答 Winc 的请求 `id` 失败，错误码 `code`，说明 `message`。
    pub fn reply_error(&self, id: &Value, code: i32, message: &str) -> io::Result<()> {
        self.send_raw(
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": code, "message": message }
            })
            .to_string()
            .as_bytes(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// 分帧读取：一条完整帧原样返回。
    #[test]
    fn reads_one_frame() {
        let body = br#"{"jsonrpc":"2.0","method":"hi"}"#;
        let mut framed = Vec::new();
        write!(framed, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
        framed.extend_from_slice(body);
        let mut reader = Cursor::new(framed);
        let frame = read_frame(&mut reader).unwrap().unwrap();
        assert_eq!(frame, body.to_vec());
        // 流已尽
        assert!(read_frame(&mut reader).unwrap().is_none());
    }

    /// 头名大小写不敏感，换行可以是 `\n`。
    #[test]
    fn reads_lenient_framing() {
        let body = br#"[1,2,3]"#;
        let framed = format!("content-length: {}\n\n", body.len());
        let mut data = framed.into_bytes();
        data.extend_from_slice(body);
        let mut reader = Cursor::new(data);
        assert_eq!(read_frame(&mut reader).unwrap().unwrap(), body.to_vec());
    }

    /// 缺 Content-Length 时报错，而不是挂起。
    #[test]
    fn rejects_missing_length() {
        let mut reader = Cursor::new(b"X-Length: 3\r\n\r\nabc".to_vec());
        assert!(read_frame(&mut reader).is_err());
    }

    /// 超过单帧上限的长度被拒绝。
    #[test]
    fn rejects_oversized_length() {
        let framed = format!("Content-Length: {}\r\n\r\n", (MAX_BODY + 1) as u64);
        let mut reader = Cursor::new(framed.into_bytes());
        assert!(read_frame(&mut reader).is_err());
    }

    /// 写入共享缓冲的测试用 Writer。
    struct SharedBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().expect("shared buf").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Sender 写出的帧可以被 read_frame 读回。
    #[test]
    fn roundtrip_through_sender() {
        let shared = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sender = Sender::new(SharedBuf(shared.clone()));
        sender
            .notify("winc/notify", &json!({ "message": "hello" }))
            .unwrap();
        let id = sender.request(
            &AtomicU64::new(1),
            "winc/chooseFile",
            &json!({ "title": "选 jar" }),
        ).unwrap();
        let frames = {
            let mut guard = shared.lock().expect("shared buf");
            std::mem::take(&mut *guard)
        };
        let mut reader = Cursor::new(frames);
        let first = read_frame(&mut reader).unwrap().unwrap();
        let value: Value = serde_json::from_slice(&first).unwrap();
        assert_eq!(value["method"], "winc/notify");
        assert_eq!(value["params"]["message"], "hello");
        let second = read_frame(&mut reader).unwrap().unwrap();
        let value: Value = serde_json::from_slice(&second).unwrap();
        assert_eq!(value["method"], "winc/chooseFile");
        assert_eq!(value["id"], id);
        assert!(read_frame(&mut reader).unwrap().is_none());
    }
}
