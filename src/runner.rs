use crate::backends::{BackendError, BackendKind};
use crate::executor::CommandExecutor;
use log::{info, warn};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex, Notify};
use tokio::time::{Duration, Instant};

/// Maximum number of tail lines retained in memory per stream for error
/// context and post-process parsing.  All lines are still forwarded to the
/// UI in real time through the async channel.
const OUTPUT_TAIL_LINES: usize = 100;

/// Unified event type that carries all backend activity through a single ordered channel.
/// The worker sends `LogLine` events; the orchestrator owns `BackendStarted`/`BackendFinished`
/// signalling via `OrchestratorEvent`.
#[derive(Debug)]
pub enum BackendEvent {
    /// A single line of log output produced by the named backend.
    LogLine(BackendKind, String),
}

/// Read one `\n`-terminated chunk from `reader`, decoded lossily.
///
/// Returns `Ok(None)` at EOF. Unlike `AsyncBufReadExt::read_line`, invalid
/// UTF-8 bytes are replaced with U+FFFD rather than aborting the whole stream
/// with `InvalidData` — subprocess build output (Nix progress redraws, fetched
/// store-path names, non-UTF-8 locale diagnostics) is not guaranteed to be
/// valid UTF-8, and one stray byte must not fail an update that succeeded.
/// The returned string keeps its trailing newline, matching `read_line`.
async fn read_line_lossy<R>(reader: &mut R) -> std::io::Result<Option<String>>
where
    R: AsyncBufRead + Unpin,
{
    let mut buf = Vec::new();
    if reader.read_until(b'\n', &mut buf).await? == 0 {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

/// Result of one guarded line read; see [`read_line_guarded`].
#[derive(Debug, PartialEq, Eq)]
enum ReadOutcome {
    Line(String),
    Eof,
    /// No output for the whole inactivity window.
    IdleTimeout,
    /// The absolute wall-clock cap was reached.
    AbsoluteTimeout,
    /// The cancel notifier fired.
    Cancelled,
}

/// Read one line, giving up on inactivity (`idle` since this call began, so
/// every received line resets it), on the absolute `deadline`, or on `cancel`.
///
/// On any non-`Line`/`Eof` outcome a partially read line is discarded, so the
/// caller must stop reading from `reader` afterwards.
async fn read_line_guarded<R>(
    reader: &mut R,
    deadline: Instant,
    idle: Duration,
    cancel: &Notify,
) -> std::io::Result<ReadOutcome>
where
    R: AsyncBufRead + Unpin,
{
    let idle_deadline = Instant::now() + idle;
    let (until, on_timeout) = if idle_deadline < deadline {
        (idle_deadline, ReadOutcome::IdleTimeout)
    } else {
        (deadline, ReadOutcome::AbsoluteTimeout)
    };
    tokio::select! {
        r = read_line_lossy(reader) => Ok(match r? {
            Some(line) => ReadOutcome::Line(line),
            None => ReadOutcome::Eof,
        }),
        _ = tokio::time::sleep_until(until) => Ok(on_timeout),
        _ = cancel.notified() => Ok(ReadOutcome::Cancelled),
    }
}

/// 128 random bits as hex, for sentinels that command output cannot guess.
fn session_token() -> Result<String, String> {
    use std::io::Read;

    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut bytes))
        .map_err(|e| format!("Failed to read /dev/urandom: {e}"))?;
    Ok(format!("{:032x}", u128::from_ne_bytes(bytes)))
}

// ── Persistent privileged shell ──────────────────────────────────────────

/// A long-lived `pkexec sh` process that accepts commands on stdin.
///
/// The user authenticates exactly once (when the process spawns).  Every
/// subsequent command written to stdin runs with root privileges without
/// triggering another polkit prompt.
pub struct PrivilegedShell {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    reader: BufReader<tokio::process::ChildStdout>,
    /// Unique token included in every sentinel for this session.
    /// Prevents any subprocess from spoofing exit-code markers by guessing
    /// the fixed compile-time constant.
    session_id: String,
    /// Fired by the cancel button; lets a running command be abandoned
    /// without waiting for the `Mutex` that `run_command` holds.
    cancel: Arc<Notify>,
}

