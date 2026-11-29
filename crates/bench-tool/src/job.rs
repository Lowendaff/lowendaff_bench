//! Running a tool once, as every test item does: without a shell, in the C locale, with what it
//! prints read up to [`STREAM_LIMIT`], within a time limit, and stopped when the plugin is
//! cancelled. A tool that starts workers of its own runs in a process group of its own, which is
//! killed as a whole; a tool that may exhaust memory starts as the kernel's first choice to kill;
//! a tool that measures one part of the machine runs on that part's CPUs; a tool that talks to
//! third parties runs as an unprivileged user. Each run is reported to the plugin's context, for
//! the progress log with `-v`.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use bench_api::CancellationToken;
use bench_api::Context;
use bench_api::Measurement;
use bench_api::ToolEnd;
use bench_api::ToolRun;
use rustix::process::Pid;
use rustix::process::Signal;
use serde::Serialize;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::process::Child;
use tokio::process::Command;

/// The program's own OOM score adjustment.
const OOM_SCORE_ADJ: &str = "/proc/self/oom_score_adj";

/// The lines of a failed run's output that the log quotes.
const TAIL: usize = 3;

/// Maximum UTF-8 characters retained per quoted line in [`Output::last_line`] and [`Output::tail`].
const MAX_QUOTED_CHARS: usize = 512;

/// Process-wide lock serializing `/proc/self/oom_score_adj` modifications across concurrent spawns;
/// stores the error string if restoring `oom_score_adj` ever fails so later spawns do not mistake
/// the stranded `1000` for the program's baseline score.
static OOM_SCORE_LOCK: tokio::sync::RwLock<Option<String>> = tokio::sync::RwLock::const_new(None);

/// Maximum bytes retained from each of a tool's standard output and standard error (`4 MiB`).
/// Bytes beyond this cap are drained and discarded so a runaway or compromised child cannot
/// exhaust memory in the parent process.
pub const STREAM_LIMIT: usize = 4 * 1024 * 1024;

/// Grace window to finish draining `stdout` and `stderr` after the direct child process exits, so
/// a leaked background grandchild holding inherited pipe descriptors cannot stall the parent until
/// [`Job::limit`].
const PIPE_DRAIN_GRACE: Duration = Duration::from_millis(200);

/// Inherited proxy environment variables cleared before running external benchmark tools so host
/// shell proxies never interfere with speed, route, or Geekbench measurements.
const PROXY_ENV_VARS: [&str; 8] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

/// Inherited NextTrace and GeoIP provider environment variables cleared before running external
/// tools so ambient shell settings or tokens never leak into unrelated tools or alter route
/// tracing; `network.trace` re-injects `NEXTTRACE_API_V4_TOKEN` explicitly via [`Job::envs`].
const NEXTTRACE_ENV_VARS: [&str; 26] = [
    "NEXTTRACE_API_V4_TOKEN",
    "NEXTTRACE_TOKEN",
    "NEXTTRACE_PROXY",
    "NEXTTRACE_DATAPROVIDER",
    "NEXTTRACE_HOSTPORT",
    "NEXTTRACE_POWPROVIDER",
    "NEXTTRACE_DISABLEMPLS",
    "NEXTTRACE_ENABLEHIDDENDSTIP",
    "NEXTTRACE_RANDOMPORT",
    "NEXTTRACE_MAXATTEMPTS",
    "NEXTTRACE_ICMPMODE",
    "NEXTTRACE_UNINTERRUPTED",
    "NEXTTRACE_DEVMODE",
    "NEXTTRACE_DEBUG",
    "NEXTTRACE_DEPLOY_ADDR",
    "NEXTTRACE_DEPLOY_TOKEN",
    "NEXTTRACE_ALLOW_CROSS_ORIGIN",
    "NEXTTRACE_IPINFOLOCALPATH",
    "NEXTTRACE_CHUNZHENURL",
    "NEXTTRACE_IPINFO_TOKEN",
    "NEXTTRACE_IPINSIGHT_TOKEN",
    "NEXTTRACE_IPAPI_BASE",
    "IPDBONE_BASE_URL",
    "IPDBONE_API_ID",
    "IPDBONE_API_KEY",
    "GLOBALPING_TOKEN",
];

