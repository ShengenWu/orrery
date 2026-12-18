//! Unix subprocess transport. The worker runs in its own process group.

use crate::protocol::*;
use arrow_array::RecordBatch;
use arrow_ipc::writer::StreamWriter;
use arrow_schema::{ArrowError, SchemaRef};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::{net::UnixStream, process::CommandExt};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const STDERR_CAPACITY: usize = 64 * 1024;
const MAX_STDOUT_LINE: usize = 16 * 1024 * 1024;
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(5);
const DRAIN_GRACE: Duration = Duration::from_millis(25);

#[derive(Debug, Clone)]
pub struct HostConfig {
    pub command: Vec<String>,
    pub working_dir: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub env_clear: bool,
    pub stderr_capacity: usize,
    pub handshake_timeout: Duration,
    pub step_timeout: Duration,
    pub has_rebalance_config: bool,
}

impl HostConfig {
    pub fn new(command: Vec<String>) -> Self {
        let timeout = Duration::from_secs(DEFAULT_TIMEOUT_SECS);
        Self {
            command,
            working_dir: None,
            env: BTreeMap::new(),
            env_clear: false,
            stderr_capacity: STDERR_CAPACITY,
            handshake_timeout: timeout,
            step_timeout: timeout,
            has_rebalance_config: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostStage {
    Handshake,
    Step,
    End,
}

#[derive(Debug)]
pub enum HostError {
    Timeout {
        stage: HostStage,
        timeout: Duration,
        stderr_tail: String,
    },
    Crashed {
        exit_code: Option<i32>,
        stderr_tail: String,
    },
    Protocol {
        message: String,
        stderr_tail: String,
    },
    WorkerError {
        message: String,
        stderr_tail: String,
    },
    Io(io::Error),
}

impl HostError {
    fn protocol(message: impl Into<String>) -> Self {
        Self::Protocol {
            message: message.into(),
            stderr_tail: String::new(),
        }
    }
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout { stage, timeout, .. } => {
                write!(f, "strategy {stage:?} timed out after {timeout:?}")
            }
            Self::Crashed { exit_code, .. } => write!(
                f,
                "strategy process exited unexpectedly (code {exit_code:?})"
            ),
            Self::Protocol { message, .. } => write!(f, "strategy protocol error: {message}"),
            Self::WorkerError { message, .. } => write!(f, "strategy reported an error: {message}"),
            Self::Io(error) => write!(f, "strategy I/O error: {error}"),
        }
    }
}

impl std::error::Error for HostError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for HostError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

type Result<T> = std::result::Result<T, HostError>;

pub struct StrategyHost {
    config: HostConfig,
    process: WorkerProcess,
    capability: Option<StrategyCapability>,
    known_symbols: BTreeSet<String>,
    last_pushed_bar: Option<usize>,
}

impl StrategyHost {
    pub fn spawn(config: HostConfig) -> Result<Self> {
        let (program, args) = config
            .command
            .split_first()
            .filter(|(program, _)| !program.is_empty())
            .ok_or_else(|| HostError::protocol("command must specify an executable"))?;
        let mut command = Command::new(program);
        if config.env_clear {
            command.env_clear();
        }
        command.args(args).envs(&config.env);
        if let Some(working_dir) = &config.working_dir {
            command.current_dir(working_dir);
        }
        Ok(Self {
            process: WorkerProcess::spawn(command, config.stderr_capacity)?,
            config,
            capability: None,
            known_symbols: BTreeSet::new(),
            last_pushed_bar: None,
        })
    }

    pub fn stderr_tail(&self) -> String {
        self.process.stderr_tail()
    }

    pub fn handshake(&mut self, msg: &Handshake) -> Result<HandshakeAck> {
        self.with_cleanup_on_error(|host| {
            if host.capability.is_some() {
                return Err(HostError::protocol("handshake was already completed"));
            }
            let deadline = Deadline::new(HostStage::Handshake, host.config.handshake_timeout);
            validate_params(&msg.params).map_err(|error| HostError::protocol(error.to_string()))?;
            check_version(msg.protocol_version)?;
            let WorkerMessage::HandshakeAck(ack) =
                host.exchange(HostMessage::Handshake(msg.clone()), None, &deadline)?
            else {
                return Err(HostError::protocol("expected handshake_ack"));
            };
            check_version(ack.protocol_version)?;
            host.capability = Some(ack.capability);
            host.known_symbols = msg.symbols.iter().cloned().collect();
            Ok(ack)
        })
    }

