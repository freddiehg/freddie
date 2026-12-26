//! The client lifecycle verbs.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt;
use std::fs::File;
use std::io;
use std::io::{BufRead, BufReader, IsTerminal, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use freddie_single_instance::{Held, LockError, Pid};
use tracing::{Level, debug, info, warn};

use crate::daemon::Startup;
use crate::stdio_inherit::IsolateParentStdio;
use crate::{App, DAEMON_VERB, Instance, TypedArgs};

const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const START_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug)]
enum Signal {
    /// SIGTERM. The daemon opens swallowed modifiers on the way out.
    Terminate,
    /// SIGKILL. No destructor runs; a swallowed modifier stays down. For a worker blocked
    /// in an effect, which SIGTERM cannot reach.
    Kill,
}

impl Signal {
    #[cfg(unix)]
    const fn flag(self) -> &'static str {
        match self {
            Self::Terminate => "-TERM",
            Self::Kill => "-KILL",
        }
    }
}

enum Failure {
    Unreadable(LockError),
    Anonymous(PathBuf),
    Unsignalable(SignalFailure),
    Ignored(SignalIgnored),
}

struct SignalIgnored {
    pid: Pid,
    signal: Signal,
}

struct SignalFailure {
    pid: Pid,
    error: io::Error,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable(e) => write!(f, "{e}"),
            Self::Anonymous(lock) => write!(
                f,
                "something holds the lock but recorded no pid; it is starting or shutting down. \
                 If it persists, a live process holds the lock without having named itself: find \
                 it with `lsof {}` and stop it",
                lock.display(),
            ),
            Self::Unsignalable(SignalFailure { pid, error }) => {
                write!(f, "could not signal pid {pid}: {error}")
            }
            Self::Ignored(SignalIgnored { pid, signal }) => match signal {
                Signal::Terminate => {
                    write!(f, "pid {pid} still holds the lock; --force destroys it")
                }
                // SIGKILL delivery waits for an uninterruptible system call to return.
                Signal::Kill => write!(
                    f,
                    "pid {pid} outlasted SIGKILL, so it is stuck in a system call and will go when that returns"
                ),
            },
        }
    }
}

/// Ask the running daemon to go, and wait for it to let go of the lock.
/// `Ok(None)` is nothing to stop, not a failure. Reports facts; the verb words the outcome.
fn stop_daemon<TApp: App>(instance: &Instance, signal: Signal) -> Result<Option<Pid>, Failure> {
    let pid = match freddie_single_instance::holder_at(instance.lock_file()) {
        Ok(Held::By(pid)) => pid,
        Ok(Held::Free) => return Ok(None),
        Ok(Held::Unnamed) => {
            debug!("the lock is held by a holder that recorded no pid");
            return Err(Failure::Anonymous(instance.lock_file().to_owned()));
        }
        Err(error) => {
            debug!(%error, "could not read the lock");
            return Err(Failure::Unreadable(error));
        }
    };
    // Before the signal, so the wait cannot miss a daemon that exits between the two.
    let freed = watch_for_free(instance);
    debug!(app = TApp::NAME, daemon = %pid, ?signal, "signalling the daemon");
    if let Err(error) = match signal {
        Signal::Kill => {
            #[cfg(unix)]
            {
                signal_pid(pid, Signal::Kill)
            }
            #[cfg(windows)]
            {
                kill_pid(pid)
            }
        }
        Signal::Terminate => {
            #[cfg(unix)]
            {
                signal_pid(pid, Signal::Terminate)
            }
            #[cfg(windows)]
            {
                TApp::ask_to_quit(instance).map_err(io::Error::other)
            }
        }
    } {
        debug!(daemon = %pid, %error, "could not signal the daemon");
        return Err(Failure::Unsignalable(SignalFailure { pid, error }));
    }
    if matches!(freed.recv_timeout(STOP_TIMEOUT), Ok(Ok(()))) {
        debug!(daemon = %pid, "the daemon released the lock");
        Ok(Some(pid))
    } else {
        debug!(daemon = %pid, ?signal, timeout = ?STOP_TIMEOUT, "the daemon still holds the lock");
        Err(Failure::Ignored(SignalIgnored { pid, signal }))
    }
}