/// One run of a tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    /// The program: the path of a provisioned tool.
    pub program: PathBuf,
    /// Its arguments.
    pub args: Vec<OsString>,
    /// Its environment beyond `LC_ALL=C`, which every tool gets.
    pub envs: Vec<(OsString, OsString)>,
    /// Its working directory; `None` leaves the program's own.
    pub dir: Option<PathBuf>,
    /// How long it may run before it is stopped.
    pub limit: Duration,
    /// Optional duration after which `SIGINT` is sent once so a continuous test (such as
    /// `mprime -t`) shuts down cleanly and flushes its summary before [`Self::limit`].
    pub interrupt_after: Option<Duration>,
    /// Whether it runs in a process group of its own, killed as a whole: stopping a tool that
    /// starts workers would otherwise leave them running.
    pub group: bool,
    /// Whether it starts with `oom_score_adj` 1000, so that the kernel kills it, rather than
    /// the program, when memory runs out.
    pub first_to_go: bool,
    /// Whether the log may quote what it printed, when it fails.
    pub quotable: bool,
    /// The CPUs it runs on, which the workers it starts inherit; `None` leaves it to the
    /// scheduler. The tools run on Linux only; elsewhere, as in tests, the scheduler places them.
    pub cpus: Option<Vec<usize>>,
    /// The user it runs as, without the program's supplementary groups; `None` keeps the
    /// program's own. A tool that talks to third parties runs as [`User::NOBODY`], so that a flaw
    /// that a server could use does not run as root. It needs root, and Linux, and a program
    /// whose own directory the user may search; the directories above it may be closed to them.
    pub user: Option<User>,
}

/// A user and a group to run a tool as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct User {
    /// The user's id.
    pub uid: u32,
    /// The group's id.
    pub gid: u32,
}

impl User {
    /// The unprivileged user that owns no files: 65534, which Linux reserves as the overflow user
    /// and group, and which most distributions call `nobody`.
    pub const NOBODY: Self = Self {
        uid: 65_534,
        gid: 65_534,
    };
}

