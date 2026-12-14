use crate::{
    executor::{CleanupState, ExecutionError, ProcessReport, StopMethod},
    platform::Boundary,
};
use std::{
    io,
    process::{ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};

pub(crate) const MAX_FRAME: usize = 1_048_576;
pub(crate) const MAX_OUTPUT: usize = 10_485_760;
const REAP_POLL: Duration = Duration::from_millis(10);

#[cfg(test)]
mod stop_trace;
#[cfg(test)]
pub(crate) use stop_trace::StopTrace;
#[cfg(test)]
use stop_trace::{Event, Operation, Status};

struct Output {
    limit: usize,
    stdout: AtomicUsize,
    stderr: AtomicUsize,
    total: AtomicUsize,
    fault: watch::Sender<Option<ExecutionError>>,
}

impl Output {
    fn charge(&self, counter: &AtomicUsize, bytes: usize) -> Result<(), ExecutionError> {
        counter.fetch_add(bytes, Ordering::Relaxed);
        let previous = self.total.fetch_add(bytes, Ordering::Relaxed);
        if previous + bytes > self.limit {
            self.fail(ExecutionError::OutputLimit);
            return Err(ExecutionError::OutputLimit);
        }
        Ok(())
    }

    fn fail(&self, error: ExecutionError) {
        self.fault.send_if_modified(|fault| {
            if fault.is_some() {
                return false;
            }
            *fault = Some(error);
            true
        });
    }
}

pub(crate) struct Process {
    child: Child,
    boundary: Boundary,
    stdin: Option<ChildStdin>,
    frames: mpsc::Receiver<Result<Vec<u8>, ExecutionError>>,
    readers: [JoinHandle<()>; 2],
    output: Arc<Output>,
    fault: watch::Receiver<Option<ExecutionError>>,
    report: ProcessReport,
    #[cfg(test)]
    pub(crate) stop_trace: Option<Box<StopTrace>>,
}

impl Process {
    pub(crate) fn spawn(command: &mut Command, limit: usize) -> Result<Self, ExecutionError> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let (mut child, boundary) = Boundary::spawn(command).map_err(|error| {
            if error.kind() == io::ErrorKind::Unsupported {
                ExecutionError::UnsupportedPlatform
            } else {
                ExecutionError::LaunchFailed
            }
        })?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let (fault_sender, fault) = watch::channel(None);
        let output = Arc::new(Output {
            limit,
            stdout: AtomicUsize::new(0),
            stderr: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
            fault: fault_sender,
        });
        let (sender, frames) = mpsc::channel(4);
        let stdout_reader = tokio::spawn({
            let output = output.clone();
            async move {
                let mut reader = BufReader::new(stdout);
                loop {
                    let frame = read_frame(&mut reader, &output).await;
                    let done = frame.is_err();
                    if sender.send(frame).await.is_err() || done {
                        break;
                    }
                }
                // After an error, keep draining until the supervisor closes the process.
                drain(&mut reader, &output, &output.stdout).await;
            }
        });
        let stderr_reader = tokio::spawn({
            let output = output.clone();
            async move { drain(&mut stderr, &output, &output.stderr).await }
        });
        Ok(Self {
            child,
            stdin: Some(stdin),
            report: ProcessReport {
                isolation_id: Some(boundary.id()),
                ..ProcessReport::default()
            },
            boundary,
            frames,
            readers: [stdout_reader, stderr_reader],
            output,
            fault,
            #[cfg(test)]
            stop_trace: std::env::var_os("BRIDGE_TEST_STOP_TRACE")
                .is_some()
                .then(|| Box::new(StopTrace::new())),
        })
    }

    pub(crate) async fn send(&mut self, frame: &[u8]) -> Result<(), ExecutionError> {
        if frame.len() > MAX_FRAME {
            return Err(ExecutionError::OutputLimit);
        }
        let stdin = self.stdin.as_mut().ok_or(ExecutionError::Disconnected)?;
        stdin
            .write_all(frame)
            .await
            .map_err(|_| ExecutionError::Disconnected)
    }

    pub(crate) async fn receive(&mut self) -> Result<Vec<u8>, ExecutionError> {
        tokio::select! {
            biased;
            fault = self.fault.wait_for(Option::is_some) => {
                Err(fault.ok().and_then(|value| *value).unwrap_or(ExecutionError::Io))
            }
            frame = self.frames.recv() => frame.unwrap_or(Err(ExecutionError::Disconnected)),
        }
    }

    pub(crate) fn output_bytes(&self) -> (usize, usize) {
        (
            self.output.stdout.load(Ordering::Relaxed),
            self.output.stderr.load(Ordering::Relaxed),
        )
    }

    pub(crate) fn output_fault(&self) -> Option<ExecutionError> {
        *self.fault.borrow()
    }

    #[cfg(all(test, unix))]
    pub(crate) fn inject_failure(&mut self) -> Result<(), ExecutionError> {
        if !matches!(self.child.try_wait(), Ok(None)) {
            return Err(ExecutionError::ProcessFailed);
        }
        self.boundary.signal(true).map_err(|_| ExecutionError::Io)?;
        self.report.stop_method = StopMethod::Forced;
        Ok(())
    }

    pub(crate) async fn stop(&mut self, grace: Duration, graceful: bool) -> ProcessReport {
        #[cfg(test)]
        self.record(Event::StopStarted {
            grace_us: grace.as_micros() as u64,
            graceful,
        });
        let report = self.stop_inner(grace, graceful).await;
        #[cfg(test)]
        self.record(Event::StopFinished {
            cleanup: report.cleanup,
            method: report.stop_method,
            stdout_done: self.readers[0].is_finished(),
            stderr_done: self.readers[1].is_finished(),
        });
        report
    }

    #[cfg(test)]
    fn record(&mut self, event: Event) {
        if let Some(trace) = &mut self.stop_trace {
            trace.record(event);
        }
    }

    async fn wait_child(&mut self, grace: Duration) -> Option<ExitStatus> {
        #[cfg(test)]
        self.record(Event::WaitStarted);
        let waited = timeout(grace, self.child.wait()).await;
        #[cfg(test)]
        self.record(Event::WaitFinished(match &waited {
            Ok(Ok(status)) => Status::reaped(*status),
            Ok(Err(error)) => Status::error(error),
            Err(_) => Status::Deadline,
        }));
        waited.ok().and_then(Result::ok)
    }

    async fn stop_inner(&mut self, grace: Duration, graceful: bool) -> ProcessReport {
        self.stdin.take();
        self.frames.close();
        // Dropping buffered frames releases the readers to drain without further allocation.
        while self.frames.try_recv().is_ok() {}
        let already_forced = self.report.stop_method == StopMethod::Forced;
        if !already_forced {
            self.report.stop_method = StopMethod::StdinClosed;
        }
        if (graceful || already_forced)
            && let Some(status) = self.wait_child(grace).await
        {
            return self.finish(status, grace).await;
        }
        for force in [false, true] {
            let Some(method) = Boundary::stop_method(force) else {
                continue;
            };
            // A live or unreaped leader keeps its PID from being reused while signalling.
            let observed = self.child.try_wait();
            #[cfg(test)]
            self.record(Event::TryWait(match &observed {
                Ok(Some(status)) => Status::reaped(*status),
                Ok(None) => Status::Running,
                Err(error) => Status::error(error),
            }));
            match observed {
                Ok(Some(status)) => return self.finish(status, grace).await,
                Ok(None) => {
                    self.report.stop_method = method;
                    #[cfg(test)]
                    self.record(Event::SignalStarted { force });
                    let signal = self.boundary.signal(force);
                    #[cfg(test)]
                    self.record(Event::SignalFinished {
                        force,
                        result: Operation::from(&signal),
                        #[cfg(unix)]
                        absent_errno: matches!(signal, Ok(false)).then_some(libc::ESRCH),
                        #[cfg(not(unix))]
                        absent_errno: None,
                    });
                    if signal.is_err() && force {
                        #[cfg(test)]
                        self.record(Event::StartKillStarted);
                        #[cfg(not(test))]
                        let _ = self.child.start_kill();
                        #[cfg(test)]
                        {
                            let direct = self.child.start_kill().map(|()| true);
                            self.record(Event::StartKillFinished(Operation::from(&direct)));
                        }
                    }
                }
                Err(_) => break,
            }
            if let Some(status) = self.wait_child(grace).await {
                return self.finish(status, grace).await;
            }
        }
        self.report.cleanup = CleanupState::Unconfirmed;
        self.report
    }

    async fn finish(&mut self, status: ExitStatus, grace: Duration) -> ProcessReport {
        #[cfg(test)]
        self.record(Event::DirectReaped(Status::reaped(status)));
        self.report.exit_code = status.code();
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            self.report.signal = status.signal();
        }
        let mut deadline = Instant::now() + grace;
        let mut force_attempted = false;
        #[cfg(test)]
        let mut last_boundary = None;
        loop {
            let empty = self.boundary.is_empty();
            #[cfg(test)]
            {
                let boundary = Event::Boundary {
                    empty: empty.as_ref().ok().copied(),
                    errno: empty.as_ref().err().and_then(io::Error::raw_os_error),
                    stdout_done: self.readers[0].is_finished(),
                    stderr_done: self.readers[1].is_finished(),
                };
                if last_boundary != Some(boundary) {
                    self.record(boundary);
                    last_boundary = Some(boundary);
                }
            }
            match empty {
                Ok(true) if self.readers.iter().all(JoinHandle::is_finished) => {
                    self.report.cleanup = CleanupState::Confirmed;
                    break;
                }
                Err(_) => break,
                _ if Instant::now() >= deadline => {
                    if force_attempted {
                        break;
                    }
                    let forced = self.boundary.force_after_leader_exit();
                    #[cfg(test)]
                    self.record(Event::ForceAfterReap(Operation::from(&forced)));
                    if !matches!(forced, Ok(true)) {
                        break;
                    }
                    force_attempted = true;
                    self.report.stop_method = StopMethod::Forced;
                    deadline = Instant::now() + grace;
                }
                _ => sleep(REAP_POLL).await,
            }
        }
        if self.report.cleanup != CleanupState::Confirmed {
            self.report.cleanup = CleanupState::Unconfirmed;
        }
        self.report
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.boundary.signal(true);
        }
        for reader in &self.readers {
            reader.abort();
        }
    }
}

