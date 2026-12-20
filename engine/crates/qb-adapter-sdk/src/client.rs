//! Engine-side client: launches an adapter process and talks to it.

use crate::{InstrumentEntry, MembershipRow, ReadRequest, Request, SourceDescription};
use anyhow::{Context, Result, anyhow, bail};
use arrow_array::RecordBatch;
use arrow_ipc::reader::StreamReader;
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::VecDeque;
use std::fmt;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::sync::mpsc;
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
    io: Option<ProtocolIo>,
    init: Map<String, Value>,
    redactor: Arc<CredentialRedactor>,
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
        kill_process_group(child.id()).or_else(|error| child.kill().map_err(|_| error))?;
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
        let deadline = Instant::now() + Duration::from_millis(200);
        while self.reap_pending() {
            if Instant::now() >= deadline {
                let control = self.clone();
                // Keep ownership until the kernel reports exit, even if it is unusually slow.
                std::thread::spawn(move || {
                    while control.reap_pending() {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                });
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn reap_pending(&self) -> bool {
        match self.try_reap() {
            Ok(reaped) => !reaped,
            Err(error) => error.kind() == ErrorKind::Interrupted,
        }
    }
}

/// The adapter did not acknowledge its stdin credential initialization.
#[derive(Debug)]
pub struct CredentialInitError;

impl fmt::Display for CredentialInitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("适配器不支持凭据初始化，请升级 qb-adapter-sdk / quant_bench SDK")
    }
}

impl std::error::Error for CredentialInitError {}

struct ProtocolIo {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

#[derive(Serialize)]
struct InitRequest {
    op: &'static str,
    args: Map<String, Value>,
}

impl ProtocolIo {
    fn exchange(&mut self, request: &impl Serialize) -> Result<Option<Vec<u8>>> {
        let mut line = serde_json::to_vec(request)?;
        line.push(b'\n');
        self.stdin.write_all(&line)?;
        self.stdin.flush()?;
        let mut header = Vec::new();
        if self.stdout.read_until(b'\n', &mut header)? == 0 || !header.ends_with(b"\n") {
            return Ok(None);
        }
        Ok(Some(header))
    }
}

/// Prepare the command before entering the workspace's spawn lock.
pub struct PreparedDescriptionProbe {
    command: Command,
    init: Map<String, Value>,
}

impl PreparedDescriptionProbe {
    pub fn new(exe: &Path, leading_args: &[String], raw_path: &str, extra: &[(String, String)]) -> Result<Self> {
        Ok(Self { command: adapter_command(exe, leading_args, raw_path, extra), init: Map::new() })
    }

    pub fn with_credentials(mut self, init: Map<String, Value>) -> Self {
        self.init = init;
        self
    }

    /// Start a probe and return its control before sending any requests.
    pub fn spawn(self) -> Result<(DescriptionProbe, Arc<AdapterProcessControl>)> {
        let (process, control) = AdapterProcess::spawn_controlled(self.command, self.init)?;
        Ok((DescriptionProbe(process), control))
    }
}

pub struct DescriptionProbe(AdapterProcess);

impl DescriptionProbe {
    pub fn describe(&mut self, timeout: Duration) -> Result<SourceDescription> {
        self.0.initialize(timeout)?;
        let result = self.0.exchange_with_timeout(Request::Describe, timeout);
        let response = self.0.protocol_response(result)?;
        self.0.decode(response)
    }
}

impl AdapterProcess {
    pub fn spawn(exe: &Path, leading_args: &[String], raw_path: &str, extra: &[(String, String)]) -> Result<Self> {
        Self::spawn_with_credentials(exe, leading_args, raw_path, extra, Map::new())
    }

    pub fn spawn_with_credentials(
        exe: &Path, leading_args: &[String], raw_path: &str, extra: &[(String, String)], init: Map<String, Value>,
    ) -> Result<Self> {
        let controlled = !init.is_empty();
        Self::spawn_inner(adapter_command(exe, leading_args, raw_path, extra), init, controlled)
    }

    /// Launch a workspace adapter with independent termination control and, on Unix, its own process group.
    pub fn spawn_revocable(
        exe: &Path, leading_args: &[String], raw_path: &str, extra: &[(String, String)],
    ) -> Result<(Self, Arc<AdapterProcessControl>)> {
        Self::spawn_revocable_with_credentials(exe, leading_args, raw_path, extra, Map::new())
    }