impl Job {
    /// A run of `program` with `args` within `limit`, with no other option.
    #[must_use]
    pub fn new<A>(program: impl Into<PathBuf>, args: A, limit: Duration) -> Self
    where
        A: IntoIterator,
        A::Item: Into<OsString>,
    {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            envs: Vec::new(),
            dir: None,
            limit,
            interrupt_after: None,
            group: false,
            first_to_go: false,
            quotable: true,
            cpus: None,
            user: None,
        }
    }

    /// Runs the tool once, reads what it printed, and reports the run to `ctx`. A run past its
    /// limit, or cancelled, is stopped; a run cancelled before it starts never starts, and is not
    /// reported.
    pub async fn run<O: Measurement>(&self, ctx: &Context<O>) -> Outcome {
        let cancel = ctx.cancel_token();
        if cancel.is_cancelled() {
            return Outcome {
                ended: Err(RunError::Cancelled),
                adjustment: None,
            };
        }
        let (mut command, opened) = match self.command() {
            Ok(command) => command,
            Err(err) => {
                let ended = Err(RunError::Fault(Fault::Spawn(err.to_string())));
                ctx.ran(self.report(&ended));
                return Outcome {
                    ended,
                    adjustment: None,
                };
            }
        };
        for var in PROXY_ENV_VARS {
            command.env_remove(var);
        }
        for var in NEXTTRACE_ENV_VARS {
            command.env_remove(var);
        }
        command
            .args(&self.args)
            .envs(self.envs.iter().map(|(key, value)| (key, value)))
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = &self.dir {
            command.current_dir(dir);
        }
        if self.group {
            command.process_group(0);
        }
        let cpus = self.cpus.clone();
        let group = self.group;
        let (spawned, adjustment) = if self.first_to_go {
            let (spawned, adjustment) = spawn_first_to_go(command, opened, cpus, group).await;
            (spawned, Some(adjustment))
        } else {
            (spawn_plain(command, opened, cpus, group).await, None)
        };
        let ended = match spawned {
            Ok(child) => self.wait(child, &cancel).await,
            Err(err) => Err(RunError::Fault(Fault::Spawn(err.to_string()))),
        };
        ctx.ran(self.report(&ended));
        Outcome { ended, adjustment }
    }

    /// The command that starts the program, with the program's open directory for a job with a
    /// [`Job::user`]: it must stay open until the tool has started.
    fn command(&self) -> io::Result<(Command, Option<File>)> {
        use std::os::fd::AsRawFd;

        let Some(user) = self.user else {
            return Ok((Command::new(&self.program), None));
        };
        // The user may not be allowed into the directories above the tool's: the run directory can
        // sit in a directory of root's own, such as /root. So the tool starts from its directory's
        // open descriptor, which the new process reaches through its own descriptors without
        // passing the directories above; it takes the tool's file name as its process name, as a
        // path to the file itself would not (the descriptor's number instead).
        let name = self.program.file_name().unwrap_or(self.program.as_os_str());
        let dir = match self.program.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        let dir = File::open(dir)?;
        let mut command =
            Command::new(Path::new(&format!("/proc/self/fd/{}", dir.as_raw_fd())).join(name));
        command.arg0(name).uid(user.uid).gid(user.gid);
        Ok((command, Some(dir)))
    }

    /// What the log shows of a run with `-v`: the program's file name and its arguments, how it
    /// ended, and the last lines it printed when it did not exit with 0.
    fn report(&self, ended: &Result<Output, RunError>) -> ToolRun {
        let name = self.program.file_name().unwrap_or(self.program.as_os_str());
        let mut command = vec![name.to_string_lossy().into_owned()];
        command.extend(
            self.args
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned()),
        );
        let (end, tail) = match ended {
            Ok(output) => {
                let end = output.code.map_or(ToolEnd::Signal, ToolEnd::Exit);
                let tail = if output.code == Some(0) || !self.quotable {
                    Vec::new()
                } else {
                    output.tail(TAIL)
                };
                (end, tail)
            }
            Err(RunError::Cancelled) => (ToolEnd::Cancelled, Vec::new()),
            Err(RunError::Fault(fault)) => {
                let end = match fault {
                    Fault::Spawn(error) => ToolEnd::Spawn(error.clone()),
                    Fault::Read(error) => ToolEnd::Read(error.clone()),
                    Fault::TimedOut(limit) => ToolEnd::TimedOut(*limit),
                    Fault::Exit { code, .. } => ToolEnd::Exit(*code),
                    Fault::Signal { .. } => ToolEnd::Signal,
                };
                (end, Vec::new())
            }
        };
        ToolRun { command, end, tail }
    }

    /// Waits for `child` within the limit, or until `cancel` fires, and kills its group when it
    /// does not end on its own.
    async fn wait(&self, child: Child, cancel: &CancellationToken) -> Result<Output, RunError> {
        let pid = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw);
        let guarded = GuardedChild {
            group: self.group.then_some(Group { leader: pid }),
            child,
        };
        let wait_fut = wait_with_bounded_output(guarded, pid, self.group, self.interrupt_after);
        tokio::select! {
            finished = tokio::time::timeout(self.limit, wait_fut) => {
                match finished {
                    Ok(Ok(output)) => Ok(output),
                    Ok(Err(err)) => Err(RunError::Fault(Fault::Read(err.to_string()))),
                    Err(_) => Err(RunError::Fault(Fault::TimedOut(self.limit))),
                }
            }
            () = cancel.cancelled() => Err(RunError::Cancelled),
        }
    }
}

/// Pairs the process-group guard ahead of `Child` so field drop order always sends `SIGKILL` to
/// the process group before `Child` drops and reaps the group leader's PID.
struct GuardedChild {
    group: Option<Group>,
    child: Child,
}