    pub fn step(
        &mut self,
        header: &BarHeader,
        schema: &SchemaRef,
        batches: &[RecordBatch],
    ) -> Result<StepDecision> {
        self.with_cleanup_on_error(|host| {
            let deadline = Deadline::new(HostStage::Step, host.config.step_timeout);
            let capability = host
                .capability
                .ok_or_else(|| HostError::protocol("step requires a handshake"))?;
            let [first, last] = header.bar_range;
            if first > last {
                return Err(HostError::protocol("bar_range start exceeds its end"));
            }
            let stream = if header.stream {
                if last != header.bar_index {
                    return Err(HostError::protocol("bar_range must end at bar_index"));
                }
                if let Some(previous) = host.last_pushed_bar {
                    if previous.checked_add(1) != Some(first) {
                        return Err(HostError::protocol(format!(
                            "non-contiguous bar stream: previous end {previous}, new start {first}"
                        )));
                    }
                }
                if batches.iter().any(|batch| &batch.schema() != schema) {
                    return Err(HostError::protocol(
                        "record batch schema differs from the bar stream schema",
                    ));
                }
                Some(BarStream {
                    schema: schema.clone(),
                    batches: batches.to_vec(),
                })
            } else {
                if !batches.is_empty() {
                    return Err(HostError::protocol("record batches require stream=true"));
                }
                None
            };

            let decision =
                match host.exchange(HostMessage::Bar(header.clone()), stream, &deadline)? {
                    WorkerMessage::TargetWeights {
                        weights,
                        reasons,
                        next_wakeup_bars,
                    } => StepDecision::TargetWeights {
                        weights,
                        reasons,
                        next_wakeup_bars,
                    },
                    WorkerMessage::Orders {
                        orders,
                        next_wakeup_bars,
                    } => StepDecision::Orders {
                        orders,
                        next_wakeup_bars,
                    },
                    _ => return Err(HostError::protocol("expected target_weights or orders")),
                };
            validate_decision(
                &decision,
                capability,
                &host.known_symbols,
                host.config.has_rebalance_config,
            )
            .map_err(|error| HostError::protocol(error.to_string()))?;
            if header.stream {
                host.last_pushed_bar = Some(last);
            }
            Ok(decision)
        })
    }

    pub fn end(mut self, msg: &End) -> Result<EndAck> {
        self.with_cleanup_on_error(|host| {
            let deadline = Deadline::new(HostStage::End, host.config.step_timeout);
            let WorkerMessage::EndAck(ack) =
                host.exchange(HostMessage::End(msg.clone()), None, &deadline)?
            else {
                return Err(HostError::protocol("expected end_ack"));
            };
            let _ = host.process.stdin.shutdown(Shutdown::Write);
            loop {
                let remaining = deadline.remaining()?;
                if host.process.has_exited()? {
                    break;
                }
                thread::sleep(remaining.min(EXIT_POLL_INTERVAL));
            }
            let status = host
                .process
                .cleanup()?
                .ok_or_else(|| io::Error::other("missing strategy exit status"))?;
            if !status.success() {
                return Err(host.crashed(Some(status)));
            }
            Ok(ack)
        })
    }

    fn with_cleanup_on_error<T>(&mut self, run: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let mut outcome = run(self);
        if let Err(error) = &mut outcome {
            let _ = self.process.cleanup();
            match error {
                HostError::Timeout { stderr_tail, .. }
                | HostError::Crashed { stderr_tail, .. }
                | HostError::Protocol { stderr_tail, .. }
                | HostError::WorkerError { stderr_tail, .. } => *stderr_tail = self.stderr_tail(),
                HostError::Io(_) => {}
            }
        }
        outcome
    }

    fn crashed(&mut self, status: Option<ExitStatus>) -> HostError {
        let status = status.or_else(|| self.process.cleanup().ok().flatten());
        HostError::Crashed {
            exit_code: status.and_then(|status| status.code()),
            stderr_tail: String::new(),
        }
    }

    fn exchange(
        &mut self,
        message: HostMessage,
        stream: Option<BarStream>,
        deadline: &Deadline,
    ) -> Result<WorkerMessage> {
        deadline.remaining()?;
        let requests = self
            .process
            .requests
            .as_ref()
            .ok_or_else(closed_transport)?;
        let (written, write_result) = mpsc::sync_channel(1);
        requests
            .try_send(Request {
                message,
                stream,
                written,
            })
            .map_err(|_| closed_transport())?;
        let written = deadline.receive(&write_result);
        if self.process.stdout_too_long.load(Ordering::Acquire) {
            return Err(oversized_response());
        }
        match written? {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                ) =>
            {
                return Err(self.crashed(None));
            }
            Err(error) => return Err(error.into()),
        }

