use std::{
    io::{self, Read},
    os::{
        fd::{AsRawFd, RawFd},
        unix::process::CommandExt,
    },
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

const WINDOW: usize = 32 * 1024;
const TICK: Duration = Duration::from_millis(10);

#[derive(Default)]
pub struct Capture {
    head: Vec<u8>,
    tail: Vec<u8>,
    pub total: usize,
}

impl Capture {
    fn append(&mut self, mut bytes: &[u8]) {
        self.total = self.total.saturating_add(bytes.len());
        let prefix = bytes.len().min(WINDOW - self.head.len());
        self.head.extend_from_slice(&bytes[..prefix]);
        bytes = &bytes[prefix..];
        let overflow = (self.tail.len() + bytes.len()).saturating_sub(WINDOW);
        self.tail.drain(..overflow);
        self.tail.extend_from_slice(bytes);
    }

    pub fn diagnostic(&self) -> String {
        let mut text = String::from_utf8_lossy(&self.head).into_owned();
        let skipped = self.total - self.head.len() - self.tail.len();
        if skipped > 0 {
            text.push_str(&format!("\n[omitted {skipped} bytes]\n"));
        }
        text.push_str(&String::from_utf8_lossy(&self.tail));
        text
    }
}

pub struct CapturedChild {
    pub status: Option<ExitStatus>,
    pub stdout: Capture,
    pub stderr: Capture,
    pub timed_out: bool,
    pub pipes_closed: bool,
    pub group_signal: Option<io::Result<()>>,
    problem: Option<io::Error>,
}

impl CapturedChild {
    pub fn succeeded(&self) -> bool {
        self.status.is_some_and(|status| status.success())
            && self.problem.is_none()
            && self.group_signal.as_ref().is_some_and(Result::is_ok)
            && !self.timed_out
            && self.pipes_closed
    }

    pub fn diagnostic(&self) -> String {
        format!(
            "status={:?}, timed_out={}, pipes_closed={}, group_signal={:?}, problem={:?}\nstdout ({} bytes)\n{}\nstderr ({} bytes)\n{}",
            self.status,
            self.timed_out,
            self.pipes_closed,
            self.group_signal,
            self.problem,
            self.stdout.total,
            self.stdout.diagnostic(),
            self.stderr.total,
            self.stderr.diagnostic()
        )
    }
}

pub fn run(command: &mut Command, total: Duration, cleanup: Duration) -> io::Result<CapturedChild> {
    let started = Instant::now();
    let deadline = started + total;
    let work_deadline = deadline - cleanup;
    let mut child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut result = CapturedChild {
        status: None,
        stdout: Capture::default(),
        stderr: Capture::default(),
        timed_out: false,
        pipes_closed: false,
        group_signal: None,
        problem: None,
    };
    make_nonblocking(&mut stdout, &mut result.problem);
    make_nonblocking(&mut stderr, &mut result.problem);

    loop {
        let now = Instant::now();
        pump(&mut stdout, &mut result.stdout, &mut result.problem);
        pump(&mut stderr, &mut result.stderr, &mut result.problem);
        result.pipes_closed = stdout.is_none() && stderr.is_none() && result.problem.is_none();

        if result.group_signal.is_none() {
            result.timed_out = now >= work_deadline;
            if result.timed_out || result.problem.is_some() {
                result.group_signal = Some(stop_group(child.id()));
            } else if result.pipes_closed {
                match leader_exited(child.id()) {
                    Ok(true) => result.group_signal = Some(stop_group(child.id())),
                    Ok(false) => {}
                    Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {
                        // An externally reaped leader can no longer pin the PGID.
                        result.problem = Some(error);
                        break;
                    }
                    Err(error) => {
                        result.problem = Some(error);
                        result.group_signal = Some(stop_group(child.id()));
                    }
                }
            }
        }

        if result.group_signal.is_some() {
            match child.try_wait() {
                Ok(status) => result.status = status,
                Err(error) => {
                    result.problem.get_or_insert(error);
                }
            }
            if result.status.is_some() && stdout.is_none() && stderr.is_none() {
                break;
            }
        }

        let until = if result.group_signal.is_some() {
            deadline
        } else {
            work_deadline
        };
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            if result.group_signal.is_some() {
                break;
            }
            continue;
        }
        if let Err(error) = wait_for_pipe(
            [
                stdout.as_ref().map(AsRawFd::as_raw_fd),
                stderr.as_ref().map(AsRawFd::as_raw_fd),
            ],
            remaining.min(TICK),
        ) {
            result.problem.get_or_insert(error);
        }
    }

    Ok(result)
}