/// Drains `child`'s `stdout` and `stderr` concurrently while waiting for it to exit, retaining at
/// most [`STREAM_LIMIT`] bytes per stream and bounding post-exit pipe draining to
/// [`PIPE_DRAIN_GRACE`]. Optional `interrupt_after` sends `SIGINT` only before `child.wait()`
/// reaps the child, so a recycled PID is never signalled.
async fn wait_with_bounded_output(
    mut guarded: GuardedChild,
    pid: Option<Pid>,
    is_group: bool,
    interrupt_after: Option<Duration>,
) -> io::Result<Output> {
    let stdout = guarded.child.stdout.take();
    let stderr = guarded.child.stderr.take();
    let mut out_bytes = Vec::new();
    let mut err_bytes = Vec::new();
    let mut out_truncated = false;
    let mut err_truncated = false;
    let mut out_done = false;
    let mut err_done = false;

    let status = {
        let out_fut = drain_stream(stdout, &mut out_bytes, &mut out_truncated, STREAM_LIMIT);
        let err_fut = drain_stream(stderr, &mut err_bytes, &mut err_truncated, STREAM_LIMIT);
        let mut interrupt_pending = interrupt_after.is_some();
        let interrupt_fut = tokio::time::sleep(interrupt_after.unwrap_or(Duration::ZERO));
        tokio::pin!(out_fut);
        tokio::pin!(err_fut);
        tokio::pin!(interrupt_fut);

        let status = loop {
            tokio::select! {
                res = guarded.child.wait() => {
                    let status = res?;
                    if let Some(group) = &mut guarded.group {
                        group.disarm();
                    }
                    break status;
                }
                () = &mut interrupt_fut, if interrupt_pending => {
                    interrupt_pending = false;
                    if let Some(target) = pid {
                        if is_group {
                            let _ = rustix::process::kill_process_group(target, Signal::INT);
                        } else {
                            let _ = rustix::process::kill_process(target, Signal::INT);
                        }
                    }
                }
                res = &mut out_fut, if !out_done => {
                    res?;
                    out_done = true;
                }
                res = &mut err_fut, if !err_done => {
                    res?;
                    err_done = true;
                }
            }
        };

        if !out_done || !err_done {
            let drain_rest = async {
                while !out_done || !err_done {
                    tokio::select! {
                        res = &mut out_fut, if !out_done => {
                            res?;
                            out_done = true;
                        }
                        res = &mut err_fut, if !err_done => {
                            res?;
                            err_done = true;
                        }
                    }
                }
                Ok::<(), io::Error>(())
            };
            if let Ok(res) = tokio::time::timeout(PIPE_DRAIN_GRACE, drain_rest).await {
                res?;
            }
        }
        status
    };

    let mut text = decode_stream(out_bytes, out_truncated);
    if !err_bytes.is_empty() {
        let err_text = decode_stream(err_bytes, err_truncated);
        text.push_str(&err_text);
    }
    Ok(Output {
        code: status.code(),
        text,
    })
}

async fn drain_stream<R: AsyncRead + Unpin>(
    mut stream: Option<R>,
    out: &mut Vec<u8>,
    truncated: &mut bool,
    limit: usize,
) -> io::Result<()> {
    let Some(reader) = stream.as_mut() else {
        return Ok(());
    };
    let mut scratch = [0_u8; 8192];
    loop {
        let n = reader.read(&mut scratch).await?;
        if n == 0 {
            return Ok(());
        }
        let remaining = limit.saturating_sub(out.len());
        if remaining > 0 {
            let take = remaining.min(n);
            if out.len() + take > out.capacity() {
                let next_cap = out
                    .capacity()
                    .max(4096)
                    .saturating_mul(2)
                    .max(out.len() + take)
                    .min(limit);
                out.reserve_exact(next_cap - out.len());
            }
            out.extend_from_slice(&scratch[..take]);
            if take < n {
                *truncated = true;
            }
        } else {
            *truncated = true;
        }
    }
}

fn decode_stream(bytes: Vec<u8>, truncated: bool) -> String {
    match String::from_utf8(bytes) {
        Ok(valid) => valid,
        Err(err) => {
            let utf8_err = err.utf8_error();
            let mut raw = err.into_bytes();
            if truncated && utf8_err.error_len().is_none() {
                raw.truncate(utf8_err.valid_up_to());
                if let Ok(valid) = String::from_utf8(raw) {
                    return valid;
                }
                return String::new();
            }
            String::from_utf8_lossy(&raw).into_owned()
        }
    }
}

/// How a run ended, and what became of `oom_score_adj`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// What the tool printed, or why there is nothing to read.
    pub ended: Result<Output, RunError>,
    /// For a job with [`Job::first_to_go`] that started, whether the tool started as the
    /// kernel's first choice; `None` for other jobs.
    pub adjustment: Option<Adjustment>,
}