/// `stop`. Exits 0 when there was nothing to stop.
pub(crate) fn stop<TApp: App>(instance: &Instance, force: bool) -> ExitCode {
    debug!(force, "stop requested");
    let signal = if force {
        Signal::Kill
    } else {
        Signal::Terminate
    };
    match stop_daemon::<TApp>(instance, signal) {
        Ok(Some(pid)) => {
            info!("{} stopped (pid {pid})", instance.display_name());
            ExitCode::SUCCESS
        }
        Ok(None) => {
            info!("{} is not running", instance.display_name());
            ExitCode::SUCCESS
        }
        Err(failure) => {
            warn!("{}: {failure}", instance.display_name());
            ExitCode::FAILURE
        }
    }
}

enum Running {
    Adopted(Pid),
    Started(Pid),
}

enum NotStarted {
    Unreadable(LockError),
    Unspawnable(io::Error),
    NoOwner,
    Unnamed,
    Reply(io::Error),
    Failed(String),
    TimedOut(Pid),
    NotReady(Box<dyn std::error::Error + Send + Sync>),
}

impl fmt::Display for NotStarted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable(e) => write!(f, "{e}"),
            Self::Unspawnable(e) => write!(f, "could not start the daemon: {e}"),
            Self::NoOwner => f.write_str("the other daemon exited during startup"),
            Self::Unnamed => f.write_str("the daemon holds the lock without a readable pid"),
            Self::Reply(e) => write!(f, "could not read the daemon's startup reply: {e}"),
            Self::Failed(message) => f.write_str(message),
            Self::TimedOut(pid) => write!(
                f,
                "daemon {pid} did not report startup within {START_TIMEOUT:?}"
            ),
            Self::NotReady(e) => write!(f, "{e}"),
        }
    }
}

fn owner(instance: &Instance) -> Result<Option<Pid>, NotStarted> {
    match freddie_single_instance::holder_at(instance.lock_file())
        .map_err(NotStarted::Unreadable)?
    {
        Held::By(pid) => Ok(Some(pid)),
        Held::Free => Ok(None),
        Held::Unnamed => Err(NotStarted::Unnamed),
    }
}

fn ensure_started<TApp: App>(
    instance: &Instance,
    typed: TypedArgs<'_>,
) -> Result<Running, NotStarted> {
    let running = match owner(instance)? {
        Some(pid) => Running::Adopted(pid),
        None => spawn_daemon::<TApp>(instance, typed)?,
    };
    let (Running::Started(pid) | Running::Adopted(pid)) = running;
    TApp::wait_until_ready(instance, pid).map_err(NotStarted::NotReady)?;
    Ok(running)
}

fn spawn_daemon<TApp: App>(
    instance: &Instance,
    typed: TypedArgs<'_>,
) -> Result<Running, NotStarted> {
    let (reader, writer) = io::pipe().map_err(NotStarted::Unspawnable)?;
    let mut command = Command::new(std::env::current_exe().map_err(NotStarted::Unspawnable)?);
    command
        .arg(DAEMON_VERB)
        .arg("--startup-lock")
        .arg(instance.lock_file())
        .args(typed.argv::<TApp>())
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::null());
    detach(&mut command);
    let child = {
        let _parent_stdio = IsolateParentStdio::enter().map_err(NotStarted::Unspawnable)?;
        command.spawn().map_err(NotStarted::Unspawnable)?
    };
    // The parent's copy of the writer would hide EOF if the child exited.
    drop(command);
    let pid = Pid(child.id());
    debug!(daemon = %pid, "spawned the daemon");
    match startup_reply(reader, pid)? {
        Startup::Acquired => Ok(Running::Started(pid)),
        Startup::AlreadyRunning => owner(instance)?
            .map(Running::Adopted)
            .ok_or(NotStarted::NoOwner),
        Startup::Failed(error) => Err(NotStarted::Failed(error)),
    }
}

fn startup_reply(reader: io::PipeReader, pid: Pid) -> Result<Startup, NotStarted> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .spawn(move || {
            let mut line = String::new();
            let result = BufReader::new(reader)
                .read_line(&mut line)
                .and_then(|size| {
                    if size == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "the daemon exited before reporting startup",
                        ));
                    }
                    serde_json::from_str(&line).map_err(io::Error::other)
                });
            let _ = tx.send(result);
        })
        .map_err(NotStarted::Reply)?;
    rx.recv_timeout(START_TIMEOUT)
        .map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => NotStarted::TimedOut(pid),
            mpsc::RecvTimeoutError::Disconnected => NotStarted::Reply(io::Error::other(error)),
        })?
        .map_err(NotStarted::Reply)
}

#[cfg(unix)]
fn detach(command: &mut Command) -> &mut Command {
    use std::os::unix::process::CommandExt;
    // Its own process group, so a ctrl-c in the spawning terminal does not reach it.
    command.process_group(0)
}