fn leader_exited(pid: u32) -> io::Result<bool> {
    // WNOWAIT leaves the leader's PID reserved until after group signalling.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: info points to writable storage and the flags request a nonblocking observation.
    let status = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if status == 0 {
        // SAFETY: waitid has initialized the observed event, or the PID is zero.
        return Ok(unsafe { info.si_pid() } != 0);
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::Interrupted {
        return Ok(false);
    }
    Err(error)
}

fn stop_group(pid: u32) -> io::Result<()> {
    // SAFETY: the caller owns the process group and has not reaped its leader.
    if unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    if error.raw_os_error() == Some(libc::EPERM) && macos_group_has_only_zombies(pid) {
        return Ok(());
    }
    Err(error)
}

#[cfg(target_os = "macos")]
fn macos_group_has_only_zombies(pgid: u32) -> bool {
    // XNU can return EPERM for a group with only zombies. Require an
    // independent snapshot while the unreaped leader still pins the group.
    let mut pids = [0 as libc::pid_t; 1024];
    // SAFETY: pids is writable for the supplied byte count.
    let count = unsafe {
        libc::proc_listpgrppids(
            pgid as libc::pid_t,
            pids.as_mut_ptr().cast(),
            size_of_val(&pids) as libc::c_int,
        )
    };
    if count <= 0 || count as usize >= pids.len() {
        return false;
    }
    pids[..count as usize].iter().all(|&pid| {
        // SAFETY: info is writable for the specified flavor; arg=1 includes zombies.
        let mut info: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
        let size = size_of_val(&info) as libc::c_int;
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDT_SHORTBSDINFO,
                1,
                (&mut info as *mut libc::proc_bsdshortinfo).cast(),
                size,
            )
        };
        if read == size {
            return info.pbsi_pgid != pgid || info.pbsi_status == libc::SZOMB;
        }
        // An orphan can be reaped between the two kernel queries.
        read == 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    })
}

fn pump(stream: &mut Option<impl Read>, capture: &mut Capture, problem: &mut Option<io::Error>) {
    let Some(reader) = stream else {
        return;
    };
    let mut chunk = [0; 8192];
    match reader.read(&mut chunk) {
        Ok(0) => {
            stream.take();
        }
        Ok(bytes) => capture.append(&chunk[..bytes]),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) => {}
        Err(error) => {
            problem.get_or_insert(error);
            stream.take();
        }
    }
}

fn nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn make_nonblocking(stream: &mut Option<impl AsRawFd>, problem: &mut Option<io::Error>) {
    if let Some(reader) = stream
        && let Err(error) = nonblocking(reader.as_raw_fd())
    {
        problem.get_or_insert(error);
        stream.take();
    }
}

fn wait_for_pipe(fds: [Option<RawFd>; 2], duration: Duration) -> io::Result<()> {
    if fds.iter().all(Option::is_none) {
        thread::sleep(duration);
        return Ok(());
    }
    let mut polls = fds.map(|fd| libc::pollfd {
        fd: fd.unwrap_or(-1),
        events: libc::POLLIN,
        revents: 0,
    });
    let ready = unsafe {
        libc::poll(
            polls.as_mut_ptr(),
            polls.len() as libc::nfds_t,
            duration.as_millis() as i32,
        )
    };
    if ready < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}