/// A privileged command is killed if it prints nothing for this long.
/// Long source builds (e.g. NixOS rebuilds) keep printing, so they never hit it.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Safety net: absolute wall-clock cap for a single privileged command.
const ABSOLUTE_TIMEOUT: Duration = Duration::from_secs(6 * 3600);

fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    let (hours, minutes) = (secs / 3600, secs / 60);
    if hours > 0 && hours * 3600 == secs {
        format!("{hours} hours")
    } else if minutes > 0 && minutes * 60 == secs {
        format!("{minutes} minutes")
    } else {
        format!("{secs} seconds")
    }
}

impl PrivilegedShell {
    /// Spawn `pkexec sh` and verify that authentication succeeded.
    pub async fn new() -> Result<Self, String> {
        // Before spawning, so a failure here never shows a polkit prompt.
        let session_id = session_token()?;

        let mut child = tokio::process::Command::new("pkexec")
            .arg("/bin/sh")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("Failed to start pkexec: {e}"))?;

        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or("No stdout from pkexec")?;
        let reader = BufReader::new(stdout);

        let mut shell = Self {
            child,
            stdin,
            reader,
            session_id,
            cancel: Arc::new(Notify::new()),
        };

        // Write a trivial command; if auth was cancelled or pkexec failed the
        // process will have already exited so read_line returns 0 bytes.
        let s = shell.stdin.as_mut().ok_or("No stdin for shell")?;
        s.write_all(b"echo '___UP_READY___'\n")
            .await
            .map_err(|e| format!("Failed to write to shell: {e}"))?;
        s.flush()
            .await
            .map_err(|e| format!("Failed to flush shell: {e}"))?;

        let line = read_line_lossy(&mut shell.reader)
            .await
            .map_err(|e| format!("Failed to read from shell: {e}"))?;

        let Some(line) = line else {
            // Process exited before responding — authentication was cancelled or denied.
            let status = shell.child.wait().await.ok();
            let code = status.and_then(|s| s.code()).unwrap_or(-1);
            let reason = match code {
                126 => "authentication was cancelled".to_string(),
                127 => "not authorised or pkexec not found".to_string(),
                _ => format!("exit code {code}"),
            };
            return Err(format!("pkexec failed: {reason}"));
        };

        if line.trim() != "___UP_READY___" {
            return Err(format!("Unexpected shell response: {:?}", line.trim()));
        }

