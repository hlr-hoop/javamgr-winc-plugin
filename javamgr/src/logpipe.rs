//! 子进程 stdout/stderr 拦截管线（参考 openidea `crates/ide-run/src/process.rs` 的管线设计）：
//!
//! - 字节级读取（16 KiB/次），不按行 `read_until`——超长行不会把内存顶爆；
//! - 有界队列背压：两路读取线程共用一个 `sync_channel(64)`，最多 1 MiB 在途；子进程打得比
//!   消费快时阻塞在管线上（与在终端里被管道挡住一致），而不是在内存里越堆越多；
//! - 单泵线程按到达顺序拼行（stdout/stderr 共用一个入口，跨流顺序更接近真实时序），
//!   逐行 UTF-8 / GBK 解码（`logbuf::decode_line`，半个汉字跨块也能拼完整再解码）；
//! - 单行 64 KiB 上限：超出部分截断到行尾并标记，避免一条超大 JSON 日志拖垮内存；
//! - 退出排空：进程退出后泵线程最多再等 [`DRAIN`] 把管道里残留的输出送完，再发 `Exited`。

use std::io::Read;
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::time::Duration;

use crate::Event;
use crate::logbuf;

/// 单次 read 的缓冲区大小。
pub const READ_BUF: usize = 16 * 1024;
/// 读取线程最多可排队的分块数（在途内存上界约 1 MiB）。
pub const QUEUE_CHUNKS: usize = 64;
/// 单行字节上限；超出的部分丢弃并加截断标记（解码后约 64K 字符以内）。
pub const LINE_MAX: usize = 64 * 1024;
/// 进程退出后等待管道排空的最长时间。
pub const DRAIN: Duration = Duration::from_millis(500);
/// 单行被截断时追加的标记。
pub const TRUNCATED_MARK: &str = " …[单行超 64KB 已截断]";

/// 输出流来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    /// 标准输出。
    Stdout,
    /// 标准错误。
    Stderr,
}

enum Msg {
    Data(Stream, Vec<u8>),
}

/// 一条正在拼接的行：跨块的字节先攒在这里，遇到换行再解码成一行。
struct LineBuf {
    stream: Stream,
    bytes: Vec<u8>,
    /// 当前行已超上限：丢弃到行尾，并在输出时加截断标记。
    discarding: bool,
}

impl LineBuf {
    fn new(stream: Stream) -> Self {
        Self {
            stream,
            bytes: Vec::new(),
            discarding: false,
        }
    }

    /// 收到一块字节：按换行切分，完整行立即解码头送，残段留在缓冲里等下一块。
    fn feed(&mut self, chunk: &[u8], pid: u32, events: &Sender<Event>, alive: &mut bool) {
        let mut rest = chunk;
        while !rest.is_empty() && *alive {
            match rest.iter().position(|&b| b == b'\n') {
                Some(pos) => {
                    self.push(&rest[..pos]);
                    self.emit_line(pid, events, alive);
                    rest = &rest[pos + 1..];
                }
                None => {
                    self.push(rest);
                    break;
                }
            }
        }
    }

    /// 把一段（不含换行的）字节并进当前行；超过 [`LINE_MAX`] 的部分丢弃并进入丢弃态。
    fn push(&mut self, part: &[u8]) {
        if part.is_empty() || self.discarding {
            return;
        }
        let room = LINE_MAX.saturating_sub(self.bytes.len());
        if part.len() > room {
            self.bytes.extend_from_slice(&part[..room]);
            self.discarding = true;
        } else {
            self.bytes.extend_from_slice(part);
        }
    }

    /// 一行结束（换行或 EOF）：解码头送一行事件。
    fn emit_line(&mut self, pid: u32, events: &Sender<Event>, alive: &mut bool) {
        let mut bytes = std::mem::take(&mut self.bytes);
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
        let mut line = logbuf::decode_line(&bytes);
        if self.discarding {
            line.push_str(TRUNCATED_MARK);
            self.discarding = false;
        }
        let line = line.trim_end_matches(['\r', '\n']).to_owned();
        if line.is_empty() {
            return;
        }
        if events
            .send(Event::Output {
                pid,
                line,
                stream: self.stream,
            })
            .is_err()
        {
            *alive = false;
        }
    }

    /// EOF 时把没有以换行结尾的最后一段也吐出来。
    fn flush(&mut self, pid: u32, events: &Sender<Event>) {
        if !self.bytes.is_empty() || self.discarding {
            let mut alive = true;
            self.emit_line(pid, events, &mut alive);
        }
    }
}

