//! Engine-side client: launches an adapter process and talks to it.

use crate::{InstrumentEntry, MembershipRow, ReadRequest, Request, SourceDescription};
use anyhow::{Context, Result, anyhow, bail};
use arrow_array::RecordBatch;
use arrow_ipc::reader::StreamReader;
use std::fs::{File, OpenOptions};
use std::fmt;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::collections::VecDeque;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct DescribeTimeout(Duration);

impl fmt::Display for DescribeTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "describe 超过 {} 秒未响应", self.0.as_secs_f64())
    }
}

impl std::error::Error for DescribeTimeout {}

/// A running adapter process (`<exe> serve --path <raw> [--key value]...`).
pub struct AdapterProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    /// Last lines the adapter wrote to stderr (also forwarded to the engine's stderr).
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
}

impl AdapterProcess {
    pub fn spawn(exe: &Path, leading_args: &[String], raw_path: &str, extra: &[(String, String)]) -> Result<Self> {
        let mut child = adapter_command(exe, leading_args, raw_path, extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to start adapter {}", exe.display()))?;
        let stdin = child.stdin.take().ok_or_else(|| anyhow!("adapter stdin unavailable"))?;
        let stdout = BufReader::new(child.stdout.take().ok_or_else(|| anyhow!("adapter stdout unavailable"))?);
        let stderr = child.stderr.take().ok_or_else(|| anyhow!("adapter stderr unavailable"))?;
        let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
        let tail = stderr_tail.clone();
        let name = exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("[adapter {}] {}", name, line);
                let mut t = tail.lock().unwrap();
                if t.len() >= 20 {
                    t.pop_front();
                }
                t.push_back(line);
            }
        });
        Ok(Self { child, stdin, stdout, stderr_tail })
    }

    fn stderr_summary(&mut self) -> String {
        // Give the reader thread a moment to collect the final lines of a crashing process.
        let _ = self.child.try_wait();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let t = self.stderr_tail.lock().unwrap();
        if t.is_empty() { "no stderr output".to_string() } else { t.iter().cloned().collect::<Vec<_>>().join(" | ") }
    }

    fn send(&mut self, req: &Request) -> Result<serde_json::Value> {
        let line = serde_json::to_string(req)?;
        let wrote = self.stdin.write_all(line.as_bytes()).and_then(|_| self.stdin.write_all(b"\n")).and_then(|_| self.stdin.flush());
        let mut header = String::new();
        if wrote.is_err() || self.stdout.read_line(&mut header)? == 0 {
            bail!("adapter exited unexpectedly: {}", self.stderr_summary());
        }
        response(&header)
    }

    fn json<T: serde::de::DeserializeOwned>(&mut self, req: &Request) -> Result<T> {
        let v = self.send(req)?;
        Ok(serde_json::from_value(v.get("result").cloned().unwrap_or_default())?)
    }

    pub fn describe(&mut self) -> Result<SourceDescription> {
        self.json(&Request::Describe)
    }

    /// Probe a fresh process with a deadline, independently of any resident connection.
    pub fn probe_description(
        exe: &Path,
        leading_args: &[String],
        raw_path: &str,
        extra: &[(String, String)],
        timeout: Duration,
    ) -> Result<SourceDescription> {
        // A regular file lets us read the bytes already written without waiting for
        // EOF, even when a descendant of the adapter inherits stdout.
        let (_output, mut reader, writer) = ProbeOutput::open()?;
        let mut command = adapter_command(exe, leading_args, raw_path, extra);
        command.stdin(Stdio::piped()).stdout(writer).stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn()
            .with_context(|| format!("failed to start adapter {}", exe.display()))?;
        let result = (|| {
            let deadline = Instant::now().checked_add(timeout).context("adapter describe timeout is too large")?;
            let mut stdin = child.stdin.take().context("adapter stdin unavailable")?;
            writeln!(stdin, "{}", serde_json::to_string(&Request::Describe)?)?;
            stdin.flush()?;
            let mut line = Vec::new();
            let mut chunk = [0; 4096];
            #[cfg(unix)]
            let mut inspect_at = Instant::now() + Duration::from_millis(100);
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    bail!(DescribeTimeout(timeout));
                }
                // Unix must retain the group leader's PID until after group cleanup.
                // Platforms without Unix process groups keep the direct-child check.
                #[cfg(unix)]
                let exited = if Instant::now() >= inspect_at {
                    inspect_at = Instant::now() + Duration::from_millis(100);
                    probe_has_exited(child.id())
                } else {
                    false
                };
                #[cfg(not(unix))]
                let exited = child.try_wait()?.is_some();
                let count = reader.read(&mut chunk)?;
                if let Some(end) = chunk[..count].iter().position(|&byte| byte == b'\n') {
                    line.extend_from_slice(&chunk[..end]);
                    let message = response(std::str::from_utf8(&line)?)?;
                    return Ok(serde_json::from_value(message.get("result").cloned().unwrap_or_default())?);
                }
                if count != 0 {
                    line.extend_from_slice(&chunk[..count]);
                } else if exited {
                    bail!("adapter exited without a complete describe response");
                } else {
                    std::thread::sleep(remaining.min(Duration::from_millis(10)));
                }
            }
        })();
        stop_probe(&mut child);
        let waited = child.wait();
        let description = result?;
        waited?;
        Ok(description)
    }

    pub fn instruments(&mut self) -> Result<Vec<InstrumentEntry>> {
        self.json(&Request::Instruments)
    }

    pub fn membership(&mut self, name: &str) -> Result<Vec<MembershipRow>> {
        self.json(&Request::Membership { name: name.to_string() })
    }

    pub fn read(&mut self, req: &ReadRequest) -> Result<Vec<RecordBatch>> {
        let v = self.send(&Request::Read(req.clone()))?;
        if v.get("stream").and_then(|b| b.as_bool()) != Some(true) {
            bail!("adapter did not start a data stream");
        }
        let reader = StreamReader::try_new(&mut self.stdout, None)?;
        let mut out = Vec::new();
        for b in reader {
            out.push(b?);
        }
        Ok(out)
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

#[cfg(unix)]
fn probe_has_exited(pid: u32) -> bool {
    Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|output| output.status.success() && output.stdout.trim_ascii().starts_with(b"Z"))
}