        Ok(shell)
    }

    /// Use `cancel` as this shell's cancel notifier, so a holder of the
    /// notifier can abort a running command without taking the shell lock.
    pub fn with_cancel(mut self, cancel: Arc<Notify>) -> Self {
        self.cancel = cancel;
        self
    }

    /// Execute a command inside the elevated shell, streaming output
    /// line-by-line through `tx`.  Returns the full captured output on
    /// success, or an error string on non-zero exit.
    pub async fn run_command(
        &mut self,
        args: &[&str],
        tx: &async_channel::Sender<BackendEvent>,
        kind: BackendKind,
    ) -> Result<String, String> {
        // Reject arguments containing control characters that could be interpreted
        // by the root shell as command separators or terminators.
        for arg in args {
            if arg.contains(['\n', '\r', '\0']) {
                return Err(format!(
                    "Security: argument contains forbidden control character: {:?}",
                    arg
                ));
            }
        }

        let cmd_line = args
            .iter()
            .map(|a| shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ");

        // Build per-session sentinel strings; unpredictable to any subprocess.
        let rc_prefix = format!("___UP_RC_{}_", self.session_id);
        let rc_suffix = "___";

        // Run the command with stderr merged into stdout, then print a
        // sentinel carrying the exit code so we know where output ends.
        // Use printf instead of echo to avoid interpretation of special flags.
        let script = format!(
            "{cmd_line} 2>&1\nprintf '%s%d%s\\n' '{rc_prefix}' $? '{rc_suffix}'\n",
            rc_prefix = rc_prefix,
            rc_suffix = rc_suffix,
        );
        let s = self.stdin.as_mut().ok_or("Shell stdin closed")?;
        s.write_all(script.as_bytes())
            .await
            .map_err(|e| format!("Failed to write command: {e}"))?;
        s.flush()
            .await
            .map_err(|e| format!("Failed to flush command: {e}"))?;

        let deadline = Instant::now() + ABSOLUTE_TIMEOUT;
        let cancel = self.cancel.clone();
        let result: Result<String, String> = async {
            let mut tail: VecDeque<String> = VecDeque::with_capacity(OUTPUT_TAIL_LINES + 1);
            let mut evicted = false;
            loop {
                let line =
                    match read_line_guarded(&mut self.reader, deadline, IDLE_TIMEOUT, &cancel)
                        .await
                        .map_err(|e| format!("Failed to read output: {e}"))?
                    {
                        ReadOutcome::Line(line) => line,
                        ReadOutcome::IdleTimeout => {
                            return Err(format!(
                                "Command timed out: no output for {}",
                                format_duration(IDLE_TIMEOUT)
                            ));
                        }
                        ReadOutcome::AbsoluteTimeout => {
                            return Err(format!(
                                "Command timed out: exceeded the absolute limit of {}",
                                format_duration(ABSOLUTE_TIMEOUT)
                            ));
                        }
                        ReadOutcome::Cancelled => return Err("Command cancelled".to_string()),
                        ReadOutcome::Eof => {
                            // The privileged shell can be terminated by the OS during
                            // system activation (e.g. nixos-rebuild switch restarts
                            // systemd services, killing the pkexec shell). If the
                            // accumulated output contains NixOS activation markers,
                            // treat the unexpected close as a successful completion.
                            let tail_str = tail.into_iter().collect::<Vec<_>>().join("\n");
                            if is_nixos_activation_success(&tail_str) {
                                let output = if evicted {
                                    format!("...\n{tail_str}")
                                } else {
                                    tail_str
                                };
                                return Ok(output);
                            }
                            return Err("Privileged shell closed unexpectedly".to_string());
                        }
                    };
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix(&rc_prefix) {
                    if let Some(code_str) = rest.strip_suffix(rc_suffix) {
                        let code: i32 = code_str.parse().unwrap_or(-1);
                        let tail_str = tail.into_iter().collect::<Vec<_>>().join("\n");
                        let output = if evicted {
                            format!("...\n{tail_str}")
                        } else {
                            tail_str
                        };
                        if code == 0 {
                            return Ok(output);
                        }
                        // Keep the captured output tail so the UI can show full
                        // context on demand instead of just the exit code.
                        return Err(if output.trim().is_empty() {
                            format!("Command exited with code {code}")
                        } else {
                            format!("Command exited with code {code}\n{output}")
                        });
                    }
                }
                let content = line.trim_end_matches('\n').to_string();
                if tail.len() >= OUTPUT_TAIL_LINES {
                    tail.pop_front();
                    evicted = true;
                }
                tail.push_back(content.clone());
                let _ = tx.send(BackendEvent::LogLine(kind.clone(), content)).await;
            }
        }
        .await;

        // A timeout or cancellation leaves the command running in the shell;
        // abandon the shell so the caller is unblocked immediately.
        if matches!(&result, Err(m) if m.starts_with("Command timed out") || m == "Command cancelled")
        {
            self.abort().await;
        }
        result
    }

    /// Drop the shell without waiting for a running command to finish.
    ///
    /// Closes stdin and makes a best-effort kill (which may be refused, as
    /// `pkexec` runs as root), then waits only briefly for the process.
    async fn abort(&mut self) {
        self.stdin.take();
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.child.wait()).await;
    }

    /// Cleanly shut down the privileged shell.
    pub async fn close(&mut self) {
        // Dropping stdin sends EOF, causing sh to exit.
        self.stdin.take();
        let _ = self.child.wait().await;
    }
}