    pub fn spawn_revocable_with_credentials(
        exe: &Path, leading_args: &[String], raw_path: &str, extra: &[(String, String)], init: Map<String, Value>,
    ) -> Result<(Self, Arc<AdapterProcessControl>)> {
        Self::spawn_controlled(adapter_command(exe, leading_args, raw_path, extra), init)
    }

    fn spawn_controlled(command: Command, init: Map<String, Value>) -> Result<(Self, Arc<AdapterProcessControl>)> {
        let process = Self::spawn_inner(command, init, true)?;
        let AdapterChild::Revocable(control) = &process.child else { unreachable!() };
        let control = control.clone();
        Ok((process, control))
    }

    fn spawn_inner(mut command: Command, init: Map<String, Value>, controlled: bool) -> Result<Self> {
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(unix)]
        if controlled {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn()
            .with_context(|| format!("failed to start adapter {}", command.get_program().to_string_lossy()))?;
        let stdin = child.stdin.take().expect("adapter uses piped stdin");
        let stdout = BufReader::new(child.stdout.take().expect("adapter uses piped stdout"));
        let stderr = child.stderr.take().expect("adapter uses piped stderr");
        let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
        let redactor = Arc::new(CredentialRedactor::new(&init));
        let name = Path::new(command.get_program()).file_name()
            .map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let tail = stderr_tail.clone();
        let filter = redactor.clone();
        std::thread::spawn(move || drain_stderr(stderr, &name, &filter, &tail));
        let child = if controlled {
            AdapterChild::Revocable(AdapterProcessControl::new(child))
        } else {
            AdapterChild::Direct(child)
        };
        Ok(Self { child, io: Some(ProtocolIo { stdin, stdout }), init, redactor, stderr_tail })
    }

    /// Complete init before the first request. The deadline covers writes as well as reads.
    pub fn initialize(&mut self, timeout: Duration) -> Result<()> {
        if self.init.is_empty() {
            return Ok(());
        }
        let request = InitRequest { op: "init", args: std::mem::take(&mut self.init) };
        let acknowledged = self.exchange_with_timeout(request, timeout).ok().flatten()
            .and_then(|header| serde_json::from_slice::<Value>(&header).ok())
            .is_some_and(|value| value["ok"] == true && value["result"]["init"] == true);
        if !acknowledged {
            self.io = None;
            self.stop();
            bail!(CredentialInitError);
        }
        Ok(())
    }

