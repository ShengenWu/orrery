//! Engine-side client: launches an adapter process and talks to it.

use crate::{InstrumentEntry, MembershipRow, ReadRequest, Request, SourceDescription};
use anyhow::{Context, Result, anyhow, bail};
use arrow_array::RecordBatch;
use arrow_ipc::reader::StreamReader;
use std::fs::{File, OpenOptions};
use std::fmt;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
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
    child: AdapterChild,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    /// Last lines the adapter wrote to stderr (also forwarded to the engine's stderr).
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
}

enum AdapterChild {
    Direct(Child),
    Revocable(Arc<AdapterProcessControl>),
}

/// Termination and reaping share this lock. Neither operation needs the protocol pipes.
pub struct AdapterProcessControl {
    state: Mutex<ControlledChild>,
}

struct ControlledChild {
    // A child handle retains the group leader's PID until try_wait reaps it. Once
    // cleared, this control can never signal the old process group again.
    child: Option<Child>,
    signalled: bool,
}

impl AdapterProcessControl {
    fn new(child: Child) -> Arc<Self> {
        Arc::new(Self { state: Mutex::new(ControlledChild { child: Some(child), signalled: false }) })
    }

    /// Signal the owned process group on Unix. Returns false if reaped or already signalled.
    pub fn terminate(&self) -> io::Result<bool> {
        let mut state = self.state.lock().unwrap();
        if state.signalled {
            return Ok(false);
        }
        let Some(child) = state.child.as_mut() else { return Ok(false) };
        #[cfg(unix)]
        kill_process_group(child.id())?;
        #[cfg(not(unix))]
        child.kill()?;
        state.signalled = true;
        Ok(true)
    }