/// Returns `true` if the accumulated output from a privileged shell session
/// contains markers that indicate a NixOS system activation completed
/// successfully.
///
/// When `nixos-rebuild switch` activates the new configuration, it restarts
/// systemd services which can kill the parent pkexec shell before the exit-code
/// sentinel is written.  Detecting these markers lets us treat the unexpected
/// shell close as a successful update rather than an error.
fn is_nixos_activation_success(output: &str) -> bool {
    // These strings are printed by nixos-rebuild / the NixOS activation script
    // during or after a successful system switch.
    const MARKERS: &[&str] = &[
        "activating the configuration",
        "setting up /etc",
        "reloading user units",
        "restarting sysinit-reactivation",
        "switching to system configuration",
        "the following new units were started",
        "the following units were restarted",
    ];
    let lower = output.to_ascii_lowercase();
    MARKERS.iter().any(|m| lower.contains(m))
}

/// Quote a string for safe interpolation inside a POSIX shell command line.
///
/// Every value is wrapped in single quotes. Embedded single quotes are escaped
/// with the `'\''` idiom. This is unconditionally safe for all POSIX sh
/// implementations and removes the need to maintain a character allow-list.
fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

// ── CommandRunner ────────────────────────────────────────────────────────

/// Runs system commands and streams output back to the UI via an async channel.
#[derive(Clone)]
pub struct CommandRunner {
    tx: async_channel::Sender<BackendEvent>,
    kind: BackendKind,
    shell: Option<Arc<Mutex<PrivilegedShell>>>,
}

impl CommandRunner {
    pub fn new(
        tx: async_channel::Sender<BackendEvent>,
        kind: BackendKind,
        shell: Option<Arc<Mutex<PrivilegedShell>>>,
    ) -> Self {
        Self { tx, kind, shell }
    }

    /// Run a command, streaming stdout/stderr line by line. Returns full output on success.
    ///
    /// If `program` is `"pkexec"` and a [`PrivilegedShell`] was provided at
    /// construction time, the command is routed through the already-elevated
    /// shell instead of spawning a new `pkexec` process.
    ///
    /// Pass root commands as plain argv, with environment variables set through
    /// `env KEY=value`. Use `sh -c` only for a script that chains commands.
    pub async fn run(&self, program: &str, args: &[&str]) -> Result<String, BackendError> {
        let display_cmd = format!("{} {}", program, args.join(" "));
        self.send(format!("$ {display_cmd}")).await;
        info!("Running: {} {:?}", program, args);

        // Route pkexec calls through the pre-authenticated shell if available.
        if program == "pkexec" {
            if let Some(shell) = &self.shell {
                let mut guard = shell.lock().await;
                return guard
                    .run_command(args, &self.tx, self.kind.clone())
                    .await
                    .map_err(BackendError::from_string);
            }
        }

        let mut child = Command::new(program)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| BackendError::Spawn(format!("Failed to start {program}: {e}")))?;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        // Read stdout and stderr concurrently to avoid pipe-buffer deadlocks.
        // If one pipe fills its kernel buffer while we are draining the other,
        // the child process blocks and we never reach EOF on either pipe.
        let tx_stdout = self.tx.clone();
        let kind_stdout = self.kind.clone();
        let stdout_task = async move {
            let mut tail: VecDeque<String> = VecDeque::with_capacity(OUTPUT_TAIL_LINES + 1);
            let mut evicted = false;
            if let Some(pipe) = stdout {
                let mut reader = BufReader::new(pipe);
                while let Ok(Some(raw)) = read_line_lossy(&mut reader).await {
                    let line = raw.trim_end_matches(['\n', '\r']).to_string();
                    if tail.len() >= OUTPUT_TAIL_LINES {
                        tail.pop_front();
                        evicted = true;
                    }
                    tail.push_back(line.clone());
                    let _ = tx_stdout
                        .send(BackendEvent::LogLine(kind_stdout.clone(), line))
                        .await;
                }
            }
            let tail_str = tail.into_iter().collect::<Vec<_>>().join("\n");
            if evicted {
                format!("...\n{tail_str}")
            } else {
                tail_str
            }
        };