    fn exchange_with_timeout(
        &mut self, request: impl Serialize + Send + 'static, timeout: Duration,
    ) -> Result<Option<Vec<u8>>> {
        let mut io = self.io.take().context("adapter protocol connection unavailable")?;
        let (send, recv) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let result = io.exchange(&request);
            let _ = send.send((io, result));
        });
        match recv.recv_timeout(timeout) {
            Ok((io, result)) => {
                self.io = Some(io);
                result
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.stop();
                Err(DescribeTimeout(timeout).into())
            }
            Err(error) => Err(error.into()),
        }
    }

    fn stop(&mut self) {
        match &mut self.child {
            AdapterChild::Direct(child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            AdapterChild::Revocable(control) => control.stop_and_reap(),
        }
    }

    fn stderr_summary(&mut self) -> String {
        // Give the reader thread a moment to collect the final lines of a crashing process.
        // Keep ownership of a credential process's group until termination, even if its leader exited.
        std::thread::sleep(Duration::from_millis(50));
        let t = self.stderr_tail.lock().unwrap();
        if t.is_empty() { "no stderr output".to_string() } else { t.iter().cloned().collect::<Vec<_>>().join(" | ") }
    }

    fn protocol_response(&mut self, result: Result<Option<Vec<u8>>>) -> Result<Value> {
        let header = match result {
            Ok(Some(header)) => header,
            Ok(None) => {
                self.stop();
                bail!("adapter exited unexpectedly: {}", self.stderr_summary());
            }
            Err(error) if error.is::<DescribeTimeout>() => return Err(error),
            Err(error) => {
                self.stop();
                bail!("adapter exited unexpectedly: {}; {}", error, self.stderr_summary());
            }
        };
        response(&header, &self.redactor)
    }

    fn send(&mut self, req: &Request) -> Result<Value> {
        self.initialize(Duration::from_secs(5))?;
        let result = self.io.as_mut().context("adapter protocol connection unavailable")?
            .exchange(req);
        self.protocol_response(result)
    }

    fn decode<T: serde::de::DeserializeOwned>(&self, response: Value) -> Result<T> {
        serde_json::from_value(response.get("result").cloned().unwrap_or_default())
            .map_err(|error| anyhow!("{}", self.redactor.clean(error.to_string().as_bytes())))
    }

    fn json<T: serde::de::DeserializeOwned>(&mut self, req: &Request) -> Result<T> {
        let response = self.send(req)?;
        self.decode(response)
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
        PreparedDescriptionProbe::new(exe, leading_args, raw_path, extra)?.spawn()?.0.describe(timeout)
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
        let redactor = &self.redactor;
        let sanitize = |error: arrow_schema::ArrowError| anyhow!("{}", redactor.clean(error.to_string().as_bytes()));
        let io = self.io.as_mut().context("adapter protocol connection unavailable")?;
        let reader = StreamReader::try_new(&mut io.stdout, None).map_err(sanitize)?;
        reader.map(|batch| batch.map_err(sanitize)).collect()
    }

    pub fn is_alive(&mut self) -> bool {
        match &mut self.child {
            AdapterChild::Direct(child) => matches!(child.try_wait(), Ok(None)),
            AdapterChild::Revocable(control) => matches!(control.try_reap(), Ok(false)),
        }
    }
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

fn response(header: &[u8], redactor: &CredentialRedactor) -> Result<Value> {
    let value: Value = serde_json::from_slice(header.trim_ascii()).map_err(|_| {
        let sample: String = redactor.clean_echo(header).chars().take(120).collect();
        anyhow!("adapter wrote something that is not a protocol message to stdout: {sample:?}. Adapters must log with eprintln!, never println!")
    })?;
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        let error = value.get("error").and_then(Value::as_str).unwrap_or("adapter returned an error");
        bail!("{}", redactor.clean(error.as_bytes()));
    }
    Ok(value)
}

const WITHHELD: &str = "stderr withheld: credential shorter than 4 bytes";
const REDACTED: &[u8] = b"<redacted>";
const STDERR_LINE_LIMIT: usize = 8 * 1024;

pub struct CredentialRedactor {
    withhold: bool,
    secrets: Vec<Vec<u8>>,
    echo_secrets: Vec<Vec<u8>>,
}

impl CredentialRedactor {
    pub fn new(init: &Map<String, Value>) -> Self {
        fn collect(value: &Value, secrets: &mut Vec<Vec<u8>>) {
            match value {
                Value::String(secret) => secrets.push(secret.as_bytes().to_vec()),
                Value::Number(secret) => secrets.push(secret.to_string().into_bytes()),
                Value::Array(items) => items.iter().for_each(|item| collect(item, secrets)),
                Value::Object(fields) => fields.values().for_each(|item| collect(item, secrets)),
                _ => {}
            }
        }
        fn longest_first(secrets: &mut Vec<Vec<u8>>) {
            secrets.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
            secrets.dedup();
        }
        let mut secrets = Vec::new();
        init.values().for_each(|value| collect(value, &mut secrets));
        let withhold = secrets.iter().any(|secret| secret.len() < 4);
        let mut echo_secrets = secrets.clone();
        for secret in &secrets {
            let encoded = serde_json::to_string(&str::from_utf8(secret).expect("JSON string")).unwrap();
            echo_secrets.push(encoded.as_bytes()[1..encoded.len() - 1].to_vec());
        }
        longest_first(&mut secrets);
        longest_first(&mut echo_secrets);
        Self { withhold, secrets, echo_secrets }
    }

    pub fn clean(&self, bytes: &[u8]) -> String {
        self.clean_with(bytes, &self.echo_secrets)
    }

    fn clean_echo(&self, bytes: &[u8]) -> String {
        // A malformed protocol line may show a fragment of a multiline secret.
        if self.secrets.iter().any(|secret| secret.contains(&b'\n')) {
            return "<redacted>".into();
        }
        self.clean(bytes)
    }