/// What a finished run printed, and how it exited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// The exit code, or `None` when a signal ended the tool.
    pub code: Option<i32>,
    /// Its standard output followed by its standard error.
    pub text: String,
}

impl Output {
    /// The last line with text, trimmed and bounded, to quote in a reason.
    #[must_use]
    pub fn last_line(&self) -> Option<&str> {
        self.text
            .split(['\n', '\r'])
            .rev()
            .map(trim_quoted_line)
            .find(|line| !line.is_empty())
    }

    /// The last `count` lines with text, trimmed and bounded, oldest first.
    fn tail(&self, count: usize) -> Vec<String> {
        let mut tail: Vec<String> = self
            .text
            .split(['\n', '\r'])
            .rev()
            .map(trim_quoted_line)
            .filter(|line| !line.is_empty())
            .take(count)
            .map(str::to_owned)
            .collect();
        tail.reverse();
        tail
    }

    /// The fault of a run that did not exit with 0, quoting its last line; `None` when it did.
    #[must_use]
    pub fn fault(&self) -> Option<Fault> {
        let last = self.last_line().map(str::to_owned);
        match self.code {
            Some(0) => None,
            Some(code) => Some(Fault::Exit { code, last }),
            None => Some(Fault::Signal { last }),
        }
    }
}

fn trim_quoted_line(line: &str) -> &str {
    let trimmed = line.trim();
    match trimmed.char_indices().nth(MAX_QUOTED_CHARS) {
        Some((idx, _)) => &trimmed[..idx],
        None => trimmed,
    }
}

/// How a run of a tool went wrong, in the terms that every tool shares. Results keep it, and the
/// reporter words it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Fault {
    /// The tool could not start, for the system's reason.
    Spawn(String),
    /// What it printed could not be read, for the system's reason.
    Read(String),
    /// It ran past this limit and was stopped.
    TimedOut(Duration),
    /// It exited with a code other than 0.
    Exit {
        /// The exit code.
        code: i32,
        /// The last line it printed, if any.
        last: Option<String>,
    },
    /// A signal ended it.
    Signal {
        /// The last line it printed, if any.
        last: Option<String>,
    },
}

/// Why a run left nothing to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunError {
    /// It went wrong.
    Fault(Fault),
    /// The plugin was cancelled, and the tool stopped or never started.
    Cancelled,
}

/// Whether a tool started as the kernel's first choice when memory runs out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Adjustment {
    /// It started with `oom_score_adj` 1000, and the program's own value was restored.
    Done,
    /// The value could not be set, for the system's reason, so the tool started with the
    /// program's own.
    NotSet(String),
    /// The tool started with 1000, but the program's own value could not be restored, for the
    /// system's reason, so the program kept 1000 as well.
    NotRestored(String),
}

/// The process group of a child started with `process_group(0)`. Killing the tool alone would
/// leave its workers running, so the whole group gets SIGKILL when this is dropped, unless it
/// was disarmed.
struct Group {
    leader: Option<Pid>,
}

impl Group {
    /// The group ended on its own: dropping it kills nothing.
    fn disarm(&mut self) {
        self.leader = None;
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(leader) = self.leader {
            // A group that is gone already has nothing left to kill.
            let _ = rustix::process::kill_process_group(leader, Signal::KILL);
        }
    }
}

struct OomScoreGuard {
    previous: Option<String>,
}

impl OomScoreGuard {
    fn restore(&mut self) -> Adjustment {
        let Some(prev) = self.previous.take() else {
            return Adjustment::Done;
        };
        match std::fs::write(OOM_SCORE_ADJ, prev.trim()) {
            Ok(()) => Adjustment::Done,
            Err(err) => Adjustment::NotRestored(err.to_string()),
        }
    }
}

impl Drop for OomScoreGuard {
    fn drop(&mut self) {
        if let Some(prev) = self.previous.take() {
            let _ = std::fs::write(OOM_SCORE_ADJ, prev.trim());
        }
    }
}

/// Starts `command` while holding a shared read guard on [`OOM_SCORE_LOCK`] so concurrent jobs
/// without [`Job::first_to_go`] never inherit a temporary `1000` `oom_score_adj`.
async fn spawn_plain(
    command: Command,
    opened: Option<File>,
    cpus: Option<Vec<usize>>,
    group: bool,
) -> io::Result<Child> {
    let _shared = OOM_SCORE_LOCK.read().await;
    spawn(command, opened, cpus, group).await
}