#[cfg(windows)]
fn detach(command: &mut Command) -> &mut Command {
    use std::os::windows::process::CommandExt;

    const DETACHED_PROCESS: u32 = 0x0000_0008;

    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
}

fn report(instance: &Instance, running: Result<Running, NotStarted>) -> ExitCode {
    match running {
        Ok(Running::Started(pid)) => {
            info!("{} started (pid {pid})", instance.display_name());
            ExitCode::SUCCESS
        }
        Ok(Running::Adopted(pid)) => {
            info!("{} is already running (pid {pid})", instance.display_name());
            ExitCode::SUCCESS
        }
        Err(failure) => {
            warn!("{}: {failure}", instance.display_name());
            ExitCode::FAILURE
        }
    }
}

/// `start`, and the bare binary.
pub(crate) fn start<TApp: App>(instance: &Instance, typed: TypedArgs<'_>) -> ExitCode {
    report(instance, ensure_started::<TApp>(instance, typed))
}

/// `restart`. [`stop_daemon`] returns only once the lock is free, so the new daemon never
/// races the old one. Starting from cold is a restart with an empty first half.
pub(crate) fn restart<TApp: App>(
    instance: &Instance,
    force: bool,
    typed: TypedArgs<'_>,
) -> ExitCode {
    let signal = if force {
        Signal::Kill
    } else {
        Signal::Terminate
    };
    match stop_daemon::<TApp>(instance, signal) {
        Ok(Some(pid)) => info!("{} stopped (pid {pid})", instance.display_name()),
        Ok(None) => debug!("nothing was running to stop"),
        Err(failure) => {
            warn!("{}: not restarting: {failure}", instance.display_name());
            return ExitCode::FAILURE;
        }
    }
    report(instance, ensure_started::<TApp>(instance, typed))
}

/// Report whether the daemon is running. Exits nonzero when nothing is running.
pub(crate) fn status(instance: &Instance) -> ExitCode {
    match freddie_single_instance::holder_at(instance.lock_file()) {
        Ok(Held::Free) => {
            info!("{} is not running", instance.display_name());
            ExitCode::FAILURE
        }
        Ok(Held::By(pid)) => {
            info!("{} is running (pid {pid})", instance.display_name());
            ExitCode::SUCCESS
        }
        // Something holds the lock; answer yes without waiting for a pid. `stop` treats
        // this as a failure because a signal needs a pid.
        Ok(Held::Unnamed) => {
            info!(
                "{} is running (it has just started and has not recorded its pid)",
                instance.display_name()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            warn!("{}: {e}", instance.display_name());
            ExitCode::FAILURE
        }
    }
}

const BACKLOG_LINES: usize = 50;

/// How long to wait before looking for more once a read has come up empty.
/// A poll: no platform reports a regular file growing through a readiness primitive.
const IDLE: Duration = Duration::from_millis(200);

/// One record out of the log file. `fields` is flattened because the layer writes those
/// keys at the top level.
#[derive(serde::Deserialize)]
struct Record {
    pid: u32,
    timestamp: String,
    level: String,
    target: String,
    #[serde(flatten)]
    fields: serde_json::Map<String, serde_json::Value>,
}

const VERBOSE_FIELDS: &[&str] = &["state"];

#[derive(Clone, Copy)]
pub(crate) struct LogsView {
    pub(crate) least: Level,

    pub(crate) include_state: bool,

    pub(crate) json: bool,
}

const DIM: &str = "\x1b[2m";

const RESET: &str = "\x1b[0m";

fn level_color(level: Level) -> &'static str {
    match level.as_str() {
        "ERROR" => "\x1b[31m",
        "WARN" => "\x1b[33m",
        "INFO" => "\x1b[32m",
        "DEBUG" => "\x1b[34m",
        "TRACE" => "\x1b[35m",
        _ => "",
    }
}

/// `2026-07-24T04:31:38.337010Z` reads as `07-24 04:31:38.337`. A stamp that is not that
/// shape is shown as it is.
fn format_timestamp(ts: &str) -> Cow<'_, str> {
    let Some((date, time)) = ts.split_once('T') else {
        return Cow::Borrowed(ts);
    };
    let time = time.strip_suffix('Z').unwrap_or(time);
    let hms = match time.split_once('.') {
        Some((hms, frac)) => &time[..hms.len() + 1 + frac.len().min(3)],
        None => time,
    };
    // `2026-07-24` -> `07-24`: drop the year.
    let month_day = date.split_once('-').map_or(date, |(_, rest)| rest);
    Cow::Owned(format!("{month_day} {hms}"))
}