async fn read_frame(
    reader: &mut BufReader<impl tokio::io::AsyncRead + Unpin>,
    output: &Output,
) -> Result<Vec<u8>, ExecutionError> {
    let mut frame = Vec::new();
    loop {
        let bytes = reader.fill_buf().await.map_err(|_| ExecutionError::Io)?;
        if bytes.is_empty() {
            return Err(if frame.is_empty() {
                ExecutionError::Disconnected
            } else {
                ExecutionError::InvalidFrame
            });
        }
        let newline = bytes.iter().position(|byte| *byte == b'\n');
        let length = newline.map_or(bytes.len(), |index| index + 1);
        let fits = frame.len() + length <= MAX_FRAME;
        let charge = output.charge(&output.stdout, length);
        if fits && charge.is_ok() {
            frame.extend_from_slice(&bytes[..length]);
        }
        reader.consume(length);
        charge?;
        if !fits {
            output.fail(ExecutionError::OutputLimit);
            return Err(ExecutionError::OutputLimit);
        }
        if newline.is_some() {
            return Ok(frame);
        }
    }
}

async fn drain(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    output: &Output,
    counter: &AtomicUsize,
) {
    let mut buffer = [0; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => break,
            Ok(count) => {
                let _ = output.charge(counter, count);
            }
            Err(_) => {
                output.fail(ExecutionError::Io);
                break;
            }
        }
    }
}