        let responses = self
            .process
            .responses
            .as_ref()
            .ok_or_else(closed_transport)?;
        let line = deadline.receive(responses)??;
        if line.len() > MAX_STDOUT_LINE {
            return Err(oversized_response());
        }
        if line.is_empty() {
            return Err(self.crashed(None));
        }
        if !line.ends_with(b"\n") {
            return Err(HostError::protocol("response must end with a newline"));
        }
        let response = serde_json::from_slice(&line)
            .map_err(|error| HostError::protocol(error.to_string()))?;
        if let WorkerMessage::Error { error } = response {
            return Err(HostError::WorkerError {
                message: error,
                stderr_tail: String::new(),
            });
        }
        Ok(response)
    }
}

fn oversized_response() -> HostError {
    HostError::protocol("strategy stdout response exceeds 16 MiB")
}

fn check_version(version: u32) -> Result<()> {
    if version != PROTOCOL_VERSION {
        return Err(HostError::protocol(format!(
            "protocol version {version} differs from {PROTOCOL_VERSION}"
        )));
    }
    Ok(())
}

fn closed_transport() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "strategy transport is closed")
}

struct Deadline {
    stage: HostStage,
    timeout: Duration,
    start: Instant,
}

impl Deadline {
    fn new(stage: HostStage, timeout: Duration) -> Self {
        Self {
            stage,
            timeout,
            start: Instant::now(),
        }
    }

    fn timeout_error(&self) -> HostError {
        HostError::Timeout {
            stage: self.stage,
            timeout: self.timeout,
            stderr_tail: String::new(),
        }
    }

    fn remaining(&self) -> Result<Duration> {
        let remaining = self.timeout.saturating_sub(self.start.elapsed());
        if remaining.is_zero() {
            Err(self.timeout_error())
        } else {
            Ok(remaining)
        }
    }

    fn receive<T>(&self, receiver: &mpsc::Receiver<T>) -> Result<T> {
        match receiver.recv_timeout(self.remaining()?) {
            Ok(value) => Ok(value),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(self.timeout_error()),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(closed_transport().into()),
        }
    }
}

struct BarStream {
    schema: SchemaRef,
    batches: Vec<RecordBatch>,
}

struct Request {
    message: HostMessage,
    stream: Option<BarStream>,
    written: mpsc::SyncSender<io::Result<()>>,
}

struct WorkerProcess {
    child: Option<Child>,
    group: Arc<Mutex<Option<u32>>>,
    stdout_too_long: Arc<AtomicBool>,
    stdin: UnixStream,
    stdout: UnixStream,
    stderr: UnixStream,
    requests: Option<mpsc::SyncSender<Request>>,
    responses: Option<mpsc::Receiver<io::Result<Vec<u8>>>>,
    writer: Option<JoinHandle<()>>,
    stdout_reader: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<()>>,
    stderr_tail: Arc<Mutex<VecDeque<u8>>>,
}

impl WorkerProcess {
    fn spawn(mut command: Command, stderr_capacity: usize) -> io::Result<Self> {
        // Socket pairs supply ordinary blocking stdio to the worker, with a shutdown
        // handle on the host side to interrupt I/O even when another process holds a descriptor.
        let (stdin, child_stdin) = UnixStream::pair()?;
        let (stdout, child_stdout) = UnixStream::pair()?;
        let (stderr, child_stderr) = UnixStream::pair()?;
        let child = command
            .process_group(0)
            .stdin(Stdio::from(OwnedFd::from(child_stdin)))
            .stdout(Stdio::from(OwnedFd::from(child_stdout)))
            .stderr(Stdio::from(OwnedFd::from(child_stderr)))
            .spawn()?;
        drop(command);

        let (send_request, receive_request) = mpsc::sync_channel::<Request>(1);
        let (send_response, receive_response) = mpsc::sync_channel(1);
        let mut process = Self {
            group: Arc::new(Mutex::new(Some(child.id()))),
            stdout_too_long: Arc::new(AtomicBool::new(false)),
            child: Some(child),
            stdin,
            stdout,
            stderr,
            requests: Some(send_request),
            responses: Some(receive_response),
            writer: None,
            stdout_reader: None,
            stderr_reader: None,
            stderr_tail: Arc::new(Mutex::new(VecDeque::new())),
        };

        let stdin = process.stdin.try_clone()?;
        process.writer = Some(thread::Builder::new().name("strategy-stdin".into()).spawn(
            move || {
                let mut stdin = BufWriter::new(stdin);
                for request in receive_request {
                    let result = write_request(&mut stdin, &request);
                    let failed = result.is_err();
                    if request.written.send(result).is_err() || failed {
                        break;
                    }
                }
            },
        )?);
        let stdout = process.stdout.try_clone()?;
        let group = Arc::clone(&process.group);
        let stdout_too_long = Arc::clone(&process.stdout_too_long);
        process.stdout_reader = Some(
            thread::Builder::new()
                .name("strategy-stdout".into())
                .spawn(move || {
                    let mut stdout = BufReader::new(stdout);
                    loop {
                        let mut line = Vec::new();
                        let result = (&mut stdout)
                            .take((MAX_STDOUT_LINE + 1) as u64)
                            .read_until(b'\n', &mut line);
                        let oversized = line.len() > MAX_STDOUT_LINE;
                        if oversized {
                            stdout_too_long.store(true, Ordering::Release);
                            // Signal while the leader PID is still reserved, even if the
                            // host is blocked sending an Arrow stream to the worker.
                            if let Some(pid) = *group.lock().unwrap() {
                                kill_group(pid);
                            }
                        }
                        let done = oversized || !matches!(result, Ok(count) if count > 0);
                        if send_response.send(result.map(|_| line)).is_err() || done {
                            break;
                        }
                    }
                })?,
        );
        let stderr = process.stderr.try_clone()?;
        let stderr_tail = Arc::clone(&process.stderr_tail);
        process.stderr_reader = Some(
            thread::Builder::new()
                .name("strategy-stderr".into())
                .spawn(move || drain_stderr(stderr, &stderr_tail, stderr_capacity))?,
        );
        Ok(process)
    }