/// `duration_us` in the units it reads best in. Integer arithmetic so no float rounds
/// the count the daemon measured.
fn format_duration(us: u64) -> String {
    if us < 1_000 {
        format!("{us}µs")
    } else if us < 1_000_000 {
        format!("{}.{:02}ms", us / 1_000, (us % 1_000) / 10)
    } else {
        format!("{}.{:02}s", us / 1_000_000, (us % 1_000_000) / 10_000)
    }
}

/// Grey while nothing, yellow at milliseconds, red beyond. A pure handler runs in
/// microseconds.
const fn duration_color(us: u64) -> &'static str {
    match us {
        0..=199 => "\x1b[90m",       // grey
        200..=999 => "\x1b[37m",     // white
        1_000..=9_999 => "\x1b[33m", // yellow
        _ => "\x1b[31m",             // red
    }
}

/// Show one record. The file is written with ANSI off so `grep` and `jq` can read it.
fn show(out: &mut impl Write, record: &Record, view: &LogsView, color: bool) -> io::Result<()> {
    let (dim, reset, level_color) = if color {
        (
            DIM,
            RESET,
            level_color(record.level.parse().unwrap_or(Level::INFO)),
        )
    } else {
        ("", "", "")
    };
    write!(
        out,
        "{dim}{} pid={} {}{reset} {level_color}{}{reset}",
        format_timestamp(&record.timestamp),
        record.pid,
        record.target,
        record.level
    )?;
    if let Some(message) = record.fields.get("message") {
        write!(out, " {}", as_text(message))?;
    }
    for (key, value) in &record.fields {
        if key == "message" || (!view.include_state && VERBOSE_FIELDS.contains(&key.as_str())) {
            continue;
        }
        if key == "duration_us"
            && let Some(us) = value.as_u64()
        {
            let took_color = if color { duration_color(us) } else { "" };
            write!(
                out,
                " {dim}took={reset}{took_color}{}{reset}",
                format_duration(us)
            )?;
            continue;
        }
        write!(out, " {dim}{key}={reset}{}", as_text(value))?;
    }
    writeln!(out)
}

fn as_text(value: &serde_json::Value) -> Cow<'_, str> {
    match value {
        serde_json::Value::String(s) => Cow::Borrowed(s),
        other => Cow::Owned(other.to_string()),
    }
}

/// Follow the log file. Stdout is piped so each line can be dropped or shown. Stderr and
/// the process group are inherited so Ctrl-C reaches it. Lines go to stdout rather than
/// through tracing, which would write them back into the file being followed.
pub(crate) fn logs(instance: &Instance, view: LogsView) -> ExitCode {
    let path = instance.log_file();
    info!("{}: following {}", instance.display_name(), path.display());

    // Asked once: a pipeline gets the file's plain text, a terminal gets colour.
    let color = std::io::stdout().is_terminal();
    let mut out = std::io::stdout().lock();

    match follow(&path, &view, color, &mut out) {
        // The follow ends only when stdout closes, which is the pipeline this was feeding going
        // away: `logs | head -3` got its lines and left. That is a clean finish, not a failure.
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            warn!(
                "{}: could not read {}: {e}",
                instance.display_name(),
                path.display()
            );
            ExitCode::FAILURE
        }
    }
}

/// Show `path`'s last [`BACKLOG_LINES`] records, then whatever is appended. The file is
/// opened once: `tracing_appender::rolling::never` never rotates it.
fn follow(path: &Path, view: &LogsView, color: bool, out: &mut impl Write) -> io::Result<()> {
    let mut reader = BufReader::new(File::open(path)?);

    // The backlog, kept in a ring so the whole file is never held: a daemon appends to its log for
    // as long as it runs, and there is no bound on that.
    let mut backlog: VecDeque<String> = VecDeque::with_capacity(BACKLOG_LINES);
    let mut line = String::new();
    while reader.read_line(&mut line)? != 0 {
        if line.ends_with('\n') {
            if backlog.len() == BACKLOG_LINES {
                backlog.pop_front();
            }
            backlog.push_back(std::mem::take(&mut line));
        }
        // A trailing line with no newline is a partial record at EOF, left in `line` to finish as
        // the daemon writes the rest below.
    }
    for record in &backlog {
        if show_record(out, record, view, color).is_break() {
            return Ok(());
        }
    }

    // Then whatever arrives, a record at a time, waiting when the file has not grown.
    loop {
        if reader.read_line(&mut line)? != 0 && line.ends_with('\n') {
            if show_record(out, &line, view, color).is_break() {
                return Ok(());
            }
            line.clear();
        } else {
            std::thread::sleep(IDLE);
        }
    }
}

