//! Engine-side client: launches an adapter process and talks to it.

use crate::{InstrumentEntry, MembershipRow, ReadRequest, Request, SourceDescription};
use anyhow::{Context, Result, anyhow, bail};
use arrow_array::RecordBatch;
use arrow_ipc::reader::StreamReader;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::collections::VecDeque;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};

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
        let mut cmd = Command::new(exe);
        cmd.args(leading_args).arg("serve").arg("--path").arg(raw_path);
        for (k, v) in extra {
            cmd.arg(format!("--{}", k)).arg(v);
        }
        let mut child = cmd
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
        let v: serde_json::Value = serde_json::from_str(header.trim()).with_context(|| {
            format!(
                "adapter wrote something that is not a protocol message to stdout: {:?}. Adapters must log with eprintln!, never println!",
                header.chars().take(120).collect::<String>()
            )
        })?;
        if v.get("ok").and_then(|b| b.as_bool()) != Some(true) {
            bail!("{}", v.get("error").and_then(|e| e.as_str()).unwrap_or("adapter returned an error"));
        }
        Ok(v)
    }

    fn json<T: serde::de::DeserializeOwned>(&mut self, req: &Request) -> Result<T> {
        let v = self.send(req)?;
        Ok(serde_json::from_value(v.get("result").cloned().unwrap_or_default())?)
    }

    pub fn describe(&mut self) -> Result<SourceDescription> {
        self.json(&Request::Describe)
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

impl Drop for AdapterProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