    /// Check the leader and reap it if it has exited, without waiting for protocol I/O.
    pub fn try_reap(&self) -> io::Result<bool> {
        let mut state = self.state.lock().unwrap();
        let Some(child) = state.child.as_mut() else { return Ok(true) };
        match child.try_wait() {
            Ok(None) => Ok(false),
            Ok(Some(_)) => {
                state.child = None;
                Ok(true)
            }
            Err(error) if error.kind() != ErrorKind::Interrupted => {
                // A failed ownership check cannot authorize a later group signal.
                state.child = None;
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    fn stop_and_reap(self: &Arc<Self>) {
        let _ = self.terminate();
        if matches!(self.try_reap(), Ok(false)) {
            let control = self.clone();
            // Keep the PID protected until the child can be reaped without blocking its controller.
            std::thread::spawn(move || {
                while matches!(control.try_reap(), Ok(false)) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
        }
    }
}

/// Prepare the files and command before entering the workspace's spawn lock.
pub struct PreparedDescriptionProbe {
    output: ProbeOutput,
    reader: File,
    command: Command,
}

impl PreparedDescriptionProbe {
    pub fn new(exe: &Path, leading_args: &[String], raw_path: &str, extra: &[(String, String)]) -> Result<Self> {
        // A descendant may inherit stdout. A regular file can be read up to the
        // current end without waiting for every writer to close.
        let (output, reader, writer) = ProbeOutput::open()?;
        let mut command = adapter_command(exe, leading_args, raw_path, extra);
        command.stdin(Stdio::piped()).stdout(writer).stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        Ok(Self { output, reader, command })
    }

    /// Start a probe and return its control before sending or waiting for a description.
    pub fn spawn(mut self) -> Result<(DescriptionProbe, Arc<AdapterProcessControl>)> {
        let mut child = self.command.spawn()
            .with_context(|| format!("failed to start adapter {}", self.command.get_program().to_string_lossy()))?;
        let stdin = child.stdin.take().expect("adapter probe uses piped stdin");
        let control = AdapterProcessControl::new(child);
        let probe = DescriptionProbe { _output: self.output, reader: self.reader, stdin, control: control.clone() };
        Ok((probe, control))
    }
}

pub struct DescriptionProbe {
    _output: ProbeOutput,
    reader: File,
    stdin: ChildStdin,
    control: Arc<AdapterProcessControl>,
}

impl DescriptionProbe {
    pub fn describe(&mut self, timeout: Duration) -> Result<SourceDescription> {
        read_description(&mut self.reader, &mut self.stdin, timeout, |inspect| {
            let state = self.control.state.lock().unwrap();
            let child = state.child.as_ref().filter(|_| !state.signalled)
                .context("adapter description probe was stopped")?;
            // Status inspection does not reap the PID. Close out the process
            // group before reaping, including on a normal describe response.
            let pid = child.id();
            drop(state);
            #[cfg(unix)]
            return Ok(inspect && probe_has_exited(pid));
            #[cfg(not(unix))]
            {
                let _ = (inspect, pid);
                self.control.try_reap().map_err(Into::into)
            }
        })
    }
}

impl Drop for DescriptionProbe {
    fn drop(&mut self) {
        self.control.stop_and_reap();
    }
}

impl AdapterProcess {
    pub fn spawn(exe: &Path, leading_args: &[String], raw_path: &str, extra: &[(String, String)]) -> Result<Self> {
        Self::spawn_inner(exe, leading_args, raw_path, extra, false)
    }

    /// Launch a workspace adapter with independent termination control and, on Unix, its own process group.
    pub fn spawn_revocable(
        exe: &Path, leading_args: &[String], raw_path: &str, extra: &[(String, String)],
    ) -> Result<(Self, Arc<AdapterProcessControl>)> {
        let process = Self::spawn_inner(exe, leading_args, raw_path, extra, true)?;
        let AdapterChild::Revocable(control) = &process.child else { unreachable!() };
        let control = control.clone();
        Ok((process, control))
    }

    fn spawn_inner(
        exe: &Path, leading_args: &[String], raw_path: &str, extra: &[(String, String)], revocable: bool,
    ) -> Result<Self> {
        let mut command = adapter_command(exe, leading_args, raw_path, extra);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(unix)]
        if revocable {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn()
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
        let child = if revocable {
            AdapterChild::Revocable(AdapterProcessControl::new(child))
        } else {
            AdapterChild::Direct(child)
        };
        Ok(Self { child, stdin, stdout, stderr_tail })
    }

    fn stderr_summary(&mut self) -> String {
        // Give the reader thread a moment to collect the final lines of a crashing process.
        let _ = self.is_alive();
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
        let PreparedDescriptionProbe { output: _output, mut reader, mut command } =
            PreparedDescriptionProbe::new(exe, leading_args, raw_path, extra)?;
        let mut child = command.spawn()
            .with_context(|| format!("failed to start adapter {}", exe.display()))?;
        let result = child.stdin.take().context("adapter stdin unavailable")
            .and_then(|mut stdin| read_description(&mut reader, &mut stdin, timeout, |inspect| {
                #[cfg(unix)]
                return Ok(inspect && probe_has_exited(child.id()));
                #[cfg(not(unix))]
                {
                    let _ = inspect;
                    Ok(child.try_wait()?.is_some())
                }
            }));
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
        match &mut self.child {
            AdapterChild::Direct(child) => matches!(child.try_wait(), Ok(None)),
            AdapterChild::Revocable(control) => matches!(control.try_reap(), Ok(false)),
        }
    }
}

fn read_description(
    reader: &mut File, stdin: &mut ChildStdin, timeout: Duration, mut exited: impl FnMut(bool) -> Result<bool>,
) -> Result<SourceDescription> {
    let deadline = Instant::now().checked_add(timeout).context("adapter describe timeout is too large")?;
    writeln!(stdin, "{}", serde_json::to_string(&Request::Describe)?)?;
    stdin.flush()?;
    let mut line = Vec::new();
    let mut chunk = [0; 4096];
    let mut inspect_at = Instant::now() + Duration::from_millis(100);
    loop {
        let now = Instant::now();
        let remaining = deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            bail!(DescribeTimeout(timeout));
        }
        let inspect = now >= inspect_at;
        if inspect {
            inspect_at = now + Duration::from_millis(100);
        }
        let exited = exited(inspect)?;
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
    if kill_process_group(child.id()).is_ok() {
        return;
    }
    // Preserve direct-child cleanup on non-Unix or if group signalling fails.
    let _ = child.kill();
}

#[cfg(unix)]
fn kill_process_group(pid: u32) -> io::Result<()> {
    // Only call for a child started with process_group(0), before its PID is reaped.
    let group = i32::try_from(pid).ok().filter(|group| *group > 0)
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "invalid adapter process group ID"))?;
    let status = Command::new("/bin/kill")
        .args(["-KILL", "--", &format!("-{group}")])
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!("could not terminate adapter process group {group}: {status}")));
    }
    Ok(())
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
        match &mut self.child {
            AdapterChild::Direct(child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            AdapterChild::Revocable(control) => control.stop_and_reap(),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn reaped_adapter_never_signals_its_old_group() {
        for summarize_stderr in [false, true] {
            let (mut adapter, control) = AdapterProcess::spawn_revocable(
                Path::new("/bin/sh"), &["-c".into(), "exit 0".into()], ".", &[],
            ).unwrap();
            let pid = control.state.lock().unwrap().child.as_ref().unwrap().id();
            let deadline = Instant::now() + Duration::from_secs(2);
            // Observe exit without waiting here so the tested path does the reaping.
            while !probe_has_exited(pid) {
                assert!(Instant::now() < deadline, "fixture {pid} did not exit");
                std::thread::sleep(Duration::from_millis(10));
            }
            if summarize_stderr {
                adapter.stderr_summary();
            } else {
                assert!(!adapter.is_alive());
            }
            assert!(control.state.lock().unwrap().child.is_none());
            assert!(!control.terminate().unwrap(), "a reaped group must receive no signal");
            drop(adapter);
            assert!(!control.terminate().unwrap());
            println!("reaped PID {pid}: no signal (stderr_summary={summarize_stderr})");
        }
    }
}