        let tx_stderr = self.tx.clone();
        let kind_stderr = self.kind.clone();
        let stderr_task = async move {
            let mut tail: VecDeque<String> = VecDeque::with_capacity(OUTPUT_TAIL_LINES + 1);
            let mut evicted = false;
            if let Some(pipe) = stderr {
                let mut reader = BufReader::new(pipe);
                while let Ok(Some(raw)) = read_line_lossy(&mut reader).await {
                    let line = raw.trim_end_matches(['\n', '\r']).to_string();
                    if tail.len() >= OUTPUT_TAIL_LINES {
                        tail.pop_front();
                        evicted = true;
                    }
                    tail.push_back(line.clone());
                    let _ = tx_stderr
                        .send(BackendEvent::LogLine(kind_stderr.clone(), line))
                        .await;
                }
            }
            let tail_str = tail.into_iter().collect::<Vec<_>>().join("\n");
            if evicted {
                format!("...\n{tail_str}")
            } else {
                tail_str
            }
        };

        let (stdout_output, stderr_output) = tokio::join!(stdout_task, stderr_task);
        let full_output = stdout_output + &stderr_output;

        let status = child
            .wait()
            .await
            .map_err(|e| BackendError::Spawn(format!("Failed to wait for {program}: {e}")))?;

        if status.success() {
            Ok(full_output)
        } else {
            let code = status.code().unwrap_or(-1);
            warn!("{program} exited with code {code}");
            // Include the retained output tail so the UI can surface full
            // context on demand rather than only the exit code.
            let message = if full_output.trim().is_empty() {
                format!("{program} exited with code {code}")
            } else {
                format!("{program} exited with code {code}\n{full_output}")
            };
            Err(BackendError::Exit { code, message })
        }
    }

    async fn send(&self, msg: String) {
        let _ = self
            .tx
            .send(BackendEvent::LogLine(self.kind.clone(), msg))
            .await;
    }
}