fn stop_probe(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(group) = i32::try_from(child.id()) && group > 0 {
        // Spawn succeeded with process_group(0), and the leader has not been reaped.
        let signalled = Command::new("/bin/kill")
            .args(["-KILL", "--", &format!("-{group}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if signalled {
            return;
        }
    }
    // Preserve direct-child cleanup on non-Unix or if group signalling fails.
    let _ = child.kill();
}

fn adapter_command(exe: &Path, leading_args: &[String], raw_path: &str, extra: &[(String, String)]) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(leading_args).arg("serve").arg("--path").arg(raw_path);
    for (key, value) in extra {
        cmd.arg(format!("--{key}")).arg(value);
    }
    cmd
}

fn response(header: &str) -> Result<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_str(header.trim()).with_context(|| {
        format!(
            "adapter wrote something that is not a protocol message to stdout: {:?}. Adapters must log with eprintln!, never println!",
            header.chars().take(120).collect::<String>()
        )
    })?;
    if value.get("ok").and_then(|ok| ok.as_bool()) != Some(true) {
        bail!("{}", value.get("error").and_then(|error| error.as_str()).unwrap_or("adapter returned an error"));
    }
    Ok(value)
}

struct ProbeOutput(PathBuf);

impl ProbeOutput {
    fn open() -> Result<(Self, File, File)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("qb-describe-{}-{number}", std::process::id()));
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(writer) => {
                    let output = Self(path);
                    let reader = File::open(&output.0)?;
                    return Ok((output, reader, writer));
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error).context("create adapter describe output"),
            }
        }
    }
}

impl Drop for ProbeOutput {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Drop for AdapterProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