    fn clean_with(&self, bytes: &[u8], secrets: &[Vec<u8>]) -> String {
        if self.withhold {
            return "<redacted>".into();
        }
        let mut output = Vec::new();
        scrub_prefix(bytes, bytes.len(), secrets, &mut output);
        String::from_utf8_lossy(&output).into_owned()
    }
}

/// Match the longest complete secret at each position. The caller may retain an
/// undecidable suffix for the next read, including a match spanning a newline.
fn scrub_prefix(bytes: &[u8], through: usize, secrets: &[Vec<u8>], output: &mut Vec<u8>) -> usize {
    let mut cursor = 0;
    while cursor < through {
        if let Some(secret) = secrets.iter().find(|secret| bytes[cursor..].starts_with(secret)) {
            output.extend_from_slice(REDACTED);
            cursor += secret.len();
        } else {
            output.push(bytes[cursor]);
            cursor += 1;
        }
    }
    cursor
}

fn drain_stderr(
    mut stderr: impl Read, name: &str, redactor: &CredentialRedactor, tail: &Mutex<VecDeque<String>>,
) {
    let record = |line: String| {
        eprintln!("[adapter {name}] {line}");
        let mut tail = tail.lock().unwrap();
        if tail.len() >= 20 {
            tail.pop_front();
        }
        tail.push_back(line);
    };
    if redactor.withhold {
        record(WITHHELD.into());
        let _ = io::copy(&mut stderr, &mut io::sink());
        return;
    }

    let overlap = redactor.secrets.first().map_or(0, |secret| secret.len() - 1);
    let mut pending = Vec::new();
    let mut filtered = Vec::new();
    let mut line = Vec::new();
    let mut discarded = false;
    let mut chunk = [0; 4096];
    loop {
        let count = match stderr.read(&mut chunk) {
            Ok(count) => count,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => 0,
        };
        pending.extend_from_slice(&chunk[..count]);
        let through = if count == 0 { pending.len() } else { pending.len().saturating_sub(overlap) };
        filtered.clear();
        let consumed = scrub_prefix(&pending, through, &redactor.secrets, &mut filtered);
        pending.drain(..consumed);
        for &byte in &filtered {
            if byte == b'\n' {
                if !discarded {
                    record(String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(&line)).into_owned());
                }
                line.clear();
                discarded = false;
            } else if line.len() == STDERR_LINE_LIMIT {
                // Discard the whole truncated line, including its suffix up through the next newline.
                line.clear();
                discarded = true;
            } else if !discarded {
                line.push(byte);
            }
        }
        if count == 0 {
            if !line.is_empty() && !discarded {
                record(String::from_utf8_lossy(&line).into_owned());
            }
            break;
        }
    }
}

impl Drop for AdapterProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(all(test, unix))]
fn probe_has_exited(pid: u32) -> bool {
    Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|output| output.status.success() && output.stdout.trim_ascii().starts_with(b"Z"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn init_timeout_reaps_the_owned_process_after_a_blocked_write_or_read() {
        for adapter_reads_init in [false, true] {
            let mut command = Command::new("/bin/sh");
            let script = if adapter_reads_init {
                "IFS= read -r request; exec /bin/sleep 30"
            } else {
                "exec /bin/sleep 30"
            };
            command.args(["-c", script]);
            let length = if adapter_reads_init { 32 } else { 1024 * 1024 };
            let init = [("api_key".into(), Value::String("x".repeat(length)))].into_iter().collect();
            let (mut adapter, control) = AdapterProcess::spawn_controlled(command, init).unwrap();
            let pid = control.state.lock().unwrap().child.as_ref().unwrap().id();
            let error = adapter.initialize(Duration::from_millis(200)).unwrap_err();
            assert!(error.is::<CredentialInitError>());
            assert!(control.try_reap().unwrap());
            let status = Command::new("/bin/ps")
                .args(["-o", "pid=", "-p", &pid.to_string()])
                .output().unwrap();
            assert!(!status.status.success(), "timed-out adapter PID {pid} is still present");
        }
    }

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
            }
            assert!(!adapter.is_alive());
            assert!(control.state.lock().unwrap().child.is_none());
            assert!(!control.terminate().unwrap(), "a reaped group must receive no signal");
            drop(adapter);
            assert!(!control.terminate().unwrap());
            println!("reaped PID {pid}: no signal (stderr_summary={summarize_stderr})");
        }
    }
}