impl CommandExecutor for CommandRunner {
    fn run<'a>(
        &'a self,
        program: &'a str,
        args: &'a [&'a str],
    ) -> Pin<Box<dyn Future<Output = Result<String, BackendError>> + Send + 'a>> {
        // Clone owned data so the future has no borrows on `program` or `args`.
        // CommandRunner::clone is cheap (Arc + channel-sender bump only).
        let program = program.to_owned();
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let this = self.clone();
        Box::pin(async move {
            let args_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
            // Method resolution prefers the inherent `async fn run` on `CommandRunner`
            // over the trait method of the same name.
            this.run(&program, &args_refs).await
        })
    }

    fn probe<'a>(
        &'a self,
        program: &'a str,
        args: &'a [&'a str],
        env: &'a [(&'a str, &'a str)],
    ) -> Pin<Box<dyn Future<Output = crate::executor::ProbeOutput> + Send + 'a>> {
        // Read-only probes are not streamed to the log panel; behaviour is
        // identical to `SystemExecutor::probe`.
        let program = program.to_owned();
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let env: Vec<(String, String)> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Box::pin(async move {
            let args_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
            let env_refs: Vec<(&str, &str)> =
                env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            crate::executor::spawn_probe(&program, &args_refs, &env_refs).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{read_line_guarded, read_line_lossy, session_token, ReadOutcome};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncWriteExt, BufReader};
    use tokio::sync::Notify;
    use tokio::time::Instant;

    /// Print a line every `every` for `total`, then keep the pipe open.
    fn spawn_writer(every: Duration, total: Duration) -> BufReader<tokio::io::DuplexStream> {
        let (mut w, r) = tokio::io::duplex(1024);
        tokio::spawn(async move {
            let start = Instant::now();
            while start.elapsed() < total {
                if w.write_all(b"progress\n").await.is_err() {
                    return;
                }
                tokio::time::sleep(every).await;
            }
            let _ = w.write_all(b"done\n").await;
            tokio::time::sleep(Duration::from_secs(5)).await; // keep open
        });
        BufReader::new(r)
    }

    /// Mirrors the read loop: keep reading until something other than a line.
    async fn drain(
        r: &mut BufReader<tokio::io::DuplexStream>,
        idle: Duration,
        cap: Duration,
        cancel: &Notify,
    ) -> ReadOutcome {
        let deadline = Instant::now() + cap;
        loop {
            match read_line_guarded(r, deadline, idle, cancel).await.unwrap() {
                ReadOutcome::Line(l) if l == "done\n" => return ReadOutcome::Line(l),
                ReadOutcome::Line(_) => continue,
                other => return other,
            }
        }
    }

    #[tokio::test]
    async fn periodic_output_past_idle_window_does_not_time_out() {
        // 600ms of output with a 250ms idle window: total runtime is well past
        // the idle limit, but each line resets it.
        let mut r = spawn_writer(Duration::from_millis(100), Duration::from_millis(600));
        let out = drain(
            &mut r,
            Duration::from_millis(250),
            Duration::from_secs(30),
            &Notify::new(),
        )
        .await;
        assert_eq!(out, ReadOutcome::Line("done\n".into()));
    }

    #[tokio::test]
    async fn silent_command_hits_idle_timeout() {
        let (_w, r) = tokio::io::duplex(64); // writer held open, never writes
        let mut r = BufReader::new(r);
        let out = drain(
            &mut r,
            Duration::from_millis(150),
            Duration::from_secs(30),
            &Notify::new(),
        )
        .await;
        assert_eq!(out, ReadOutcome::IdleTimeout);
    }

    #[tokio::test]
    async fn absolute_cap_applies_even_with_output() {
        let mut r = spawn_writer(Duration::from_millis(50), Duration::from_secs(10));
        let out = drain(
            &mut r,
            Duration::from_secs(5),
            Duration::from_millis(300),
            &Notify::new(),
        )
        .await;
        assert_eq!(out, ReadOutcome::AbsoluteTimeout);
    }

    #[tokio::test]
    async fn cancel_interrupts_a_running_read() {
        let (_w, r) = tokio::io::duplex(64);
        let mut r = BufReader::new(r);
        let cancel = Arc::new(Notify::new());
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            c.notify_one();
        });
        let out = drain(
            &mut r,
            Duration::from_secs(30),
            Duration::from_secs(30),
            &cancel,
        )
        .await;
        assert_eq!(out, ReadOutcome::Cancelled);
    }

    #[tokio::test]
    async fn decodes_valid_lines_keeping_newline() {
        let mut r = BufReader::new(&b"hello\nworld\n"[..]);
        assert_eq!(
            read_line_lossy(&mut r).await.unwrap().as_deref(),
            Some("hello\n")
        );
        assert_eq!(
            read_line_lossy(&mut r).await.unwrap().as_deref(),
            Some("world\n")
        );
        assert_eq!(read_line_lossy(&mut r).await.unwrap(), None);
    }

    #[tokio::test]
    async fn replaces_invalid_utf8_instead_of_erroring() {
        // 0xFF is never valid UTF-8; strict read_line would return InvalidData here.
        let mut r = BufReader::new(&b"ok\n\xff\xfebad\nnext\n"[..]);
        assert_eq!(
            read_line_lossy(&mut r).await.unwrap().as_deref(),
            Some("ok\n")
        );
        let line = read_line_lossy(&mut r).await.unwrap().unwrap();
        assert!(line.contains('\u{fffd}'));
        assert!(line.ends_with("bad\n"));
        assert_eq!(
            read_line_lossy(&mut r).await.unwrap().as_deref(),
            Some("next\n")
        );
        assert_eq!(read_line_lossy(&mut r).await.unwrap(), None);
    }

    #[tokio::test]
    async fn returns_final_unterminated_line() {
        let mut r = BufReader::new(&b"tail-no-newline"[..]);
        assert_eq!(
            read_line_lossy(&mut r).await.unwrap().as_deref(),
            Some("tail-no-newline")
        );
        assert_eq!(read_line_lossy(&mut r).await.unwrap(), None);
    }

    #[test]
    fn session_tokens_are_random_128_bit_hex() {
        let first = session_token().unwrap();
        let second = session_token().unwrap();
        assert_eq!(first.len(), 32);
        assert!(first.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(first, second);
    }
}