/// 接管两路输出流，返回「排空完成」信号：`recv` 到 `()` 表示两路都已读到 EOF 且最后一段
/// 已投递完毕。调用方在进程退出后应 `recv_timeout(DRAIN)` 再发 `Exited`。
pub fn attach(
    stdout: Box<dyn Read + Send>,
    stderr: Box<dyn Read + Send>,
    pid: u32,
    events: Sender<Event>,
) -> Receiver<()> {
    let (chunk_tx, chunk_rx) = sync_channel::<Msg>(QUEUE_CHUNKS);
    for (stream, pipe) in [(Stream::Stdout, stdout), (Stream::Stderr, stderr)] {
        let tx: SyncSender<Msg> = chunk_tx.clone();
        std::thread::spawn(move || {
            let mut pipe = pipe;
            let mut buf = vec![0u8; READ_BUF];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        // 队列满时阻塞在 send 上：背压传导到子进程的管道，内存不涨。
                        if tx.send(Msg::Data(stream, buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
    }
    drop(chunk_tx);

    let (done_tx, done_rx) = channel::<()>();
    std::thread::spawn(move || {
        let mut out = LineBuf::new(Stream::Stdout);
        let mut err = LineBuf::new(Stream::Stderr);
        let mut alive = true;
        while let Ok(Msg::Data(stream, bytes)) = chunk_rx.recv() {
            let target = if stream == Stream::Stdout {
                &mut out
            } else {
                &mut err
            };
            target.feed(&bytes, pid, &events, &mut alive);
            if !alive {
                break;
            }
        }
        out.flush(pid, &events);
        err.flush(pid, &events);
        let _ = done_tx.send(());
    });
    done_rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Receiver;

    /// 收集管线抛出的所有（行, 流）事件。
    fn collect(stdout: &[u8], stderr: &[u8]) -> Vec<(String, Stream)> {
        let (tx, rx) = channel::<Event>();
        let done = attach(
            Box::new(std::io::Cursor::new(stdout.to_vec())),
            Box::new(std::io::Cursor::new(stderr.to_vec())),
            7,
            tx,
        );
        done.recv_timeout(Duration::from_secs(5))
            .expect("pipe drained");
        let mut lines = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let Event::Output { line, stream, .. } = event {
                lines.push((line, stream));
            }
        }
        lines
    }

    #[test]
    fn splits_lines_decodes_and_tags_streams() {
        let lines = collect(b"hello\r\nworld\n", b"oops\n");
        let stdout: Vec<&str> = lines
            .iter()
            .filter(|(_, stream)| *stream == Stream::Stdout)
            .map(|(line, _)| line.as_str())
            .collect();
        let stderr: Vec<&str> = lines
            .iter()
            .filter(|(_, stream)| *stream == Stream::Stderr)
            .map(|(line, _)| line.as_str())
            .collect();
        // 两路流由各自线程送入，跨流先后顺序不确定；单路内部顺序必须保持。
        assert_eq!(stdout, vec!["hello", "world"]);
        assert_eq!(stderr, vec!["oops"]);
    }

    #[test]
    fn flushes_unterminated_tail_and_gbk_split_across_reads() {
        // GBK「你好」：0xC4 0xE3 0xBA 0xC3，故意在字符中间切块。
        let source = Chunked {
            chunks: vec![vec![b'x', 0xC4], vec![0xE3, 0xBA], vec![0xC3]],
        };
        let (tx, rx) = channel::<Event>();
        let done = attach(Box::new(source), Box::new(std::io::empty()), 3, tx);
        done.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut got = Vec::new();
        while let Ok(Event::Output { line, .. }) = rx.try_recv() {
            got.push(line);
        }
        assert_eq!(got, vec!["x你好".to_owned()]);
    }

    #[test]
    fn caps_one_huge_line() {
        let lines = collect(&vec![b'a'; LINE_MAX + 10], b"");
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].0.ends_with(TRUNCATED_MARK),
            "line={}",
            &lines[0].0[..40.min(lines[0].0.len())]
        );
        assert!(lines[0].0.len() <= LINE_MAX + TRUNCATED_MARK.len() + 8);
    }

    /// 分块吐出预置字节的假管道。
    struct Chunked {
        chunks: Vec<Vec<u8>>,
    }

    impl Read for Chunked {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.chunks.is_empty() {
                return Ok(0);
            }
            let chunk = self.chunks.remove(0);
            let n = chunk.len().min(buf.len());
            buf[..n].copy_from_slice(&chunk[..n]);
            Ok(n)
        }
    }
}