/// Write one record to `out`. A line that is not a record is shown as it stands.
fn show_record(out: &mut impl Write, line: &str, view: &LogsView, color: bool) -> ControlFlow<()> {
    let line = line.strip_suffix('\n').unwrap_or(line);
    let Ok(record) = serde_json::from_str::<Record>(line) else {
        return broke(writeln!(out, "{line}").is_err());
    };
    if record
        .level
        .parse::<Level>()
        .is_ok_and(|level| level > view.least)
    {
        return ControlFlow::Continue(());
    }
    if view.json {
        broke(writeln!(out, "{line}").is_err())
    } else {
        broke(show(out, &record, view, color).is_err())
    }
}

/// `Break` on a failed write: a closed `out` is the pipeline going away.
const fn broke(failed: bool) -> ControlFlow<()> {
    if failed {
        ControlFlow::Break(())
    } else {
        ControlFlow::Continue(())
    }
}

/// `await_free` blocks in flock with no timeout, so it runs on a thread.
fn watch_for_free(instance: &Instance) -> mpsc::Receiver<Result<(), LockError>> {
    let lock = instance.lock_file().to_owned();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(freddie_single_instance::await_free_at(&lock));
    });
    rx
}

/// Send `signal` to `pid` via `/bin/kill`. Absolute path so `PATH` cannot redirect it.
#[cfg(unix)]
fn signal_pid(pid: Pid, signal: Signal) -> io::Result<()> {
    ran(Command::new("/bin/kill")
        .arg(signal.flag())
        .arg(pid.to_string()))
}

#[cfg(windows)]
fn kill_pid(pid: Pid) -> io::Result<()> {
    // `taskkill /F` terminates the process, which is SIGKILL. `taskkill` without it posts
    // WM_CLOSE, which a daemon with no window never sees, so there is no gentle taskkill.
    ran(Command::new("taskkill")
        .args(["/F", "/PID"])
        .arg(pid.to_string()))
}