/// Starts `command` with `oom_score_adj` 1000, which the tool and the workers it starts inherit,
/// then restores the program's own value (even if cancelled mid-await).
async fn spawn_first_to_go(
    command: Command,
    opened: Option<File>,
    cpus: Option<Vec<usize>>,
    group: bool,
) -> (io::Result<Child>, Adjustment) {
    let mut stranded = OOM_SCORE_LOCK.write().await;
    if let Some(reason) = stranded.as_ref() {
        let adjustment = Adjustment::NotRestored(reason.clone());
        return (spawn(command, opened, cpus, group).await, adjustment);
    }
    let previous = match std::fs::read_to_string(OOM_SCORE_ADJ) {
        Ok(previous) => previous,
        Err(err) => {
            return (
                spawn(command, opened, cpus, group).await,
                Adjustment::NotSet(err.to_string()),
            );
        }
    };
    if let Err(err) = std::fs::write(OOM_SCORE_ADJ, "1000") {
        return (
            spawn(command, opened, cpus, group).await,
            Adjustment::NotSet(err.to_string()),
        );
    }
    let mut guard = OomScoreGuard {
        previous: Some(previous),
    };
    let child = spawn(command, opened, cpus, group).await;
    let adjustment = guard.restore();
    if let Adjustment::NotRestored(reason) = &adjustment {
        *stranded = Some(reason.clone());
    }
    (child, adjustment)
}

/// Starts `command`, on `cpus` when given.
#[cfg(target_os = "linux")]
async fn spawn(
    mut command: Command,
    opened: Option<File>,
    cpus: Option<Vec<usize>>,
    group: bool,
) -> io::Result<Child> {
    match cpus {
        Some(cpus) => spawn_on(command, opened, cpus, group).await,
        None => {
            let res = command.spawn();
            drop(opened);
            res
        }
    }
}

/// The tools run on Linux only; elsewhere, as in the tests on other systems, the scheduler
/// places them.
#[cfg(not(target_os = "linux"))]
async fn spawn(
    mut command: Command,
    opened: Option<File>,
    _cpus: Option<Vec<usize>>,
    _group: bool,
) -> io::Result<Child> {
    let res = command.spawn();
    drop(opened);
    std::future::ready(res).await
}

/// Starts `command` from a new thread that first moves itself to `cpus`, so that the child
/// inherits them while the runtime's own threads keep theirs.
#[cfg(target_os = "linux")]
async fn spawn_on(
    mut command: Command,
    opened: Option<File>,
    cpus: Vec<usize>,
    group: bool,
) -> io::Result<Child> {
    use std::thread::Builder;
    use tokio::runtime::Handle;
    use tokio::sync::oneshot;

    let runtime = Handle::current();
    let (sender, receiver) = oneshot::channel();
    Builder::new()
        .name("tool-placement".to_owned())
        .spawn(move || {
            if sender.is_closed() {
                drop(opened);
                return;
            }
            let _runtime = runtime.enter();
            let spawned = place(&cpus).and_then(|()| command.spawn());
            drop(opened);
            // If the caller dropped `receiver`, kill the whole process group before dropping Child.
            if let Err(Ok(child)) = sender.send(spawned)
                && group
                && let Some(pid) = child
                    .id()
                    .and_then(|id| i32::try_from(id).ok())
                    .and_then(Pid::from_raw)
            {
                let _ = rustix::process::kill_process_group(pid, Signal::KILL);
            }
        })?;
    receiver
        .await
        .map_err(|_| io::Error::other("the thread starting the tool ended early"))?
}

/// Moves the calling thread to `cpus`.
#[cfg(target_os = "linux")]
fn place(cpus: &[usize]) -> io::Result<()> {
    use rustix::thread::CpuSet;

    let mut set = CpuSet::new();
    for &cpu in cpus {
        if cpu >= CpuSet::MAX_CPU {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("CPU {cpu} is beyond an affinity mask"),
            ));
        }
        set.set(cpu);
    }
    rustix::thread::sched_setaffinity(None, &set).map_err(io::Error::from)
}
