use std::io::{self, Read};
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::git_vcs::{
    configure_isolated_process_group, LfsCancelToken, SUBPROCESS_STDERR_DRAIN_WAIT,
};
use crate::RepaintNotifier;

use super::{build_cargo_command, format_cargo_spawn_error};

const POLL_INTERVAL: Duration = Duration::from_millis(25);
const CANCEL_GRACE: Duration = Duration::from_secs(2);
pub const MAX_LOG_LINES: usize = 500;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InAppUpdateEvent {
    OutputLine(String),
    Finished(InAppUpdateResult),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InAppUpdateResult {
    Succeeded,
    Cancelled,
    Failed(String),
}

pub struct InAppUpdateHandle {
    rx: Receiver<InAppUpdateEvent>,
    cancel: Arc<LfsCancelToken>,
}

impl InAppUpdateHandle {
    pub fn try_recv(&self) -> Result<InAppUpdateEvent, mpsc::TryRecvError> {
        self.rx.try_recv()
    }

    pub fn cancel(&self) {
        self.cancel.cancel_graceful();
    }

    #[cfg(test)]
    pub(crate) fn dummy_pending() -> (Self, Sender<InAppUpdateEvent>) {
        let (tx, rx) = mpsc::channel();
        (
            Self {
                rx,
                cancel: Arc::new(LfsCancelToken::new()),
            },
            tx,
        )
    }
}

impl Drop for InAppUpdateHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Strips ANSI CSI (`ESC [ ...`) and OSC (`ESC ] ... BEL/ST`) escape sequences
/// so subprocess output renders cleanly in the plain monospace log viewer.
pub(crate) fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && matches!(chars.peek(), Some('\\')) {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn send_clean_line(raw: &str, tx: &Sender<InAppUpdateEvent>, notifier: &RepaintNotifier) {
    let cleaned = strip_ansi_escapes(raw);
    let trimmed = cleaned.trim_end();
    if trimmed.is_empty() {
        return;
    }
    let _ = tx.send(InAppUpdateEvent::OutputLine(trimmed.to_owned()));
    notifier.request_repaint();
}

const MAX_STREAMED_LINE_BYTES: usize = 32 * 1024;
const TRUNCATED_LINE_HEAD_BYTES: usize = 4 * 1024;
const TRUNCATED_LINE_TAIL_BYTES: usize = 24 * 1024;

fn trim_trailing_incomplete_utf8(bytes: &[u8]) -> &[u8] {
    let len = bytes.len();
    if len == 0 {
        return bytes;
    }
    // Walk back past up to 3 trailing continuation bytes (10xxxxxx) to inspect
    // the leading byte of the final codepoint.
    let mut start = len - 1;
    let mut cont = 0usize;
    while cont < 3 && start > 0 && (bytes[start] & 0b1100_0000) == 0b1000_0000 {
        start -= 1;
        cont += 1;
    }
    let first = bytes[start];
    let expected = if first < 0x80 {
        1
    } else if (first & 0b1110_0000) == 0b1100_0000 {
        2
    } else if (first & 0b1111_0000) == 0b1110_0000 {
        3
    } else if (first & 0b1111_1000) == 0b1111_0000 {
        4
    } else {
        return bytes;
    };
    if len - start < expected {
        &bytes[..start]
    } else {
        bytes
    }
}

fn trim_leading_utf8_continuations(bytes: &[u8]) -> &[u8] {
    let mut start = 0usize;
    while start < bytes.len() && (bytes[start] & 0b1100_0000) == 0b1000_0000 {
        start += 1;
    }
    &bytes[start..]
}

fn emit_streamed_line(
    pending: &[u8],
    truncated: bool,
    tail: &[u8],
    tx: &Sender<InAppUpdateEvent>,
    notifier: &RepaintNotifier,
) {
    if !truncated {
        let line = String::from_utf8_lossy(pending);
        send_clean_line(&line, tx, notifier);
        return;
    }
    // Strip ANSI escapes separately on head and tail so a truncated CSI/OSC
    // sequence in `head` cannot swallow the truncation marker or the tail.
    let head_slice = trim_trailing_incomplete_utf8(&pending[..pending.len().min(TRUNCATED_LINE_HEAD_BYTES)]);
    let tail_slice = trim_leading_utf8_continuations(tail);
    let head_clean = strip_ansi_escapes(&String::from_utf8_lossy(head_slice));
    let tail_clean = strip_ansi_escapes(&String::from_utf8_lossy(tail_slice));
    let combined = format!(
        "{} ... (truncated) ... {}",
        head_clean.trim_end(),
        tail_clean.trim_start()
    );
    if !combined.trim().is_empty() && tx.send(InAppUpdateEvent::OutputLine(combined)).is_ok() {
        notifier.request_repaint();
    }
}

fn spawn_line_streamer<R: Read + Send + 'static>(
    mut reader: R,
    tx: Sender<InAppUpdateEvent>,
    notifier: RepaintNotifier,
) -> Receiver<()> {
    let (done_tx, done_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut pending = Vec::<u8>::new();
        let mut tail = std::collections::VecDeque::<u8>::new();
        let mut truncated = false;
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    for &byte in &chunk[..n] {
                        if byte == b'\n' || byte == b'\r' {
                            if !pending.is_empty() {
                                let tail_bytes: Vec<u8> = tail.iter().copied().collect();
                                emit_streamed_line(&pending, truncated, &tail_bytes, &tx, &notifier);
                                pending.clear();
                                tail.clear();
                                truncated = false;
                            }
                        } else if !truncated && pending.len() < MAX_STREAMED_LINE_BYTES {
                            pending.push(byte);
                        } else {
                            if !truncated {
                                truncated = true;
                                let tail_start =
                                    pending.len().saturating_sub(TRUNCATED_LINE_TAIL_BYTES);
                                tail.extend(&pending[tail_start..]);
                                pending.truncate(TRUNCATED_LINE_HEAD_BYTES);
                            }
                            if tail.len() == TRUNCATED_LINE_TAIL_BYTES {
                                tail.pop_front();
                            }
                            tail.push_back(byte);
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if !pending.is_empty() {
            let tail_bytes: Vec<u8> = tail.iter().copied().collect();
            emit_streamed_line(&pending, truncated, &tail_bytes, &tx, &notifier);
        }
        let _ = done_tx.send(());
    });
    done_rx
}

/// Spawns `cargo install --git <REPO_URL> --locked` in a background thread,
/// streaming stdout/stderr lines incrementally and isolating the process group
/// so cancelling kills `cargo` and any child `rustc`/`git` workers cleanly.
pub fn spawn_in_app_update(notifier: RepaintNotifier) -> InAppUpdateHandle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(LfsCancelToken::new());
    let worker_cancel = Arc::clone(&cancel);

    thread::spawn(move || {
        let result = run_in_app_update_worker(&tx, &notifier, &worker_cancel);
        let _ = tx.send(InAppUpdateEvent::Finished(result));
        notifier.request_repaint();
    });

    InAppUpdateHandle { rx, cancel }
}

fn run_in_app_update_worker(
    tx: &Sender<InAppUpdateEvent>,
    notifier: &RepaintNotifier,
    cancel: &LfsCancelToken,
) -> InAppUpdateResult {
    if cancel.is_cancelled() {
        return InAppUpdateResult::Cancelled;
    }

    #[cfg(windows)]
    let renamed = match super::prepare_windows_exe_backup() {
        Ok(renamed) => renamed,
        Err(err) => return InAppUpdateResult::Failed(err),
    };

    let mut cmd = build_cargo_command();
    crate::clear_inherited_gl_fallback(&mut cmd);
    cmd.env("CARGO_TERM_COLOR", "never")
        .env("CARGO_TERM_PROGRESS_WHEN", "never")
        .env("CARGO_TERM_HYPERLINKS", "false")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_isolated_process_group(&mut cmd);

    let spawn_res = cmd.spawn();
    let mut child = match spawn_res {
        Ok(child) => child,
        Err(err) => {
            #[cfg(windows)]
            super::restore_windows_exe_if_missing(renamed);
            return InAppUpdateResult::Failed(format_cargo_spawn_error(&err));
        }
    };

    if !cancel.register_pid_graceful(child.id()) {
        let status = cancel.terminate_gracefully_and_clear(&mut child, CANCEL_GRACE);
        #[cfg(windows)]
        super::restore_windows_exe_if_missing(renamed);
        return if status.is_some_and(|s| s.success()) {
            InAppUpdateResult::Succeeded
        } else {
            InAppUpdateResult::Cancelled
        };
    }

    let stdout_done = child
        .stdout
        .take()
        .map(|out| spawn_line_streamer(out, tx.clone(), notifier.clone()));
    let stderr_done = child
        .stderr
        .take()
        .map(|err| spawn_line_streamer(err, tx.clone(), notifier.clone()));

    let outcome = loop {
        if cancel.is_cancelled() {
            let status = cancel.terminate_gracefully_and_clear(&mut child, CANCEL_GRACE);
            // Report success when `cargo install` already exited 0 before the
            // cancellation signal took effect so the update cache is invalidated.
            if status.is_some_and(|s| s.success()) {
                break InAppUpdateResult::Succeeded;
            }
            break InAppUpdateResult::Cancelled;
        }
        match cancel.try_wait_and_clear(&mut child) {
            Ok(Some(status)) => {
                // Report success first so an install that finished writing the
                // new binary at the same instant Cancel was clicked is reflected
                // accurately.
                if status.success() {
                    break InAppUpdateResult::Succeeded;
                }
                if cancel.is_cancelled() {
                    break InAppUpdateResult::Cancelled;
                }
                let detail = match status.code() {
                    Some(code) => format!("`cargo install` exited with status code {code}."),
                    None => "`cargo install` terminated by signal.".into(),
                };
                break InAppUpdateResult::Failed(detail);
            }
            Ok(None) => thread::sleep(POLL_INTERVAL),
            Err(err) => {
                cancel.terminate_gracefully_and_clear(&mut child, CANCEL_GRACE);
                break InAppUpdateResult::Failed(format!("Failed waiting for `cargo install`: {err}"));
            }
        }
    };

    // Bound pipe draining so an escaped grandchild daemon inheriting stdout/stderr
    // cannot hold the update worker open indefinitely.
    let drain_deadline = Instant::now() + SUBPROCESS_STDERR_DRAIN_WAIT;
    for done_rx in [stdout_done, stderr_done].into_iter().flatten() {
        let remaining = drain_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let _ = done_rx.recv_timeout(remaining);
    }

    #[cfg(windows)]
    super::restore_windows_exe_if_missing(renamed);

    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_escapes_removes_csi_and_osc_sequences() {
        assert_eq!(
            strip_ansi_escapes("\x1b[1;32m   Compiling\x1b[0m contra v0.9.0"),
            "   Compiling contra v0.9.0"
        );
        assert_eq!(
            strip_ansi_escapes("\x1b]8;;https://example.com\x07link\x1b]8;;\x07"),
            "link"
        );
        assert_eq!(
            strip_ansi_escapes("\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\"),
            "link"
        );
        assert_eq!(strip_ansi_escapes("plain text"), "plain text");
    }

    #[test]
    fn line_streamer_splits_cr_and_lf_and_skips_blank_lines() {
        let (tx, rx) = mpsc::channel();
        let input = b"line one\r\n\x1b[32mprogress 1\x1b[0m\rprogress 2\n\ntrailing";
        let done_rx = spawn_line_streamer(io::Cursor::new(input), tx, RepaintNotifier::new());
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let lines: Vec<String> = rx
            .try_iter()
            .filter_map(|ev| match ev {
                InAppUpdateEvent::OutputLine(line) => Some(line),
                _ => None,
            })
            .collect();
        assert_eq!(lines, vec!["line one", "progress 1", "progress 2", "trailing"]);
    }

    #[test]
    fn line_streamer_preserves_head_and_tail_for_huge_linker_lines() {
        let (tx, rx) = mpsc::channel();
        let mut input = Vec::new();
        input.extend_from_slice(b"error: linking with `cc` failed: ");
        input.extend(std::iter::repeat_n(b'x', 40 * 1024));
        input.extend_from_slice(b" /usr/bin/ld: cannot find -lxkbcommon\n");
        let done_rx = spawn_line_streamer(io::Cursor::new(input), tx, RepaintNotifier::new());
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let lines: Vec<String> = rx
            .try_iter()
            .filter_map(|ev| match ev {
                InAppUpdateEvent::OutputLine(line) => Some(line),
                _ => None,
            })
            .collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("error: linking with `cc` failed:"));
        assert!(lines[0].contains("... (truncated) ..."));
        assert!(lines[0].ends_with("/usr/bin/ld: cannot find -lxkbcommon"));

        // Truncation across an unclosed OSC 8 hyperlink in the head must not
        // swallow the truncation marker or the trailing linker diagnostic.
        let (tx2, rx2) = mpsc::channel();
        let mut osc_input = Vec::new();
        osc_input.extend(std::iter::repeat_n(b'a', TRUNCATED_LINE_HEAD_BYTES - 5));
        osc_input.extend_from_slice(b"\x1b]8;;https://example.com/very-long-url");
        osc_input.extend(std::iter::repeat_n(b'z', 34 * 1024));
        osc_input.extend_from_slice(b"\x07 /usr/bin/ld: cannot find -lGL\n");
        let done_rx2 = spawn_line_streamer(io::Cursor::new(osc_input), tx2, RepaintNotifier::new());
        done_rx2.recv_timeout(Duration::from_secs(2)).unwrap();
        let osc_lines: Vec<String> = rx2
            .try_iter()
            .filter_map(|ev| match ev {
                InAppUpdateEvent::OutputLine(line) => Some(line),
                _ => None,
            })
            .collect();
        assert_eq!(osc_lines.len(), 1);
        assert!(osc_lines[0].contains("... (truncated) ..."));
        assert!(osc_lines[0].ends_with("/usr/bin/ld: cannot find -lGL"));
    }
}