fn ran(command: &mut Command) -> io::Result<()> {
    let status = command.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{} exited with {status}",
            command.get_program().to_string_lossy()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::{LogsView, Record, format_duration, format_timestamp, show};
    #[cfg(windows)]
    use crate::{App, Instance};
    #[cfg(windows)]
    use std::io;
    use tracing::Level;

    const DISPATCH: &str = r#"{"pid":1,"timestamp":"2026-07-21T09:14:02.114Z","level":"INFO","message":"dispatch","event":"Key(KeyR)","effects":"[]","state":"Mercury { .. }","target":"mercury::daemon"}"#;

    const TIMED: &str = r#"{"pid":1,"timestamp":"2026-07-21T09:14:02.114Z","level":"INFO","message":"dispatch","event":"Key(KeyR)","effects":"[]","duration_us":1740,"state":"Mercury { .. }","target":"mercury::daemon"}"#;

    fn view(include_state: bool) -> LogsView {
        LogsView {
            least: Level::DEBUG,
            include_state,
            json: false,
        }
    }

    fn shown(line: &str, view: &LogsView, color: bool) -> String {
        let record: Record = serde_json::from_str(line).expect("a record");
        let mut out = Vec::new();
        show(&mut out, &record, view, color).expect("writing to a Vec");
        String::from_utf8(out).expect("the record is utf8")
    }

    #[test]
    fn the_state_is_left_out_unless_asked_for() {
        let without = shown(DISPATCH, &view(false), false);
        assert!(without.contains("event=Key(KeyR)"));
        assert!(!without.contains("state="));

        let with = shown(DISPATCH, &view(true), false);
        assert!(with.contains("state=Mercury { .. }"));
    }

    // A dispatch record reads as its parts: the prefix, the message, then each field in the order
    // it was logged. `message` is pulled out first, `event` comes before `effects` because that is
    // how the daemon records them, and `state` is left out.
    #[test]
    fn a_record_reads_as_its_parts() {
        let line = shown(DISPATCH, &view(false), false);
        assert_eq!(
            line.trim_end(),
            "07-21 09:14:02.114 pid=1 mercury::daemon INFO dispatch event=Key(KeyR) effects=[]"
        );
    }

    #[test]
    fn a_timestamp_reads_as_the_month_day_and_wall_clock_time() {
        assert_eq!(
            &*format_timestamp("2026-07-24T04:31:38.337010Z"),
            "07-24 04:31:38.337"
        );
        assert_eq!(&*format_timestamp("2026-07-24T04:31:38Z"), "07-24 04:31:38");
        // A stamp that is not the daemon's shape is shown untouched.
        assert_eq!(&*format_timestamp("whenever"), "whenever");
    }

    #[test]
    fn a_duration_reads_pretty_as_took() {
        assert_eq!(format_duration(42), "42µs");
        assert_eq!(format_duration(1_740), "1.74ms");
        assert_eq!(format_duration(2_500_000), "2.50s");

        // The raw microsecond field is rendered as a pretty `took=`, not `duration_us=`.
        let line = shown(TIMED, &view(false), false);
        assert!(line.contains("took=1.74ms"), "{line}");
        assert!(!line.contains("duration_us"), "{line}");
    }

    // The duration is coloured by how long it was: a millisecond-scale dispatch is yellow.
    #[test]
    fn a_slow_duration_is_coloured() {
        let line = shown(TIMED, &view(false), true);
        assert!(line.contains("\x1b[33m1.74ms"), "{line}");
    }

    #[test]
    fn a_line_that_is_not_a_record_does_not_parse() {
        assert!(
            serde_json::from_str::<Record>("Boot-out failed: 36: Operation now in progress")
                .is_err()
        );
    }

    #[cfg(windows)]
    struct Silent;

    #[cfg(windows)]
    impl App for Silent {
        type Id = crate::NoArgs;
        type DaemonArgs = crate::NoArgs;
        type Context = ();
        const NAME: &'static str = "silent";
        fn instance(
            _: &crate::NoArgs,
        ) -> Result<Instance, Box<dyn std::error::Error + Send + Sync>> {
            Ok(Instance::global(Self::NAME)?)
        }
        fn run_daemon((): (), _: &crate::NoArgs, _: &crate::NoArgs) {}
    }

    #[cfg(windows)]
    struct Posts;

    #[cfg(windows)]
    impl App for Posts {
        type Id = crate::NoArgs;
        type DaemonArgs = crate::NoArgs;
        type Context = ();
        const NAME: &'static str = "posts";
        fn instance(
            _: &crate::NoArgs,
        ) -> Result<Instance, Box<dyn std::error::Error + Send + Sync>> {
            Ok(Instance::global(Self::NAME)?)
        }
        fn run_daemon((): (), _: &crate::NoArgs, _: &crate::NoArgs) {}
        #[cfg(windows)]
        fn ask_to_quit(_: &Instance) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Ok(())
        }
    }

    #[cfg(windows)]
    struct Fails;

    #[cfg(windows)]
    impl App for Fails {
        type Id = crate::NoArgs;
        type DaemonArgs = crate::NoArgs;
        type Context = ();
        const NAME: &'static str = "fails";
        fn instance(
            _: &crate::NoArgs,
        ) -> Result<Instance, Box<dyn std::error::Error + Send + Sync>> {
            Ok(Instance::global(Self::NAME)?)
        }
        fn run_daemon((): (), _: &crate::NoArgs, _: &crate::NoArgs) {}
        #[cfg(windows)]
        fn ask_to_quit(_: &Instance) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Err("no port".into())
        }
    }

    #[cfg(windows)]
    #[test]
    fn default_ask_to_quit_is_the_windows_error() {
        let instance = Silent::instance(&crate::NoArgs).expect("a test can name an instance");
        let err = Silent::ask_to_quit(&instance).expect_err("the default cannot ask");
        assert!(
            err.to_string()
                .contains("graceful stop is not yet available on Windows; use --force"),
            "{err}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn an_ok_ask_to_quit_is_ok() {
        let instance = Posts::instance(&crate::NoArgs).expect("a test can name an instance");
        Posts::ask_to_quit(&instance).expect("posted");
    }

    #[cfg(windows)]
    #[test]
    fn a_failed_ask_to_quit_is_the_app_error() {
        let instance = Fails::instance(&crate::NoArgs).expect("a test can name an instance");
        let err = Fails::ask_to_quit(&instance).expect_err("the app failed the ask");
        assert!(err.to_string().contains("no port"), "{err}");
        let mapped = io::Error::other(err);
        assert!(mapped.to_string().contains("no port"), "{mapped}");
    }
}