    fn stderr_tail(&self) -> String {
        let tail: Vec<_> = self.stderr_tail.lock().unwrap().iter().copied().collect();
        String::from_utf8_lossy(&tail).into_owned()
    }

    fn has_exited(&self) -> io::Result<bool> {
        // Leave the group leader unreaped until after the final group signal. Its
        // reserved PID prevents the group ID from being reused in the meantime.
        let child = self.child.as_ref().ok_or_else(closed_transport)?;
        let output = Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", &child.id().to_string()])
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "could not inspect strategy exit: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        Ok(output.stdout.trim_ascii().starts_with(b"Z"))
    }

    fn cleanup(&mut self) -> io::Result<Option<ExitStatus>> {
        let Some(mut child) = self.child.take() else {
            return Ok(None);
        };
        let status = {
            let mut group = self.group.lock().unwrap();
            if !kill_group(child.id()) {
                let _ = child.kill();
            }
            let status = child.wait();
            *group = None;
            status
        };

        self.requests.take();
        self.responses.take();
        let _ = self.stdin.shutdown(Shutdown::Both);
        let _ = self.stdout.shutdown(Shutdown::Both);
        if let Some(reader) = self.stdout_reader.take() {
            let _ = reader.join();
        }
        if let Some(reader) = self.stderr_reader.take() {
            wait_briefly(&reader);
            let _ = self.stderr.shutdown(Shutdown::Both);
            let _ = reader.join();
        }
        if let Some(writer) = self.writer.take() {
            wait_briefly(&writer);
            // A batch may still be encoding in memory. The write endpoint is already
            // shut down, so the thread will stop at the next write without touching the child.
            if writer.is_finished() {
                let _ = writer.join();
            }
        }
        status.map(Some)
    }
}

fn kill_group(pid: u32) -> bool {
    Command::new("/bin/kill")
        .args(["-KILL", "--", &format!("-{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

fn wait_briefly(thread: &JoinHandle<()>) {
    let start = Instant::now();
    while !thread.is_finished() && start.elapsed() < DRAIN_GRACE {
        thread::sleep(Duration::from_millis(1));
    }
}

fn drain_stderr(mut stderr: UnixStream, tail: &Mutex<VecDeque<u8>>, capacity: usize) {
    let mut buffer = [0; 8192];
    loop {
        let count = match stderr.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let mut tail = tail.lock().unwrap();
        let chunk = &buffer[count.saturating_sub(capacity)..count];
        let excess = (tail.len() + chunk.len()).saturating_sub(capacity);
        tail.drain(..excess);
        tail.extend(chunk);
    }
}

fn write_request(output: &mut impl Write, request: &Request) -> io::Result<()> {
    serde_json::to_writer(&mut *output, &request.message).map_err(io::Error::from)?;
    output.write_all(b"\n")?;
    if let Some(stream) = &request.stream {
        (|| {
            let mut writer = StreamWriter::try_new(&mut *output, &stream.schema)?;
            for batch in &stream.batches {
                writer.write(batch)?;
            }
            writer.finish()
        })()
        .map_err(|error| match error {
            ArrowError::IoError(_, error) => error,
            error => io::Error::other(error),
        })?;
    }
    output.flush()
}
