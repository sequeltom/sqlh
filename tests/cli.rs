//! Process-level tests: they run the real `sqlh` binary and check exit codes, files and
//! output, which unit tests can't (plan-history.md Phase 1). Run them against the release binary
//! too: `cargo test --release --test cli`.
//!
//! Every test is isolated from the machine: no real profiles, no SQLCMD* variables. Tests
//! that need no server use an unreachable address, so "the guard let it through" shows as
//! exit 2 (connection failed) and "blocked" as exit 5.
//!
//! The `live` tests are ignored unless asked for (see that module).

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const DEAD: &[&str] = &["-S", "127.0.0.1,1", "-l", "1"];

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

/// A path cargo fixed when it built these tests, unless `var` names another. A release
/// certification run (decision 75, scripts/appveyor-live.ps1) runs the test binary the
/// release workflow built, on another machine, against the release's signed exe: there the
/// build's paths don't exist.
fn overridable(cell: &'static OnceLock<PathBuf>, var: &str, built: &str) -> &'static Path {
    cell.get_or_init(|| match std::env::var_os(var) {
        Some(given) if !given.is_empty() => PathBuf::from(given),
        _ => PathBuf::from(built),
    })
}

/// The sqlh under test: cargo's build, or `SQLH_TEST_EXE`.
fn exe() -> &'static Path {
    static EXE: OnceLock<PathBuf> = OnceLock::new();
    overridable(&EXE, "SQLH_TEST_EXE", env!("CARGO_BIN_EXE_sqlh"))
}

/// The repository, for the files the tests read (the smoke script, its golden output, the
/// icon): cargo's, or `SQLH_TEST_ROOT`.
fn root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    overridable(&ROOT, "SQLH_TEST_ROOT", env!("CARGO_MANIFEST_DIR"))
}

/// Where the tests make their files: cargo's target/tmp, or `SQLH_TEST_TMPDIR`.
fn tmp() -> &'static Path {
    static TMP: OnceLock<PathBuf> = OnceLock::new();
    overridable(&TMP, "SQLH_TEST_TMPDIR", env!("CARGO_TARGET_TMPDIR"))
}

fn sqlh() -> Command {
    let mut command = Command::new(exe());
    isolated(&mut command).stdin(Stdio::null());
    command
}

/// Keeps `command`, and any sqlh it starts, away from the machine's profiles and SQLCMD*
/// variables.
fn isolated(command: &mut Command) -> &mut Command {
    // A profiles file that doesn't exist: no profiles, and the real one is never touched.
    let no_profiles = tmp().join("no-such-profiles.toml");
    command.env("SQLH_CONFIG", no_profiles);
    for var in [
        "SQLH_PROFILE",
        "SQLCMDSERVER",
        "SQLCMDDBNAME",
        "SQLCMDUSER",
        "SQLCMDPASSWORD",
        // mssql-tds 0.3.0 reads it for its failover default, which sqlh never uses (decision 40).
        "MSSQL_RS_MULTISUBNET_FAILOVER_DEFAULT",
    ] {
        command.env_remove(var);
    }
    command
}

/// The longest any one run in these tests may take before the watchdog kills it (`finish`):
/// far above the slowest real run (seconds; well under a minute with the whole live suite
/// running in parallel), so it fails only a run that hangs, and fails it in minutes, not at
/// CI's job limit (R43).
const HANG: Duration = Duration::from_secs(300);

/// Runs `command`, stdout and stderr captured, under the `HANG` watchdog.
fn run(command: &mut Command) -> Run {
    finish(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("sqlh starts"),
    )
}

fn sqlh_args(args: &[&str]) -> Run {
    run(sqlh().args(args))
}

/// Waits for a child started with any streams, under the `HANG` watchdog (`bounded_child`):
/// what it wrote to the streams that were piped, and its exit code. A hung child fails the
/// test with what it wrote, where `Command::output` or `Child::wait_with_output` would wait
/// for good (R43).
fn finish(child: std::process::Child) -> Run {
    let b = bounded_child(child, Instant::now(), HANG);
    assert!(
        !b.killed,
        "still running after {HANG:?}, killed:\n{}{}",
        b.run.stdout, b.run.stderr
    );
    b.run
}

/// How a run under `run_bounded` ended.
struct Bounded {
    run: Run,
    /// From the spawn to the child's end, or to its kill.
    took: Duration,
    /// The child was still running at the limit, and was killed.
    killed: bool,
    /// How the kill of the child's tree went, when it was killed: `taskkill /T`'s exit and
    /// what it said, or why running it failed, and whether the child alone was killed after.
    /// A descendant left holding a pipe is then told from a slow watchdog (R77).
    tree_kill: Option<String>,
    pid: u32,
}

/// Runs `command`, stdout and stderr captured, and kills it if it hasn't ended within
/// `limit` (R43): a bound checked once a run has returned can't stop a hang, since the run
/// never returns. The run, how long it took, and whether it had to be killed.
fn run_bounded(command: &mut Command, limit: Duration) -> Bounded {
    let started = Instant::now();
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("sqlh starts");
    bounded_child(child, started, limit)
}

/// The watchdog under `run_bounded` and `finish`. The child's piped streams are read while
/// it runs, so one it fills can't stall it, and what it wrote before a kill is kept for the
/// failure's message. Past `limit` (counted from `started`) its whole process tree is killed
/// (`taskkill /T`: the shell tests run sqlh under cmd.exe or PowerShell, and a sqlh left
/// running would hold the pipes open), then the child is waited for. The readers get
/// `READERS` to finish after that, so a pipe that some other process still holds can't hold
/// the watchdog up either; what they had read by then is kept, with a mark that the rest was
/// left. A piped stdin still in `child` is closed first, as `Child::wait_with_output` does, so
/// a child that reads it sees its end rather than waiting for the watchdog.
fn bounded_child(child: std::process::Child, started: Instant, limit: Duration) -> Bounded {
    match try_bounded_child(child, started, limit, Faults::NONE) {
        Ok(b) => b,
        Err(failed) => panic!(
            "{}\n{}{}",
            failed.error, failed.run.stdout, failed.run.stderr
        ),
    }
}

/// Operations of the watchdog a test makes fail on purpose (R45): none outside that test.
#[derive(Clone, Copy, Default)]
struct Faults {
    /// Polling the child's status.
    status: bool,
    /// Waiting for the killed child.
    wait: bool,
    /// Starting a reader thread.
    thread: bool,
    /// Starting `write_never_panicking`'s writer thread.
    feed: bool,
}

impl Faults {
    const NONE: Faults = Faults {
        status: false,
        wait: false,
        thread: false,
        feed: false,
    };
}

/// Why `try_bounded_child` couldn't watch a child to its end: the OS error, and the run as
/// far as it got (exit code -1), with what the child wrote before it.
struct WatchFailed {
    error: std::io::Error,
    run: Run,
}

/// `bounded_child`, returning an error where an OS operation fails (polling the child,
/// waiting for it, starting a reader thread) instead of panicking, for a caller that must
/// not panic (`write_never_panicking`, R45). The child is then killed and waited for, best
/// effort, and what it wrote is kept. `faults` makes one of those operations fail, for the
/// test that shows it.
fn try_bounded_child(
    mut child: std::process::Child,
    started: Instant,
    limit: Duration,
    faults: Faults,
) -> Result<Bounded, WatchFailed> {
    use std::sync::{Arc, Mutex, PoisonError, mpsc};
    const READERS: Duration = Duration::from_secs(10);
    let injected = |what: &str| std::io::Error::other(format!("{what} (injected)"));
    // Reads `pipe` to its end into a shared buffer, and says when it got there.
    type Drained = (Arc<Mutex<Vec<u8>>>, mpsc::Receiver<()>);
    let drain = |mut pipe: Option<Box<dyn Read + Send>>| -> std::io::Result<Drained> {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let (done, ended) = mpsc::channel();
        if faults.thread {
            return Err(injected("a reader thread couldn't be started"));
        }
        let into = Arc::clone(&bytes);
        std::thread::Builder::new().spawn(move || {
            if let Some(pipe) = pipe.as_mut() {
                let mut chunk = [0u8; 8192];
                while let Ok(n @ 1..) = pipe.read(&mut chunk) {
                    into.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .extend_from_slice(&chunk[..n]);
                }
            }
            let _ = done.send(());
        })?;
        Ok((bytes, ended))
    };
    let read = |(bytes, ended): &Drained| {
        let whole = ended.recv_timeout(READERS).is_ok();
        let mut text =
            String::from_utf8_lossy(&bytes.lock().unwrap_or_else(PoisonError::into_inner))
                .into_owned();
        if !whole {
            text.push_str("\n[the pipe was still held open by another process]");
        }
        text
    };
    // Kills and waits for the child, best effort, and gives the error with what it wrote.
    let fail =
        |child: &mut std::process::Child, error: std::io::Error, streams: [Option<&Drained>; 2]| {
            let _ = child.kill();
            let _ = child.wait();
            let [stdout, stderr] = streams.map(|drained| drained.map(read).unwrap_or_default());
            WatchFailed {
                error,
                run: Run {
                    code: -1,
                    stdout,
                    stderr,
                },
            }
        };
    drop(child.stdin.take());
    let pid = child.id();
    let boxed = |pipe: Box<dyn Read + Send>| Some(pipe);
    let stdout = match drain(child.stdout.take().and_then(|p| boxed(Box::new(p)))) {
        Ok(drained) => drained,
        Err(e) => return Err(fail(&mut child, e, [None, None])),
    };
    let stderr = match drain(child.stderr.take().and_then(|p| boxed(Box::new(p)))) {
        Ok(drained) => drained,
        Err(e) => return Err(fail(&mut child, e, [Some(&stdout), None])),
    };
    let both = [Some(&stdout), Some(&stderr)];
    let mut killed = false;
    let mut tree_kill = None;
    let status = loop {
        let polled = if faults.status {
            Err(injected("the child's status couldn't be read"))
        } else {
            child.try_wait()
        };
        match polled {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => return Err(fail(&mut child, e, both)),
        }
        if started.elapsed() >= limit {
            killed = true;
            let tree = Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .stdin(Stdio::null())
                .output();
            let mut said = match &tree {
                Ok(out) => format!(
                    "taskkill /T: {}: {}{}",
                    out.status,
                    String::from_utf8_lossy(&out.stdout).trim(),
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
                // `output` fails on reading or waiting as well as on starting (R83).
                Err(e) => format!("taskkill /T failed: {e}"),
            };
            if !tree.is_ok_and(|out| out.status.success()) {
                match child.kill() {
                    Ok(()) => said.push_str("; the child alone was killed"),
                    Err(e) => said.push_str(&format!("; killing the child alone failed: {e}")),
                }
            }
            tree_kill = Some(said);
            let waited = if faults.wait {
                Err(injected("the killed child couldn't be waited for"))
            } else {
                child.wait()
            };
            match waited {
                Ok(status) => break status,
                Err(e) => return Err(fail(&mut child, e, both)),
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let took = started.elapsed();
    Ok(Bounded {
        run: Run {
            code: status.code().unwrap_or(-1),
            stdout: read(&stdout),
            stderr: read(&stderr),
        },
        took,
        killed,
        tree_kill,
        pid,
    })
}

/// Whether `bound` is a stopped count's lower bound as sqlh writes it for a result with
/// `shown` rows shown and at most `most` rows in all (DESIGN.md §5.1, `Tally::rows_total`):
/// more than the rows shown, since a hidden row was counted; no more than the result has;
/// and floored to one significant digit, or the rows shown plus one where that is more.
/// It says nothing of how many rows the server sent within the count's budget, which sqlh
/// doesn't promise, so no test assumes a throughput (the R45 verification).
fn is_stopped_bound(bound: u64, shown: u64, most: u64) -> bool {
    let digits = bound.to_string();
    let one_digit = digits[1..].bytes().all(|b| b == b'0');
    bound > shown && bound <= most && (one_digit || bound == shown + 1)
}

/// Whether a `-t 1` run's stdout is batch 1 timing out before the server sent any of its
/// result: the error and the status line, or with `json` a document with no event, and
/// nothing else. Only in the format asked for: the other one is a defect (R104). A live
/// server may be that slow, so a live test with `-t 1` can't promise itself a first row
/// (GitHub's runner, 2026-12-27).
fn timed_out_before_a_row(stdout: &str, json: bool) -> bool {
    const ERROR: &str = "query timeout after 1 s in batch 1; raise -t or narrow the query";
    if json {
        let doc: serde_json::Value = serde_json::from_str(stdout).unwrap_or_default();
        return doc["error"] == ERROR
            && doc["exit_code"] == 4
            && doc["batches"].as_array().map(Vec::len) == Some(1)
            && doc["batches"][0]["events"] == serde_json::json!([]);
    }
    let lines: Vec<&str> = stdout.lines().collect();
    matches!(lines[..], [error, status] if error.strip_prefix("-- error: ") == Some(ERROR)
        && status.starts_with("-- failed (exit 4): timeout, "))
}

/// A stream whose reader is already gone, so every write to it fails: a harness that
/// stopped reading. Unlike closing a pipe after spawning, this can't race the child.
fn closed() -> Stdio {
    let (reader, writer) = std::io::pipe().expect("a pipe");
    drop(reader);
    Stdio::from(writer)
}

/// Runs with stdout and/or stderr closed; the other streams are captured.
fn run_closed(command: &mut Command, stdout_closed: bool, stderr_closed: bool) -> Run {
    command.stdout(if stdout_closed {
        closed()
    } else {
        Stdio::piped()
    });
    command.stderr(if stderr_closed {
        closed()
    } else {
        Stdio::piped()
    });
    finish(command.spawn().expect("sqlh starts"))
}

/// A fresh directory for one test, under target/tmp.
fn scratch(test: &str) -> PathBuf {
    let dir = tmp().join("cli").join(test);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The file names in `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("readable dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn last_line(text: &str) -> &str {
    text.lines().last().unwrap_or("")
}

/// The run got past the guard and failed only at the dead address (exit 2: the TCP connect
/// gets -l seconds, the login deadline one more).
fn assert_reached_connect(r: &Run, what: &str) {
    assert_eq!(r.code, 2, "{what}: {}", r.stdout);
}

/// Waits for `child`, killing it and failing the test after `limit`.
fn wait_within(
    child: &mut std::process::Child,
    limit: Duration,
    what: &str,
) -> std::process::ExitStatus {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().expect("child status") {
            return status;
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            panic!("{what}: sqlh still running after {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Starts sqlh in a process group of its own, so `ctrl_break` reaches it and not the tests.
#[cfg(windows)]
fn spawn_in_group(command: &mut Command) -> std::process::Child {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
    command
        .creation_flags(CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .expect("sqlh starts")
}

/// Presses Ctrl+Break for a child started by `spawn_in_group`. That needs a console shared
/// with the child, which `cargo test` run from a terminal has.
#[cfg(windows)]
fn ctrl_break(child: &std::process::Child) {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
    // SAFETY: takes an event code and a process group id by value.
    let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) };
    assert_ne!(
        sent,
        0,
        "Ctrl+Break wasn't sent (run the tests from a console): {}",
        std::io::Error::last_os_error()
    );
}

// R43: the watchdog every run in these tests stands on (`run_bounded`, `finish`). A child
// that won't end is killed at its limit, the run comes back soon after with what the child
// wrote, and nothing is left running. The child is sqlh reading its script from a stdin that
// stays open, so it waits before it connects anything. The stdin's writer is dropped after
// 20 s, so a watchdog that failed to kill would end this test then, with a failure (the
// time), instead of hanging the suite.
#[test]
fn a_bounded_run_kills_a_child_that_never_ends() {
    // A stdin that closes only after 20 s.
    let late_eof = || {
        let (reader, writer) = std::io::pipe().expect("a pipe");
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(20));
            drop(writer);
        });
        Stdio::from(reader)
    };
    let limit = Duration::from_secs(1);
    let b = run_bounded(sqlh().args(DEAD).stdin(late_eof()), limit);
    assert!(
        b.killed,
        "exit {}: {}{}",
        b.run.code, b.run.stdout, b.run.stderr
    );
    assert!(
        b.took >= limit && b.took < limit + Duration::from_secs(5),
        "{:?}",
        b.took
    );
    // Really killed, not only reported as killed: the PID is no longer listed. (This can't
    // show the wait for it: on Windows a killed process leaves the list at once.)
    // tasklist must have succeeded for its silence to count: an account that can't list
    // processes gets nothing on stdout too (R77).
    let listed = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {}", b.pid), "/NH", "/FO", "CSV"])
        .output()
        .expect("tasklist runs");
    assert!(
        listed.status.success(),
        "tasklist couldn't list the processes ({}), so the kill can't be checked: {}",
        listed.status,
        String::from_utf8_lossy(&listed.stderr)
    );
    let listed = String::from_utf8_lossy(&listed.stdout);
    assert!(!listed.contains(&format!("\"{}\"", b.pid)), "{listed}");
    // sqlh under a shell, as the shell tests run it: the whole tree is killed, so no sqlh is
    // left holding the pipes, and the readers end at once rather than at their fallback.
    let mut shell = Command::new("cmd.exe");
    isolated(&mut shell)
        .args(["/d", "/c"])
        .arg(exe())
        .args(DEAD)
        .stdin(late_eof());
    let b = run_bounded(&mut shell, limit);
    assert!(b.killed, "exit {}: {}", b.run.code, b.run.stderr);
    assert!(
        b.took < limit + Duration::from_secs(5)
            && !b.run.stdout.contains("still held open")
            && !b.run.stderr.contains("still held open"),
        "{:?} ({}): {}{}",
        b.took,
        b.tree_kill.as_deref().unwrap_or("no kill recorded"),
        b.run.stdout,
        b.run.stderr
    );
    // A child that ends on its own isn't killed, and its output is whole.
    let b = run_bounded(sqlh().args(["--version"]), Duration::from_secs(30));
    assert!(!b.killed);
    assert_eq!(b.run.code, 0);
    assert!(b.run.stdout.starts_with("sqlh "), "{}", b.run.stdout);
}

// R45: the fixtures' write (`Live::write`, `write_never_panicking`) never panics, since a
// cleanup calls it while a failed test unwinds. Each OS operation the watchdog depends on,
// made to fail on purpose, comes back as a failed run naming it, with the child killed;
// so does a run killed at its limit. The write after them, like a cleanup's later steps,
// still runs. sqlh reads the SQL from stdin and then fails to connect (DEAD, exit 2).
#[test]
fn a_cleanup_write_reports_the_watchdogs_failures_instead_of_panicking() {
    let write = |limit: Duration, faults: Faults| {
        let mut command = sqlh();
        command.args(DEAD).args(["-i", "-"]);
        write_never_panicking(&mut command, "SELECT 1", limit, faults)
    };
    let cases = [
        (
            Faults {
                status: true,
                ..Faults::NONE
            },
            HANG,
            "the child's status couldn't be read (injected)",
        ),
        (
            Faults {
                wait: true,
                ..Faults::NONE
            },
            Duration::ZERO,
            "the killed child couldn't be waited for (injected)",
        ),
        (
            Faults {
                thread: true,
                ..Faults::NONE
            },
            HANG,
            "a reader thread couldn't be started (injected)",
        ),
        (
            Faults {
                feed: true,
                ..Faults::NONE
            },
            HANG,
            "the writer thread couldn't be started (injected)",
        ),
        (Faults::NONE, Duration::ZERO, "killed"),
    ];
    for (faults, limit, error) in cases {
        let r = write(limit, faults);
        assert_eq!(r.code, -1, "{error}: {}{}", r.stdout, r.stderr);
        assert!(r.stderr.contains(error), "{error}: {}", r.stderr);
    }
    // The watchdog itself is whole: a write with nothing injected runs to sqlh's own end.
    let r = write(HANG, Faults::NONE);
    assert_eq!(r.code, 2, "{}{}", r.stdout, r.stderr);
    assert!(
        last_line(&r.stdout).starts_with("-- failed (exit 2)"),
        "{}",
        r.stdout
    );
}

// The check the live count tests now use for a stopped count's bound (`is_stopped_bound`):
// it takes every bound sqlh can write for 5 rows shown of at most 20,000, the 9,000 that
// failed the old throughput check among them, and nothing else.
#[test]
fn a_stopped_bound_is_checked_for_its_shape_not_a_throughput() {
    for valid in [6, 9, 10, 90, 100, 9_000, 10_000, 20_000] {
        assert!(is_stopped_bound(valid, 5, 20_000), "{valid}");
    }
    // Not more than the rows shown, more than the result has, or not floored to one digit.
    for invalid in [0, 5, 30_000, 20_001, 15, 9_500, 12_000] {
        assert!(!is_stopped_bound(invalid, 5, 20_000), "{invalid}");
    }
    // The rows shown plus one, where that is more than the floor (100 shown, 154 counted).
    assert!(is_stopped_bound(101, 100, 20_000));
    assert!(!is_stopped_bound(102, 100, 20_000));
}

// `timed_out_before_a_row` excuses a slow server only: any part of a result, another error or
// another exit code is still the live test's to judge.
#[test]
fn a_timeout_before_a_row_is_told_from_every_other_end() {
    const ERROR: &str = "query timeout after 1 s in batch 1; raise -t or narrow the query";
    const STATUS: &str = "-- failed (exit 4): timeout, 1179 ms; s/d, connect 161 ms\n";
    let text = |before: &str, error: &str, status: &str| {
        let stdout = format!("{before}-- error: {error}\n{status}");
        assert!(!timed_out_before_a_row(&stdout, true), "text for JSON");
        timed_out_before_a_row(&stdout, false)
    };
    assert!(text("", ERROR, STATUS));
    assert!(!text("Id:int\n", ERROR, STATUS));
    assert!(!text("Id:int\n1000001\n", ERROR, STATUS));
    assert!(!text("", "connection lost", STATUS));
    assert!(!text(
        "",
        ERROR,
        "-- ok: 1 batch, 5 ms; s/d, connect 1 ms\n"
    ));
    assert!(!timed_out_before_a_row("", false));
    assert!(!timed_out_before_a_row("", true));

    let json = |events: serde_json::Value, error: &str, exit: i32| {
        let doc = serde_json::json!({
            "batches": [{"batch": 1, "events": events}], "error": error, "exit_code": exit
        });
        let stdout = doc.to_string();
        assert!(!timed_out_before_a_row(&stdout, false), "JSON for text");
        timed_out_before_a_row(&stdout, true)
    };
    use serde_json::json as j;
    assert!(json(j!([]), ERROR, 4));
    // A result that was cut but doesn't say so is the defect the live test looks for.
    assert!(!json(j!([{"type": "result", "rows": []}]), ERROR, 4));
    assert!(!json(j!([]), "connection lost", 4));
    assert!(!json(j!([]), ERROR, 0));
    assert!(!timed_out_before_a_row(
        r#"{"batches":[],"error":null,"exit_code":4}"#,
        true
    ));
}

#[test]
fn usage_errors_are_exit_3_with_a_status_line() {
    let r = sqlh_args(&["--no-such-flag"]);
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert!(last_line(&r.stdout).starts_with("-- failed (exit 3): usage error"));
    assert_eq!(sqlh_args(&["--help"]).code, 0);
}

// F01: the SQL file must survive `-o` naming it, however the path is spelled.
#[test]
fn output_onto_an_input_file_is_refused() {
    let dir = scratch("f01_same_file");
    let sql = dir.join("a.sql");
    fs::write(&sql, "SELECT 123;").unwrap();
    let alias = dir.join(".").join("A.SQL");
    let link = dir.join("link.sql");
    fs::hard_link(&sql, &link).unwrap();
    for out in [&sql, &alias, &link] {
        let mut args: Vec<String> = DEAD.iter().map(|s| s.to_string()).collect();
        args.extend([
            "-i".into(),
            sql.display().to_string(),
            "-o".into(),
            out.display().to_string(),
        ]);
        let r = run(sqlh().args(&args));
        assert_eq!(r.code, 3, "-o {}: {}", out.display(), r.stdout);
        assert!(
            r.stdout.contains("would overwrite the input file"),
            "{}",
            r.stdout
        );
        assert_eq!(
            fs::read_to_string(&sql).unwrap(),
            "SELECT 123;",
            "-o {}",
            out.display()
        );
    }
}

// F01, R01: a run that fails before it starts leaves an existing output file alone; one
// that runs replaces it whole. Neither leaves a .partial file behind or touches one that
// was already there.
#[test]
fn output_files_are_replaced_whole_or_not_at_all() {
    let dir = scratch("f01_atomic");
    let out = dir.join("out.txt");
    fs::write(&out, "previous").unwrap();
    let squatter = dir.join("out.txt.partial");
    fs::write(&squatter, "not ours").unwrap();
    let missing = dir.join("missing.sql");
    let r = sqlh_args(&[
        "-i",
        &missing.display().to_string(),
        "-o",
        &out.display().to_string(),
    ]);
    assert_eq!(r.code, 3);
    assert_eq!(fs::read_to_string(&out).unwrap(), "previous");

    let r = sqlh_args(&[
        "-Q",
        "UPDATE dbo.T SET x = 1",
        "-o",
        &out.display().to_string(),
    ]);
    assert_eq!(r.code, 5);
    let written = fs::read_to_string(&out).unwrap();
    assert!(
        written.starts_with("-- blocked: line 1: UPDATE dbo.T would write"),
        "{written}"
    );
    assert!(
        last_line(&written).starts_with("-- failed (exit 5)"),
        "{written}"
    );
    assert_eq!(fs::read_to_string(&squatter).unwrap(), "not ours");
    assert_eq!(names(&dir), ["out.txt", "out.txt.partial"]);
}

// R01: concurrent runs never share a .partial file. A run still writing can't change what
// another run already published, and the last run to publish replaces the file whole.
#[test]
fn concurrent_runs_publish_whole_files() {
    let dir = scratch("r01_concurrent");
    let out = dir.join("out.txt");
    let out_arg = out.display().to_string();
    // Accepts connections and never answers, so run A waits for its login deadline.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = format!("127.0.0.1,{}", listener.local_addr().unwrap().port());
    let a = sqlh()
        .args(["-S", &server, "-l", "2", "-Q", "SELECT 1", "-o", &out_arg])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("sqlh starts");
    // A opens its .partial file before it connects.
    let (_held, _) = listener.accept().expect("run A connects");
    assert_eq!(names(&dir).len(), 1, "{:?}", names(&dir));

    let b = sqlh_args(&["-Q", "DELETE FROM dbo.T", "-o", &out_arg]);
    assert_eq!(b.code, 5, "{}", b.stderr);
    let published_by_b = fs::read_to_string(&out).unwrap();
    assert!(
        published_by_b.starts_with("-- blocked: line 1: DELETE dbo.T would write")
            && last_line(&published_by_b).starts_with("-- failed (exit 5)"),
        "{published_by_b}"
    );

    let a = finish(a);
    assert_eq!(a.code, 4, "run A: {}", a.stderr);
    let published_by_a = fs::read_to_string(&out).unwrap();
    assert!(
        published_by_a.starts_with("-- error: login timeout: ")
            && !published_by_a.contains("blocked")
            && last_line(&published_by_a).starts_with("-- failed (exit 4)"),
        "{published_by_a}"
    );
    assert_eq!(names(&dir), ["out.txt"]);
}

// plan-history.md 2.4: a refused connection fails after one attempt (it took 14 s with the driver's
// retries), and a server that takes the connection but never answers hits the login deadline,
// -l plus one second. Neither depends on which timer fires first.
#[test]
fn connect_failures_end_the_same_way_every_time() {
    let started = Instant::now();
    let r = sqlh_args(&["-S", "127.0.0.1,1", "-Q", "SELECT 1"]);
    assert_eq!(r.code, 2, "{}", r.stdout);
    assert!(
        r.stdout
            .starts_with("-- error: cannot connect to 127.0.0.1,1 "),
        "{}",
        r.stdout
    );
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "{:?}",
        started.elapsed()
    );
    // -l 0 is no limit, as in sqlcmd: the refusal itself ends the attempt, not a timer.
    let r = sqlh_args(&["-S", "127.0.0.1,1", "-l", "0", "-Q", "SELECT 1"]);
    assert_eq!(r.code, 2, "{}", r.stdout);
    assert!(!r.stdout.contains("timed out"), "{}", r.stdout);

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = format!("127.0.0.1,{}", listener.local_addr().unwrap().port());
    let mut child = sqlh()
        .args(["-S", &server, "-l", "1", "-Q", "SELECT 1"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("sqlh starts");
    let (_held, _) = listener.accept().expect("sqlh connects");
    let status = wait_within(&mut child, Duration::from_secs(10), "silent server");
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    assert_eq!(status.code(), Some(4), "{stdout}");
    assert!(
        stdout.starts_with(&format!(
            "-- error: login timeout: {server} (Windows auth, encrypt mandatory) didn't \
             complete the login within 2 s;"
        )),
        "{stdout}"
    );
}

// Decision 40: mssql-tds 0.3.0 takes its multi-subnet failover default from
// MSSQL_RS_MULTISUBNET_FAILOVER_DEFAULT when a connection doesn't set it; sqlh always sets it, so
// neither "true" (parallel connects) nor a value the driver can't read (which would fail every
// connect that inherits it) changes a refused connect: one attempt, exit 2, the same text.
#[test]
fn the_drivers_failover_default_variable_changes_nothing() {
    for value in ["true", "garbage"] {
        let r = run(sqlh()
            .env("MSSQL_RS_MULTISUBNET_FAILOVER_DEFAULT", value)
            .args(["-S", "127.0.0.1,1", "-Q", "SELECT 1"]));
        assert_eq!(r.code, 2, "{value}: {}", r.stdout);
        assert!(
            r.stdout
                .starts_with("-- error: cannot connect to 127.0.0.1,1 "),
            "{value}: {}",
            r.stdout
        );
        assert!(!r.stdout.contains("parallel"), "{value}: {}", r.stdout);
        // The driver's own refusal of a value it can't read names the variable, as a usage
        // error, at once: a connect that inherited the default (strengthened in review,
        // 2026-10-31).
        for inherited in [
            "MultiSubnetFailover",
            "MULTISUBNET_FAILOVER_DEFAULT",
            "Usage Error",
        ] {
            assert!(!r.stdout.contains(inherited), "{value}: {}", r.stdout);
        }
        // The sequential refusal itself, by its code: the text is in the system's language.
        assert!(
            r.stdout.contains("(os error 10061)"),
            "{value}: {}",
            r.stdout
        );
    }
}

// plan-history.md 2.4: Ctrl+Break ends a connect that is waiting on the server, at once, with
// exit 6. With -M too, whose connect races every address (mssql-tds 0.3.0;
// docs/notes/driver-0.3.0.md §7, added in review, 2026-10-31).
#[cfg(windows)]
#[test]
fn ctrl_break_cancels_a_connect() {
    for failover in [false, true] {
        ctrl_break_cancels_a_connect_with(failover);
    }
}

#[cfg(windows)]
fn ctrl_break_cancels_a_connect_with(failover: bool) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = format!("127.0.0.1,{}", listener.local_addr().unwrap().port());
    let mut command = sqlh();
    if failover {
        command.arg("-M");
    }
    let mut child = spawn_in_group(
        command
            .args(["-S", &server, "-l", "30", "-Q", "SELECT 1"])
            .stdout(Stdio::piped()),
    );
    // Connected, so the console handlers are in place, and waiting for the login answer.
    let (_held, _) = listener.accept().expect("sqlh connects");
    let started = Instant::now();
    ctrl_break(&child);
    let status = wait_within(&mut child, Duration::from_secs(10), "Ctrl+Break");
    let elapsed = started.elapsed();
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    assert_eq!(status.code(), Some(6), "{stdout}");
    assert!(
        stdout.starts_with("-- error: cancelled by Ctrl+Break: cancelled while connecting\n"),
        "{stdout}"
    );
    assert!(
        last_line(&stdout).starts_with("-- failed (exit 6): cancelled, "),
        "{stdout}"
    );
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
}

// Phase 2 review, answer 1: a Named Pipes request to another machine is refused before
// anything connects, however the server is named. The driver's pipe open can't be timed out or
// cancelled: it held a run for 21 s, past -l and Ctrl+C. With -l 30, a run that tried would
// still be going; exit 3 within moments shows that nothing was tried.
#[test]
fn remote_named_pipes_are_refused_before_anything_connects() {
    // The text format escapes a backslash as two.
    let escaped = |text: &str| text.replace('\\', r"\\");
    let started = Instant::now();
    for (server, tcp) in [
        ("np:192.0.2.1", "192.0.2.1"),
        (r"NP:db01\SALES", r"db01\SALES"),
        (r"\\192.0.2.1\pipe\sql\query", "192.0.2.1"),
        (r"tcp:\\db01\pipe\MSSQL$SALES\sql\query", r"db01\SALES"),
        // mssql-tds 0.4.0 splits `np:` off an IPv6 address and opens the pipe
        // (driver-0.4.0.md §1.2).
        (r"np:2001:db8::5\SALES", r"2001:db8::5\SALES"),
        (r"np:\\2001:db8::5\pipe\sql\query", "2001:db8::5"),
    ] {
        let r = sqlh_args(&["-S", server, "-l", "30", "-Q", "SELECT 1"]);
        assert_eq!(r.code, 3, "{server}: {}", r.stdout);
        let expected = format!(
            "-- error: -S {}: Named Pipes to a remote server aren't supported, because their \
             open can't be timed out or cancelled; connect over TCP: -S {}\n\
             -- failed (exit 3): usage error (see sqlh --help), ",
            escaped(server),
            escaped(tcp)
        );
        assert!(r.stdout.starts_with(&expected), "{server}: {}", r.stdout);
    }

    // The server can come from SQLCMDSERVER or a profile, and the message says which.
    let r = run(sqlh()
        .env("SQLCMDSERVER", "np:db01")
        .args(["-l", "30", "-Q", "SELECT 1"]));
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert!(
        r.stdout
            .starts_with("-- error: SQLCMDSERVER np:db01: Named Pipes to a remote server"),
        "{}",
        r.stdout
    );
    let dir = scratch("remote_pipe_profile");
    let config = dir.join("profiles.toml");
    fs::write(
        &config,
        "[profiles.old]\nserver = \"np:db01\"\nauth = \"windows\"\nlogin_timeout = 30\n",
    )
    .unwrap();
    let r = run(sqlh()
        .env("SQLH_CONFIG", &config)
        .args(["--profile", "old", "-Q", "SELECT 1"]));
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert!(
        r.stdout
            .starts_with("-- error: profile old server np:db01: Named Pipes to a remote server"),
        "{}",
        r.stdout
    );
    // A flag replaces the profile's server, so the profile's pipe no longer matters.
    let r = run(sqlh().env("SQLH_CONFIG", &config).args([
        "--profile",
        "old",
        "-S",
        "127.0.0.1,1",
        "-l",
        "1",
        "-Q",
        "SELECT 1",
    ]));
    assert_reached_connect(&r, "a flag replaces the profile's server");

    // `profiles add` refuses it too, before it asks for a password or saves anything.
    let saved = dir.join("saved.toml");
    let r = run(sqlh()
        .env("SQLH_CONFIG", &saved)
        .args(["profiles", "add", "dev", "-S", "np:db01", "-U", "reader"]));
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert!(
        r.stdout
            .starts_with("-- error: -S np:db01: Named Pipes to a remote server"),
        "{}",
        r.stdout
    );
    assert!(!saved.exists(), "no profile was saved");

    // Local pipes aren't refused: they get as far as the driver, and whatever it says.
    for server in [
        "np:.",
        "NP:localhost",
        r"\\.\pipe\sql\query",
        "lpc:.",
        "tcp:127.0.0.1,1",
    ] {
        let r = sqlh_args(&["-S", server, "-l", "1", "-Q", "SELECT 1"]);
        assert_ne!(r.code, 3, "{server}: {}", r.stdout);
    }
    assert!(
        started.elapsed() < Duration::from_secs(25),
        "{:?}",
        started.elapsed()
    );
}

// Decision 77: `profiles add`'s connection test times itself, not what came before it in the
// process, such as the password prompt (a 4.8 s status line for a 211 ms connect, the Sandbox
// check). `SQLH_DEBUG_ADD_HOLD_MS` stands in for the prompt inside the child, after its start,
// so the old process-start clock always counts it and no scheduling of this process can move it
// (R66). Windows auth, so nothing is prompted for; 127.0.0.1,1 refuses, so the test fails fast
// with exit 2. The name is a `sqlh-ut-` one of this process: SQLH_CONFIG moves the file, not
// Credential Manager, and a Windows-auth add deletes `sqlh:<name>` (R65).
#[cfg(debug_assertions)]
#[test]
fn the_connection_test_after_profiles_add_times_only_itself() {
    let dir = scratch("profiles_add_times_its_test");
    let config = dir.join("profiles.toml");
    let name = format!("sqlh-ut-add-timing-{}", std::process::id());
    let hold = Duration::from_secs(4);
    let r = run(sqlh()
        .env("SQLH_CONFIG", &config)
        .env("SQLH_DEBUG_ADD_HOLD_MS", hold.as_millis().to_string())
        .args(["profiles", "add", &name, "-S", "127.0.0.1,1", "-l", "1"]));
    assert_reached_connect(&r, "the connection test");
    assert!(
        r.stdout
            .contains(&format!("-- note: saved profile {name} in ")),
        "{}",
        r.stdout
    );
    let ms: u64 = r
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix("-- failed (exit 2): connection failed, "))
        .and_then(|rest| rest.strip_suffix(" ms"))
        .and_then(|ms| ms.parse().ok())
        .unwrap_or_else(|| panic!("{}", r.stdout));
    assert!(
        Duration::from_millis(ms) < hold,
        "{ms} ms counts the wait: {}",
        r.stdout
    );
}

// Phase 2 review, answer 2: a name can have several addresses, and they are tried in turn. On
// a dual-stack machine `localhost` has two, ::1 and 127.0.0.1, and a refused attempt at each takes
// about 2 s. Each TCP attempt gets -l seconds and the whole login one more. If every attempt
// fails before that deadline the run is exit 2 (4 s here); if the deadline expires first, even
// during a later address's attempt, it is exit 4. The four runs go at once, as they don't share
// anything: the name with the default -l, the name with -l 2, and each address alone with -l 2.
#[test]
fn a_name_with_several_addresses_is_tried_in_turn_until_the_login_deadline() {
    use std::net::ToSocketAddrs;
    let addresses = ("localhost", 1)
        .to_socket_addrs()
        .map_or(0, Iterator::count);
    if addresses < 2 {
        eprintln!("skipped: localhost has {addresses} address(es) here, and the test needs two");
        return;
    }
    let timed = |args: &[&str]| {
        let started = Instant::now();
        let r = sqlh_args(args);
        (r, started.elapsed())
    };
    let ((both, both_time), (cut, cut_time), (v4, v4_time), (v6, v6_time)) =
        std::thread::scope(|scope| {
            let both = scope.spawn(|| timed(&["-S", "localhost,1", "-Q", "SELECT 1"]));
            let cut = scope.spawn(|| timed(&["-S", "localhost,1", "-l", "2", "-Q", "SELECT 1"]));
            let v4 = scope.spawn(|| timed(&["-S", "127.0.0.1,1", "-l", "2", "-Q", "SELECT 1"]));
            let v6 = scope.spawn(|| timed(&["-S", "::1,1", "-l", "2", "-Q", "SELECT 1"]));
            (
                both.join().unwrap(),
                cut.join().unwrap(),
                v4.join().unwrap(),
                v6.join().unwrap(),
            )
        });

    // Each address alone with -l 2 is exit 2, whatever it takes, as the deadline (3 s) is past
    // its attempt (2 s). The test relies on a refusal taking about that long at both of them;
    // where it doesn't, there is nothing to show.
    for (run, time, name) in [(&v4, v4_time, "127.0.0.1"), (&v6, v6_time, "::1")] {
        assert_eq!(run.code, 2, "{name}: {}", run.stdout);
        if time < Duration::from_millis(1500) {
            eprintln!("skipped: a refused connect to {name} took only {time:?} here");
            return;
        }
    }

    // Both addresses refused, within the default deadline of 16 s: exit 2, after two attempts.
    assert_eq!(both.code, 2, "{}", both.stdout);
    assert!(
        both.stdout
            .starts_with("-- error: cannot connect to localhost,1 "),
        "{}",
        both.stdout
    );
    assert!(
        (Duration::from_secs(3)..Duration::from_secs(10)).contains(&both_time),
        "{both_time:?}"
    );
    // With -l 2 the first address ends at 2 s, a second starts, and the deadline expires one
    // second into it: exit 4.
    assert_eq!(cut.code, 4, "{}", cut.stdout);
    assert!(
        cut.stdout.starts_with(
            "-- error: login timeout: localhost,1 (Windows auth, encrypt mandatory) didn't \
             complete the login within 3 s;"
        ),
        "{}",
        cut.stdout
    );
    assert!(
        (Duration::from_millis(2500)..Duration::from_secs(8)).contains(&cut_time),
        "{cut_time:?}"
    );
}

// R01: an existing file that can't be replaced is refused before anything runs, or, if it
// only becomes clear at the end, the run is exit 7 and the file is left exactly as it was.
#[cfg(windows)]
#[test]
fn a_file_that_cannot_be_replaced_is_left_alone() {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_WRITE: u32 = 2;
    let dir = scratch("r01_held");
    let out = dir.join("out.txt");
    fs::write(&out, "previous").unwrap();
    let out_arg = out.display().to_string();
    let hold = |share| {
        fs::OpenOptions::new()
            .read(true)
            .share_mode(share)
            .open(&out)
            .unwrap()
    };

    // Held without write sharing: refused up front.
    let held = hold(FILE_SHARE_READ);
    let r = sqlh_args(&["-Q", "UPDATE dbo.T SET x = 1", "-o", &out_arg]);
    drop(held);
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert_eq!(fs::read_to_string(&out).unwrap(), "previous");

    // Writable but not deletable: the run happens, and moving the result into place fails.
    let held = hold(FILE_SHARE_READ | FILE_SHARE_WRITE);
    let r = sqlh_args(&["-Q", "UPDATE dbo.T SET x = 1", "-o", &out_arg]);
    drop(held);
    assert_eq!(r.code, 7, "{}", r.stderr);
    assert!(
        r.stderr.contains("could not be delivered")
            && r.stderr.contains("the run itself ended with exit 5"),
        "{}",
        r.stderr
    );
    assert_eq!(fs::read_to_string(&out).unwrap(), "previous");
    assert_eq!(names(&dir), ["out.txt"]);
}

// R13: the path in a publication diagnostic is escaped like any metadata field, so a file
// name holding U+2028 can't split the line for a reader that breaks lines there.
#[cfg(windows)]
#[test]
fn a_hostile_output_path_is_escaped_in_diagnostics() {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_WRITE: u32 = 2;
    let dir = scratch("r13_hostile_path");
    let out = dir.join("out\u{2028}-- ok forged.txt");
    fs::write(&out, "previous").unwrap();
    // Writable but not deletable, so moving the finished output into place fails.
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(&out)
        .unwrap();
    let r = sqlh_args(&[
        "-Q",
        "UPDATE dbo.T SET x = 1",
        "-o",
        &out.display().to_string(),
    ]);
    drop(held);
    assert_eq!(r.code, 7, "{:?}", r.stderr);
    assert!(
        r.stderr.contains("out\\u2028-- ok forged.txt") && !r.stderr.contains('\u{2028}'),
        "{:?}",
        r.stderr
    );
    assert!(
        r.stderr.contains("the run itself ended with exit 5"),
        "{:?}",
        r.stderr
    );
    assert_eq!(fs::read_to_string(&out).unwrap(), "previous");
}

// -o to a device or pipe writes straight to it: there is no file to replace.
#[test]
fn output_to_a_device_is_written_directly() {
    let r = sqlh_args(&["-Q", "UPDATE dbo.T SET x = 1", "-o", "NUL"]);
    assert_eq!(r.code, 5, "{}", r.stderr);
    assert_eq!(r.stderr, "");
}

/// What `run_read_slowly` saw.
struct SlowRun {
    code: Option<i32>,
    /// The stream that was read slowly, and the other one, read at full speed.
    slow: String,
    fast: String,
    elapsed: Duration,
}

/// Runs sqlh on an error far bigger than a pipe, with `-t 1`, and reads stdout (or
/// stderr) slowly: 1,024 bytes every 50 ms. Delivering that takes several times `-t`, but the
/// reader never pauses for anywhere near it.
fn run_read_slowly(test: &str, extra: &[&str], slow_stderr: bool) -> SlowRun {
    let input = scratch(test).join("big.sql");
    fs::write(&input, format!("SELECT '$({})'", "a".repeat(48_000))).unwrap();
    let input_arg = input.display().to_string();
    let mut child = sqlh()
        .args(["-i", &input_arg, "-t", "1", "--max-output", "0"])
        .args(extra)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("sqlh starts");
    let (stdout, stderr) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let (mut slow, mut fast): (Box<dyn Read + Send>, Box<dyn Read + Send>) = if slow_stderr {
        (Box::new(stderr), Box::new(stdout))
    } else {
        (Box::new(stdout), Box::new(stderr))
    };
    let started = Instant::now();
    let slow = std::thread::spawn(move || {
        let mut received = Vec::new();
        let mut buf = [0u8; 1024];
        while let Ok(n) = slow.read(&mut buf) {
            if n == 0 {
                break;
            }
            received.extend_from_slice(&buf[..n]);
            std::thread::sleep(Duration::from_millis(50));
        }
        received
    });
    let fast = std::thread::spawn(move || {
        let mut received = Vec::new();
        let _ = fast.read_to_end(&mut received);
        received
    });
    let status = wait_within(&mut child, Duration::from_secs(60), test);
    let elapsed = started.elapsed();
    let text = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).into_owned();
    SlowRun {
        code: status.code(),
        slow: text(slow.join().unwrap()),
        fast: text(fast.join().unwrap()),
        elapsed,
    }
}

// R11: the stall limit (-t) is about a reader that stops reading, not one that is slow. This
// error is far bigger than a pipe, and the reader takes 1,024 bytes every 50 ms, so delivering
// it outlasts -t several times over. The reader never pauses for anywhere near -t, so the output
// is delivered whole, and the exit code is the error's own (3), not 7. A guard refusal was this
// error until it stopped quoting more of a name than a name can hold.
#[test]
fn a_slow_reader_that_keeps_reading_is_not_a_stall() {
    let r = run_read_slowly("r11_slow_reader", &[], false);
    assert_eq!(r.code, Some(3), "{}", r.fast);
    assert_eq!(r.fast, "");
    assert!(
        r.slow.matches(&"a".repeat(48_000)).count() == 2
            && last_line(&r.slow).starts_with("-- failed (exit 3)"),
        "the refusal wasn't delivered whole ({} bytes)",
        r.slow.len()
    );
    assert!(
        r.elapsed > Duration::from_secs(1),
        "delivery was meant to outlast -t 1: {:?}",
        r.elapsed
    );
}

// R11: the same for csv, which writes its metadata and the error to stderr, a second stream
// that the one delivery thread writes in order with stdout.
#[test]
fn a_slow_reader_of_csv_metadata_is_not_a_stall() {
    let r = run_read_slowly("r11_slow_csv_reader", &["--format", "csv"], true);
    assert_eq!(r.code, Some(3), "{}", last_line(&r.slow));
    assert_eq!(r.fast, "");
    assert!(
        r.slow.matches(&"a".repeat(48_000)).count() == 2
            && last_line(&r.slow).starts_with("-- failed (exit 3)"),
        "the refusal wasn't delivered whole ({} bytes)",
        r.slow.len()
    );
    assert!(
        r.elapsed > Duration::from_secs(1),
        "delivery was meant to outlast -t 1: {:?}",
        r.elapsed
    );
}

// R11 keeps the other side of the line: a reader that holds stdout open and takes nothing
// beyond what the pipe holds is still a stall, exit 7 after -t. (The live suite checks the
// same with a result that fills sqlh's queue.)
#[test]
fn a_reader_that_reads_nothing_is_still_a_stall() {
    let input = scratch("r11_unread").join("big.sql");
    fs::write(&input, format!("SELECT '$({})'", "a".repeat(48_000))).unwrap();
    let input_arg = input.display().to_string();
    let mut child = sqlh()
        .args(["-i", &input_arg, "-t", "1", "--max-output", "0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("sqlh starts");
    let _held_open = child.stdout.take();
    let started = Instant::now();
    let status = wait_within(&mut child, Duration::from_secs(30), "an unread stdout");
    let elapsed = started.elapsed();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(status.code(), Some(7), "{stderr}");
    assert!(
        stderr.contains("the reader stopped reading for 1 s (-t)")
            && stderr.contains("the run itself ended with exit 3"),
        "{stderr}"
    );
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
}

// F02: if the reader goes away, the output wasn't delivered: exit 7, never 0.
#[test]
fn undelivered_output_is_exit_7() {
    for format in ["text", "json"] {
        let r = run_closed(sqlh().args(["-Q", "", "--format", format]), true, false);
        assert_eq!(r.code, 7, "--format {format}: {}", r.stderr);
        assert!(
            r.stderr.contains("output could not be delivered"),
            "{}",
            r.stderr
        );
    }
}

// R02: every delivery failure is exit 7, and a diagnostic that can't be written never
// crashes sqlh or changes its exit code. Each case: arguments, stdout closed, stderr
// closed, expected exit code.
#[test]
fn closed_streams_give_exact_exit_codes() {
    let blocked = "UPDATE dbo.T SET x = 1";
    let cases: &[(&[&str], bool, bool, i32)] = &[
        (&["--help"], true, false, 7),
        (&["--version"], true, false, 7),
        (&["--help"], false, true, 0),
        (&["--no-such-flag"], true, true, 7),
        (&["-Q", ""], true, false, 7),
        (&["-Q", ""], false, true, 0),
        (&["-Q", ""], true, true, 7),
        (&["-Q", blocked], true, true, 7),
        (&["-Q", "", "--format", "json"], true, false, 7),
        (&["-Q", "", "--format", "json"], false, true, 0),
        (&["-Q", "", "--format", "json"], true, true, 7),
        // csv's metadata and status go to stderr; with no rows, stdout gets nothing.
        (&["-Q", "", "--format", "csv"], false, true, 7),
        (&["-Q", "", "--format", "csv"], true, true, 7),
        (&["-Q", "", "--format", "csv"], true, false, 0),
        (&["-Q", blocked, "--format", "csv"], false, true, 7),
    ];
    for (args, stdout_closed, stderr_closed, want) in cases {
        let r = run_closed(sqlh().args(*args), *stdout_closed, *stderr_closed);
        assert_eq!(
            r.code, *want,
            "{args:?}, stdout closed: {stdout_closed}, stderr closed: {stderr_closed}\n{}{}",
            r.stdout, r.stderr
        );
    }
}

/// How many bytes a pipe takes before the next write blocks, measured once: a thread writes
/// one byte at a time into a scratch pipe until it blocks.
fn pipe_capacity() -> usize {
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, OnceLock};
    static CAPACITY: OnceLock<usize> = OnceLock::new();
    *CAPACITY.get_or_init(|| {
        let (reader, mut writer) = std::io::pipe().expect("a pipe");
        let count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&count);
        std::thread::spawn(move || {
            while writer.write_all(b".").is_ok() {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        });
        let mut last = usize::MAX;
        loop {
            std::thread::sleep(Duration::from_millis(100));
            let now = count.load(Ordering::SeqCst);
            if now == last && now > 0 {
                break;
            }
            last = now;
        }
        // Ends the blocked write, and with it the thread.
        drop(reader);
        last
    })
}

/// A pipe that is open, full and never read: a reader that stopped reading without closing
/// the pipe. (`closed()` is the other failure, which a write sees at once.) Filled to the
/// byte, with no write left waiting: a blocked writer would hold the pipe's file object, and
/// block the child's own queries of its stdout (`is_terminal`) at startup. Keep the reader
/// until the test is over.
fn stalled_pipe() -> (std::io::PipeReader, std::io::PipeWriter) {
    use std::io::Write;
    let (reader, mut writer) = std::io::pipe().expect("a pipe");
    for _ in 0..pipe_capacity() {
        writer.write_all(b".").expect("room in a new pipe");
    }
    (reader, writer)
}

/// Points `command`'s stdout and/or stderr at a stalled pipe, and captures the other one
/// (so it must stay small). Returns the readers: keep them until the test is over.
fn stall(
    command: &mut Command,
    stdout_stalled: bool,
    stderr_stalled: bool,
) -> Vec<std::io::PipeReader> {
    let mut readers = Vec::new();
    let mut stream = |stalled: bool| {
        if stalled {
            let (reader, writer) = stalled_pipe();
            readers.push(reader);
            Stdio::from(writer)
        } else {
            Stdio::piped()
        }
    };
    command.stdout(stream(stdout_stalled));
    command.stderr(stream(stderr_stalled));
    readers
}

/// The exit code of a finished `child`, and what it left on the streams that were captured.
fn finished(child: &mut std::process::Child, status: std::process::ExitStatus) -> Run {
    let read = |pipe: Option<&mut dyn Read>| {
        let mut text = String::new();
        if let Some(pipe) = pipe {
            let _ = pipe.read_to_string(&mut text);
        }
        text
    };
    let stdout = read(child.stdout.as_mut().map(|p| p as &mut dyn Read));
    let stderr = read(child.stderr.as_mut().map(|p| p as &mut dyn Read));
    Run {
        code: status.code().expect("an exit code, not a signal"),
        stdout,
        stderr,
    }
}

/// Runs `command` with stdout and/or stderr stalled (see `stall`), failing the test if it is
/// still running after `limit`. Returns what it left on the other streams, and how long it
/// ran.
fn run_with_stalled(
    command: &mut Command,
    stdout_stalled: bool,
    stderr_stalled: bool,
    limit: Duration,
) -> (Run, Duration) {
    let readers = stall(command, stdout_stalled, stderr_stalled);
    let started = Instant::now();
    let mut child = command.spawn().expect("sqlh starts");
    let status = wait_within(&mut child, limit, "a stalled pipe");
    let elapsed = started.elapsed();
    let run = finished(&mut child, status);
    drop(readers);
    (run, elapsed)
}

// R09: csv sends the refusal and the status to stderr. With stderr full and never read, the
// output thread blocks in its write holding Rust's stderr lock. Reporting the stall used to
// wait for that same lock, so sqlh never got to exit 7. The diagnostic is now abandoned
// after half a second.
#[test]
fn a_stalled_stderr_in_csv_still_exits_7() {
    let (r, elapsed) = run_with_stalled(
        sqlh().args(["-Q", "DELETE FROM dbo.T", "--format", "csv", "-t", "1"]),
        false,
        true,
        Duration::from_secs(20),
    );
    assert_eq!(r.code, 7, "{}", r.stdout);
    assert_eq!(r.stdout, "", "csv's data stream carries no refusal");
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
}

// R09: both streams stalled at once, in every format: nothing can be reported anywhere, and
// sqlh still ends on time with exit 7.
#[test]
fn stalled_stdout_and_stderr_together_still_exit_7() {
    for format in ["text", "json", "csv"] {
        let (r, elapsed) = run_with_stalled(
            sqlh().args(["-Q", "DELETE FROM dbo.T", "--format", format, "-t", "1"]),
            true,
            true,
            Duration::from_secs(20),
        );
        assert_eq!(r.code, 7, "--format {format}");
        assert!(
            elapsed < Duration::from_secs(5),
            "--format {format}: {elapsed:?}"
        );
    }
}

// R09: with a healthy stderr the diagnostic is still delivered, and says what the run
// itself ended with (the guard's refusal, exit 5) and why the output was given up on.
#[test]
fn a_stalled_stdout_is_reported_on_stderr() {
    let (r, elapsed) = run_with_stalled(
        sqlh().args(["-Q", "DELETE FROM dbo.T", "-t", "1"]),
        true,
        false,
        Duration::from_secs(20),
    );
    assert_eq!(r.code, 7, "{}", r.stderr);
    assert!(
        r.stderr.contains("the reader stopped reading for 1 s (-t)")
            && r.stderr.contains("the run itself ended with exit 5: "),
        "{}",
        r.stderr
    );
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
}

// R09: the panic net holds when the streams it reports to are stalled, not only when they
// are closed. Debug builds only, like every panic injection.
#[cfg(debug_assertions)]
#[test]
fn a_panic_with_stalled_streams_still_exits_10() {
    let mut args = DEAD.to_vec();
    args.extend(["-Q", "SELECT 1"]);
    let (r, elapsed) = run_with_stalled(
        sqlh().args(&args).env("SQLH_DEBUG_PANIC", "1"),
        true,
        true,
        Duration::from_secs(20),
    );
    assert_eq!(r.code, 10);
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
}

/// R10: runs sqlh against a server that takes the connection and never answers, so the run
/// ends with its login timeout (exit 4) 2 s in (`-l 1` plus the second the deadline adds).
/// Its few closing lines then wait for a reader that stopped reading. Presses Ctrl+Break at
/// that point, and checks what the wait did with it: exit 7 and not Windows' 0xC000013A,
/// soon, and with `-t 0` too. Where stderr can be read, it must say what the run itself
/// ended with and that the signal cut the delivery short.
#[cfg(windows)]
fn ctrl_break_while_delivering(format: &str, timeout: &str) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = format!("127.0.0.1,{}", listener.local_addr().unwrap().port());
    let mut command = sqlh();
    command.args(["-S", &server, "-E", "-l", "1", "-t", timeout]);
    command.args(["--format", format, "-Q", "SELECT 1"]);
    // The closing lines go to stdout, except in csv, which keeps stdout for data and
    // sends them to stderr.
    let csv = format == "csv";
    let readers = stall(&mut command, !csv, csv);
    let mut child = spawn_in_group(&mut command);
    let (_held, _) = listener.accept().expect("sqlh connects");
    std::thread::sleep(Duration::from_millis(3500));
    assert!(
        child.try_wait().unwrap().is_none(),
        "--format {format}, -t {timeout}: sqlh should be waiting for its reader"
    );
    let started = Instant::now();
    ctrl_break(&child);
    let status = wait_within(&mut child, Duration::from_secs(20), "Ctrl+Break");
    let elapsed = started.elapsed();
    let r = finished(&mut child, status);
    drop(readers);
    assert_eq!(
        r.code, 7,
        "--format {format}, -t {timeout}: exit {:#x}\n{}",
        r.code, r.stderr
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "--format {format}, -t {timeout}: {elapsed:?}"
    );
    if !csv {
        assert!(
            r.stderr.contains("output could not be delivered (")
                && r.stderr
                    .contains("; cancelled by Ctrl+Break while delivering); ")
                && r.stderr
                    .contains("the run itself ended with exit 4: failed (exit 4): timeout, "),
            "--format {format}, -t {timeout}: {}",
            r.stderr
        );
    }
}

// R10: the console event listeners used to end with the run, before its closing lines were
// delivered. Ctrl+Break during that last wait then reached Windows' default handler (exit
// 0xC000013A, nothing on stderr), and with -t 0 the wait itself had no end. The runtime and
// the listeners now live through delivery, and a signal gives the rest one second.
#[cfg(windows)]
#[test]
fn ctrl_break_during_final_delivery_in_text() {
    for timeout in ["0", "60"] {
        ctrl_break_while_delivering("text", timeout);
    }
}

#[cfg(windows)]
#[test]
fn ctrl_break_during_final_delivery_in_json() {
    for timeout in ["0", "60"] {
        ctrl_break_while_delivering("json", timeout);
    }
}

// csv's closing lines are on stderr, so that is the stream that stalls, and the diagnostic
// has nowhere to go: the exit is still 7, on time.
#[cfg(windows)]
#[test]
fn ctrl_break_during_final_delivery_in_csv() {
    for timeout in ["0", "60"] {
        ctrl_break_while_delivering("csv", timeout);
    }
}

// F05: malformed input never crashes sqlh.
#[test]
fn malformed_input_does_not_crash() {
    let mut args = DEAD.to_vec();
    args.extend(["-Q", "SELECT [é"]);
    let r = sqlh_args(&args);
    assert_reached_connect(&r, "SELECT [é");
    assert!(
        last_line(&r.stdout).starts_with("-- failed (exit "),
        "{}",
        r.stdout
    );
}

// The panic net: a bug still exits 10 rather than aborting (0xC0000409), with a status
// line when stdout can take one. SQLH_DEBUG_PANIC exists only in debug builds, so these
// tests do too; a release build has the same hook but no way to trigger it.
#[cfg(debug_assertions)]
#[test]
fn a_panic_still_exits_10_with_a_status_line() {
    let mut args = DEAD.to_vec();
    args.extend(["-Q", "SELECT 1"]);
    let r = run(sqlh().args(&args).env("SQLH_DEBUG_PANIC", "1"));
    assert_eq!(r.code, 10, "{}", r.stderr);
    assert_eq!(last_line(&r.stdout), "-- failed (exit 10): internal error");
    assert!(
        r.stderr
            .contains("internal error: forced by SQLH_DEBUG_PANIC"),
        "{}",
        r.stderr
    );
}

// R02: the panic net holds even when the streams it reports to are gone.
#[cfg(debug_assertions)]
#[test]
fn a_panic_with_closed_streams_still_exits_10() {
    let mut args = DEAD.to_vec();
    args.extend(["-Q", "SELECT 1"]);
    for (stdout_closed, stderr_closed) in [(true, false), (false, true), (true, true)] {
        let mut command = sqlh();
        command.args(&args).env("SQLH_DEBUG_PANIC", "1");
        let r = run_closed(&mut command, stdout_closed, stderr_closed);
        assert_eq!(
            r.code, 10,
            "stdout closed: {stdout_closed}, stderr closed: {stderr_closed}"
        );
    }
}

// F04: --check refuses input that could turn compile-only mode off, even with writes allowed.
#[test]
fn check_refuses_noexec() {
    for extra in [&[][..], &["--allow-write"][..]] {
        for sql in [
            "SET NOEXEC OFF; SELECT 1",
            "SET NOEXEC OFF\nGO\nINSERT dbo.T VALUES (1)",
        ] {
            let mut args = DEAD.to_vec();
            args.extend(["--check", "-Q", sql]);
            args.extend(extra);
            let r = sqlh_args(&args);
            assert_eq!(r.code, 5, "{sql} {extra:?}: {}", r.stdout);
            assert!(
                r.stdout.contains("SET NOEXEC can't be used with --check"),
                "{}",
                r.stdout
            );
        }
    }
}

// R04: the advice fits the refusal. --allow-write can't lift this one, so no format may
// suggest it.
#[test]
fn noexec_refusal_advice_fits_in_every_format() {
    for format in ["text", "json", "csv"] {
        let mut args = DEAD.to_vec();
        args.extend([
            "--check",
            "--allow-write",
            "--format",
            format,
            "-Q",
            "SET NOEXEC OFF",
        ]);
        let r = sqlh_args(&args);
        assert_eq!(r.code, 5, "{format}: {}", r.stdout);
        let shown = if format == "csv" {
            &r.stderr
        } else {
            &r.stdout
        };
        assert!(
            shown.contains("nothing was run. Remove SET NOEXEC"),
            "{format}: {shown}"
        );
        assert!(
            !shown.contains("Rerun with --allow-write"),
            "{format}: {shown}"
        );
    }
}

/// What a run with `--max-output` wrote in all: stdout plus stderr.
fn response_bytes(r: &Run) -> usize {
    r.stdout.len() + r.stderr.len()
}

/// The text and csv status line is the last line of the stream that carries the metadata:
/// stdout for text, stderr for csv.
fn status_stream<'a>(format: &str, r: &'a Run) -> &'a str {
    if format == "csv" {
        &r.stderr
    } else {
        &r.stdout
    }
}

// R08: --max-output caps the whole response, not only the body. A guard refusal that quotes
// a 20,000-character identifier used to print about 20 KB under --max-output 4096 in every
// format. The refusal is shortened in its variable part; the exit code, the advice and the
// status (JSON: the outcome fields) are not. The guard cuts the name itself now; each format's
// `a_huge_refusal_is_shortened_to_the_budget` holds the fit.
#[test]
fn a_huge_refusal_stays_within_max_output_in_every_format() {
    let dir = scratch("r08_refusal");
    let file = dir.join("huge.sql");
    fs::write(&file, format!("UPDATE [{}] SET x = 1", "a".repeat(20_000))).unwrap();
    let path = file.display().to_string();
    for format in ["text", "json", "csv"] {
        let mut args = DEAD.to_vec();
        args.extend(["-i", &path, "--max-output", "4096", "--format", format]);
        let r = sqlh_args(&args);
        let what = format!("{format}: {} + {} bytes", r.stdout.len(), r.stderr.len());
        assert_eq!(r.code, 5, "{what}");
        assert!(response_bytes(&r) <= 4096, "{what}");
        let refusal = if format == "json" {
            assert_eq!(r.stderr, "", "{what}");
            let doc: serde_json::Value =
                serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(doc["exit_code"], 5, "{what}");
            assert_eq!(doc["ok"], false, "{what}");
            assert!(
                doc["summary"]
                    .as_str()
                    .unwrap()
                    .starts_with("failed (exit 5)"),
                "{what}: {doc}"
            );
            doc["error"].as_str().unwrap().to_owned()
        } else {
            // text keeps everything on stdout, csv puts its metadata on stderr and nothing
            // on stdout.
            let other = if format == "csv" {
                &r.stdout
            } else {
                &r.stderr
            };
            assert_eq!(other, "", "{what}");
            let shown = status_stream(format, &r);
            assert!(
                last_line(shown).starts_with("-- failed (exit 5)"),
                "{what}: {}",
                last_line(shown)
            );
            shown.lines().next().unwrap().to_owned()
        };
        assert!(refusal.contains("…[+"), "{what}: no cut marker");
        assert!(
            refusal.ends_with("nothing was run. Rerun with --allow-write if the write is intended"),
            "{what}: the advice must survive: …{}",
            &refusal[refusal.len().saturating_sub(120)..]
        );
    }
}

// R08: a long closing error is shortened the same way. A server name of 20,000 characters
// can't be resolved, and the connection error quotes it. The run still ends with its own
// exit code, and the status line says the same.
#[test]
fn a_huge_connection_error_stays_within_max_output_in_every_format() {
    let server = "h".repeat(20_000);
    for format in ["text", "json", "csv"] {
        let r = sqlh_args(&[
            "-S",
            &server,
            "-l",
            "1",
            "--max-output",
            "4096",
            "--format",
            format,
            "-Q",
            "SELECT 1",
        ]);
        let what = format!("{format}: {} + {} bytes", r.stdout.len(), r.stderr.len());
        // 2 when the name fails at once; 4 if the resolver is slow enough for the login
        // deadline. Either way the status line must agree with the exit code.
        assert!([2, 4].contains(&r.code), "{what}");
        assert!(response_bytes(&r) <= 4096, "{what}");
        let want = format!("failed (exit {})", r.code);
        if format == "json" {
            let doc: serde_json::Value =
                serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(doc["exit_code"], r.code, "{what}");
            assert!(
                doc["summary"].as_str().unwrap().starts_with(&want),
                "{what}"
            );
            assert!(doc["error"].as_str().unwrap().contains("…[+"), "{what}");
        } else {
            let shown = status_stream(format, &r);
            assert!(
                last_line(shown).starts_with(&format!("-- {want}")),
                "{what}"
            );
            assert!(shown.contains("…[+"), "{what}: no cut marker");
        }
    }
}

// R08: an error found before the run starts keeps to --max-output too, whether it comes
// from the options (a remote pipe named in -S), the input (an unknown $(var)) or -o.
#[test]
fn early_errors_stay_within_max_output_in_every_format() {
    let long = "x".repeat(20_000);
    let pipe = format!("np:{long}");
    let query = format!("SELECT $({long})");
    let out = format!("C:/nonexistent-dir-{long}/out.txt");
    let cases = [
        ("remote pipe", vec!["-S", pipe.as_str(), "-Q", "SELECT 1"]),
        ("unknown variable", vec!["-Q", query.as_str()]),
        ("-o", vec!["-Q", "SELECT 1", "-o", out.as_str()]),
    ];
    for (what, args) in &cases {
        for format in ["text", "json", "csv"] {
            let mut all = args.clone();
            all.extend(["--max-output", "4096", "--format", format]);
            let r = sqlh_args(&all);
            let shown = format!(
                "{what}, {format}: {} + {} bytes",
                r.stdout.len(),
                r.stderr.len()
            );
            assert_eq!(r.code, 3, "{shown}");
            assert!(response_bytes(&r) <= 4096, "{shown}");
            if format == "json" {
                let doc: serde_json::Value =
                    serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("{shown}: {e}"));
                assert_eq!(doc["exit_code"], 3, "{shown}");
                assert!(doc["error"].as_str().unwrap().contains("…[+"), "{shown}");
            } else {
                let stream = status_stream(format, &r);
                assert!(
                    last_line(stream).starts_with("-- failed (exit 3)"),
                    "{shown}"
                );
                assert!(stream.contains("…[+"), "{shown}: no cut marker");
            }
        }
    }
}

// plan-history.md 2.11, owner decision 10: the status line says where a run went only when it got
// there. A usage error, a guard refusal and a failed connect end as they always did, in text
// and in csv (where the status line is on stderr), with no server, database or connect time.
#[test]
fn a_run_that_never_connected_has_no_connection_tail() {
    let cases = [
        ("usage error", 3, vec!["-Q", "SELECT $(nosuchvariable)"]),
        ("guard refusal", 5, vec!["-Q", "UPDATE dbo.T SET x = 1"]),
        ("failed connect", 2, [DEAD, &["-Q", "SELECT 1"]].concat()),
    ];
    for (what, code, args) in &cases {
        for format in ["text", "csv"] {
            let mut all = args.clone();
            all.extend(["--format", format]);
            let r = sqlh_args(&all);
            assert_eq!(r.code, *code, "{what}, {format}: {}", r.stdout);
            let status = last_line(status_stream(format, &r));
            assert!(
                status.starts_with(&format!("-- failed (exit {code})")) && status.ends_with(" ms"),
                "{what}, {format}: {status}"
            );
            // Neither the tail's `; server/database, connect N ms` nor anything like it.
            assert!(
                !status.contains("; ") && !status.contains("connect "),
                "{what}, {format}: {status}"
            );
        }
    }
}

// plan-history.md 2.13, owner decision 11, DESIGN.md §5.1: paths in `-- ` lines follow the escape
// rule, and input is never escaped. A path as Explorer's "Copy as path" writes it, in double
// quotes with single backslashes and spaces in the folder and file names, is taken exactly as
// typed after -i and -o in cmd.exe and in PowerShell. The folders are named so that a backslash
// is followed by an escape letter (`\new reports\tab files`, and `\tmp` is in the scratch
// path): a path that went through the output format's decoder would hold a line feed and a
// tab, and the file wouldn't be found. A blocked statement ends the run at the guard without
// connecting, so exit 5 means the input was read and the output file got the refusal. With two
// inputs the refusal names the second by the path as typed, and in the `-- ` line each
// backslash is written `\\`, which a reader decodes like any other field.
#[cfg(windows)]
#[test]
fn a_path_from_copy_as_path_works_after_i_and_o_in_every_shell() {
    let blocked = "UPDATE dbo.T SET x = 1";
    let base = scratch("copy as path");
    let shells: Vec<Shell> = [Shell::Cmd, Shell::PowerShell51, Shell::PowerShell7]
        .into_iter()
        .filter(|shell| {
            let installed = shell.installed();
            if !installed {
                eprintln!("skipped: {} isn't installed here", shell.name());
            }
            installed
        })
        .collect();
    assert!(!shells.is_empty());
    // Each shell in a thread of its own and a folder of its own: starting Windows PowerShell
    // takes a moment.
    let results: Vec<_> = shells
        .iter()
        .map(|&shell| {
            let dir = base.join(format!("shell-{}", shell as u8));
            let folder = dir.join("new reports").join("tab files");
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("in file.sql"), blocked).unwrap();
            fs::write(folder.join("read file.sql"), "SELECT 1").unwrap();
            std::thread::spawn(move || {
                // What Explorer puts on the clipboard: the full path in double quotes.
                let copied = |name: &str| {
                    let path = folder.join(name).display().to_string().replace('/', "\\");
                    (format!("\"{path}\""), path)
                };
                let (input, _) = copied("in file.sql");
                let (output, _) = copied("out file.txt");
                let single = shell.run(&format!("sqlh -i {input} -o {output}"), &dir, &[]);
                let written = fs::read_to_string(folder.join("out file.txt"));
                let left = names(&folder);

                let (read, _) = copied("read file.sql");
                let (_, second) = copied("in file.sql");
                let pair = shell.run(&format!("sqlh -i {read} -i {input}"), &dir, &[]);
                (shell, single, written, left, pair, second)
            })
        })
        .collect();
    for result in results {
        let (shell, single, written, left, pair, second) = result.join().unwrap();
        let name = shell.name();
        // -i and -o: the input was found and read, and the output file got the refusal.
        assert_eq!(single.code, 5, "{name}: {}{}", single.stdout, single.stderr);
        let written = written.unwrap_or_else(|e| panic!("{name}: no output file: {e}"));
        assert!(
            written.starts_with("-- blocked: line 1: UPDATE dbo.T would write"),
            "{name}: {written}"
        );
        assert_eq!(single.stdout, "", "{name}");
        assert_eq!(
            left,
            ["in file.sql", "out file.txt", "read file.sql"],
            "{name}: a .partial file or another file was left"
        );

        // Two inputs: the refusal names the second by its path, written with the escape rule.
        assert_eq!(pair.code, 5, "{name}: {}{}", pair.stdout, pair.stderr);
        let line = pair.stdout.lines().next().unwrap_or("");
        let field = format!(
            "-- blocked: {}:1: UPDATE dbo.T would write",
            text_escaped(&second)
        );
        assert!(line.starts_with(&field), "{name}: {line}\nwanted {field}");
        // The bytes of the input are not the bytes of the output: the path as typed is nowhere
        // in it. A reader decodes the field (`\\` is one backslash) and gets the path back.
        assert!(!pair.stdout.contains(&second), "{name}: {line}");
        let shown = &line["-- blocked: ".len()..line.find(":1: ").unwrap()];
        assert_eq!(shown.replace(r"\\", r"\"), second, "{name}");
    }
}

// R08: --verbose lines go through the output and count against --max-output. Offline the
// connection never succeeds, so no line is produced, but the budget, the exit code and the
// status line must be the same with the flag as without.
#[test]
fn verbose_runs_stay_within_max_output() {
    for format in ["text", "json", "csv"] {
        let mut args = DEAD.to_vec();
        args.extend([
            "--verbose",
            "--max-output",
            "4096",
            "--format",
            format,
            "-Q",
            "SELECT 1",
        ]);
        let r = sqlh_args(&args);
        let what = format!("{format}: {} + {} bytes", r.stdout.len(), r.stderr.len());
        assert_reached_connect(&r, &what);
        assert!(response_bytes(&r) <= 4096, "{what}");
        if format == "json" {
            let doc: serde_json::Value =
                serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(doc["exit_code"], 2, "{what}");
        } else {
            let shown = status_stream(format, &r);
            assert!(
                last_line(shown).starts_with("-- failed (exit 2)"),
                "{what}: {shown}"
            );
        }
    }
}

/// The version the binary under test was built with, as `build.rs` picks it (`SQLH_VERSION`,
/// else Cargo.toml's with `-local`; decision 44).
fn sqlh_version() -> &'static str {
    env!("SQLH_BUILT_VERSION")
}

/// The JSON contract version `--version` reports: `sqlh 0.1.0 (json contract 2.1)`.
fn contract_version() -> String {
    let r = sqlh_args(&["--version"]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let line = r.stdout.trim_end();
    let contract = line
        .strip_prefix(&format!("sqlh {} (json contract ", sqlh_version()))
        .and_then(|rest| rest.strip_suffix(')'))
        .unwrap_or_else(|| panic!("unexpected --version output: {line:?}"));
    let digits = |n: &str| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit());
    assert!(
        contract
            .split_once('.')
            .is_some_and(|(major, minor)| digits(major) && digits(minor)),
        "the contract version is major.minor: {contract:?}"
    );
    contract.to_owned()
}

// plan-history.md 2.11: the JSON document starts with its contract version, which `--version`
// reports, and a run that never connected (a failed connect, a guard refusal, an error in the
// input, nothing to run) has no description of a connection and no connect time.
#[test]
fn json_documents_start_with_the_contract_version() {
    let contract = contract_version();
    let head = format!("{{\"contract_version\":\"{contract}\",\"batches\":[]");
    let dead = |sql: &'static str| {
        let mut args = DEAD.to_vec();
        args.extend(["-Q", sql]);
        args
    };
    let cases = [
        ("failed connect", dead("SELECT 1"), 2),
        ("guard refusal", dead("UPDATE dbo.T SET x = 1"), 5),
        ("input error", vec!["-Q", "SELECT $(no_such_variable)"], 3),
        ("nothing to run", vec!["-Q", ""], 0),
    ];
    for (what, mut args, code) in cases {
        args.extend(["--format", "json"]);
        let r = sqlh_args(&args);
        assert_eq!(r.code, code, "{what}: {}", r.stdout);
        assert!(r.stdout.starts_with(&head), "{what}: {}", r.stdout);
        let doc: serde_json::Value =
            serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert!(
            doc.get("connection").is_none() && doc.get("connect_ms").is_none(),
            "{what}: {doc}"
        );
        assert_eq!(doc["exit_code"], code, "{what}");
    }
}

// plan-history.md 2.11: `--version` names the JSON contract version after the program's own, in
// `sqlh 0.1.0 (json contract 2.1)` form, and nothing else. The contract is pinned here: a
// new version is an updated DESIGN.md §5.2 and an updated test.
#[test]
fn version_reports_the_json_contract() {
    let r = sqlh_args(&["--version"]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(r.stderr, "");
    assert_eq!(
        r.stdout,
        format!("sqlh {} (json contract 2.1)\n", sqlh_version())
    );
    assert_eq!(contract_version(), "2.1");
}

// Decision 44: a build made outside the release workflow says so (`-local`), so it can't pass
// for a release of the same number.
#[test]
fn a_build_outside_the_release_workflow_is_marked_local() {
    let expected = match option_env!("SQLH_VERSION") {
        Some(given) => given.to_owned(),
        None => format!("{}-local", env!("CARGO_PKG_VERSION")),
    };
    assert_eq!(sqlh_version(), expected);
}

// Decision 44: the exe carries its version in its Windows version resource, which Explorer's
// Properties > Details shows, and it is the one `--version` reports. The text fields hold the
// whole version; the numbers are major.minor.patch and the release workflow's run number
// (SQLH_BUILD, 0 for any other build), flagged pre-release when the version has a pre-release
// part. Read through Windows PowerShell 5.1, which asks Windows for it (FileVersionInfo).
#[cfg(windows)]
#[test]
fn the_exe_carries_its_version_in_its_windows_properties() {
    let exe = exe().display().to_string().replace('\'', "''");
    let script = format!(
        "$v = (Get-Item -LiteralPath '{exe}').VersionInfo\r\n\
         '{{0}}.{{1}}.{{2}}.{{3}}' -f $v.FileMajorPart, $v.FileMinorPart, $v.FileBuildPart, \
         $v.FilePrivatePart\r\n\
         '{{0}}.{{1}}.{{2}}.{{3}}' -f $v.ProductMajorPart, $v.ProductMinorPart, \
         $v.ProductBuildPart, $v.ProductPrivatePart\r\n\
         $v.FileVersion; $v.ProductVersion; $v.ProductName; $v.FileDescription; \
         $v.CompanyName; $v.LegalCopyright; $v.OriginalFilename; $v.InternalName; \
         $v.IsPreRelease"
    );
    let r = Shell::PowerShell51.run(&script, root(), &[]);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let numbers = format!(
        "{}.{}.{}.{}",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH"),
        option_env!("SQLH_BUILD").unwrap_or("0")
    );
    let version = sqlh_version();
    let prerelease = if version.contains('-') {
        "True"
    } else {
        "False"
    };
    let expected = [
        numbers.as_str(),
        &numbers,
        version,
        version,
        "sqlh",
        "sqlh - SQL Server query tool for agents",
        "Tom Willwerth",
        "Copyright (c) 2026 Tom Willwerth",
        "sqlh.exe",
        "sqlh",
        prerelease,
    ];
    assert_eq!(
        r.stdout.lines().collect::<Vec<_>>(),
        expected,
        "{}",
        r.stderr
    );
    let reported = sqlh_args(&["--version"]);
    assert!(
        reported.stdout.starts_with(&format!("sqlh {version} (")),
        "{}",
        reported.stdout
    );
}

// The exe's icon is assets/sqlh.ico: each image, read back from the exe's resources, is the
// .ico's byte for byte, under the RT_GROUP_ICON that names them, and Windows draws the icon
// from them at 16 and 256 pixels, both stored as PNG (build.rs, DESIGN.md §4).
#[cfg(windows)]
#[test]
fn the_exe_carries_its_icon() {
    let exe = exe().display().to_string().replace('\'', "''");
    let script = format!(
        "$ErrorActionPreference = 'Stop'\r\n\
         Add-Type -Namespace W -Name R -MemberDefinition @'\r\n\
[DllImport(\"kernel32.dll\", CharSet = CharSet.Unicode)] public static extern IntPtr LoadLibraryExW(string f, IntPtr h, uint flags);\r\n\
[DllImport(\"kernel32.dll\")] public static extern IntPtr FindResourceW(IntPtr m, IntPtr name, IntPtr type);\r\n\
[DllImport(\"kernel32.dll\")] public static extern IntPtr LoadResource(IntPtr m, IntPtr r);\r\n\
[DllImport(\"kernel32.dll\")] public static extern IntPtr LockResource(IntPtr g);\r\n\
[DllImport(\"kernel32.dll\")] public static extern uint SizeofResource(IntPtr m, IntPtr r);\r\n\
[DllImport(\"user32.dll\", CharSet = CharSet.Unicode)] public static extern uint PrivateExtractIconsW(string f, int i, int cx, int cy, IntPtr[] h, uint[] id, uint n, uint flags);\r\n\
[DllImport(\"user32.dll\")] public static extern bool DestroyIcon(IntPtr h);\r\n\
'@\r\n\
         Add-Type -AssemblyName System.Drawing\r\n\
         $exe = '{exe}'\r\n\
         # LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE: resources only, nothing runs.\r\n\
         $m = [W.R]::LoadLibraryExW($exe, [IntPtr]::Zero, 0x22)\r\n\
         function Res($type, $name) {{\r\n\
           $r = [W.R]::FindResourceW($m, [IntPtr]$name, [IntPtr]$type)\r\n\
           if ($r -eq [IntPtr]::Zero) {{ return $null }}\r\n\
           $n = [W.R]::SizeofResource($m, $r); $b = New-Object byte[] $n\r\n\
           [Runtime.InteropServices.Marshal]::Copy([W.R]::LockResource([W.R]::LoadResource($m, $r)), $b, 0, $n); ,$b\r\n\
         }}\r\n\
         $ico = [IO.File]::ReadAllBytes('assets\\sqlh.ico')\r\n\
         $count = [BitConverter]::ToUInt16($ico, 4)\r\n\
         $group = Res 14 1\r\n\
         \"group $($group.Length -eq 6 + 14 * $count)\"\r\n\
         for ($i = 0; $i -lt $count; $i++) {{\r\n\
           $e = 6 + 16 * $i\r\n\
           $size = [BitConverter]::ToUInt32($ico, $e + 8); $at = [BitConverter]::ToUInt32($ico, $e + 12)\r\n\
           $want = [byte[]]$ico[$at..($at + $size - 1)]\r\n\
           $got = Res 3 ($i + 1)\r\n\
           $named = [BitConverter]::ToUInt16($group, 6 + 14 * $i + 12)\r\n\
           $px = if ($ico[$e] -eq 0) {{ 256 }} else {{ $ico[$e] }}\r\n\
           \"$px $($null -ne $got -and [Linq.Enumerable]::SequenceEqual($got, $want)) $($named -eq $i + 1)\"\r\n\
         }}\r\n\
         foreach ($s in 16, 256) {{\r\n\
           $h = New-Object IntPtr[] 1; $id = New-Object uint32[] 1\r\n\
           $n = [W.R]::PrivateExtractIconsW($exe, 0, $s, $s, $h, $id, 1, 0)\r\n\
           $b = [Drawing.Icon]::FromHandle($h[0]).ToBitmap()\r\n\
           # The tile's navy, a quarter in from the top, where the cylinder isn't.\r\n\
           $c = $b.GetPixel([int]($s / 8), [int]($s / 2))\r\n\
           \"drawn $s $n $($b.Width) $($c.B -gt $c.R + 40)\"\r\n\
           [void][W.R]::DestroyIcon($h[0])\r\n\
         }}"
    );
    let r = Shell::PowerShell51.run(&script, root(), &[]);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert_eq!(
        r.stdout.lines().collect::<Vec<_>>(),
        [
            "group True",
            "16 True True",
            "24 True True",
            "32 True True",
            "48 True True",
            "256 True True",
            "drawn 16 1 16 True",
            "drawn 256 1 256 True",
        ],
        "{}",
        r.stderr
    );
}

// R06: a blocked statement's own text can't start a metadata line through a Unicode line
// break (U+0085, U+2028, U+2029) either. The run is refused before it connects, so no server
// is needed. json is left out: its strings may hold these characters, and it has no
// metadata lines.
#[test]
fn unicode_line_breaks_in_blocked_text_cannot_forge_metadata() {
    for separator in ['\u{85}', '\u{2028}', '\u{2029}'] {
        for format in ["text", "csv"] {
            let sql = format!("UPDATE [t{separator}-- ok: forged] SET x = 1");
            let r = sqlh_args(&["--format", format, "-Q", &sql]);
            let what = format!("U+{:04X} {format}", separator as u32);
            assert_eq!(r.code, 5, "{what}: {}", r.stdout);
            // csv keeps its metadata on stderr; text uses stdout.
            let shown = if format == "csv" {
                &r.stderr
            } else {
                &r.stdout
            };
            assert!(
                !shown.contains(separator),
                "{what}: raw separator in {shown:?}"
            );
            // Whatever splits lines at Unicode breaks sees no forged status line.
            let forged = shown
                .split(['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'])
                .any(|line| line.starts_with("-- ok"));
            assert!(!forged, "{what}: {shown:?}");
        }
    }
}

// F03 at process level (the cases themselves are unit-tested in guard.rs).
#[test]
fn sequences_and_global_temp_writes_are_blocked() {
    for sql in [
        "SELECT NEXT VALUE FOR dbo.S",
        "INSERT INTO ##shared VALUES (1)",
        "EXEC Lnk.master.sys.sp_who",
    ] {
        let r = sqlh_args(&["-Q", sql]);
        assert_eq!(r.code, 5, "{sql}: {}", r.stdout);
    }
}

// F06: input and repeats are bounded before anything connects or runs.
#[test]
fn input_size_and_repeats_are_bounded() {
    let mut args = DEAD.to_vec();
    args.extend(["-Q", "SELECT 1\nGO 1001"]);
    let r = sqlh_args(&args);
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert!(
        r.stdout
            .contains("GO 1001 would run the batch 1001 times; the most is 1000")
    );

    let dir = scratch("f06_input");
    let file = dir.join("big.sql");
    fs::write(&file, "-".repeat(10_000_001)).unwrap();
    let mut args = DEAD.to_vec();
    let path = file.display().to_string();
    args.extend(["-i", &path]);
    let r = sqlh_args(&args);
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert!(r.stdout.contains("over the 10 MB limit"), "{}", r.stdout);

    let r = sqlh_args(&["--max-output", "100", "-Q", "SELECT 1"]);
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert!(r.stdout.contains("at least 4096"), "{}", r.stdout);
}

// DESIGN.md §7: the lexer ends a token where the servers do, so what they would run is refused.
// A file with these bytes reached SQL Server before: `COMMIT` of the wrapper, on both versions.
#[test]
fn a_keyword_is_seen_past_a_lone_cr_a_glued_number_or_a_unicode_space() {
    const COMMIT: &str = "-- blocked: line 1: COMMIT is not allowed in read-only mode (if it is a \
                          column name, write it as [COMMIT]); nothing was run. Rerun with \
                          --allow-write if the write is intended";
    let dir = scratch("guard_tokens");
    let file = dir.join("input.sql");
    let bytes = |sql: &str| sql.as_bytes().to_vec();
    let mut refused = vec![
        b"SELECT 1 --c\rCOMMIT\rSELECT @@TRANCOUNT AS tc".to_vec(),
        b"SELECT 1COMMIT SELECT @@TRANCOUNT AS tc".to_vec(),
        b"SELECT 1.COMMIT".to_vec(),
        b"SELECT 1e5COMMIT".to_vec(),
        b"SELECT 1e+5COMMIT".to_vec(),
        b"SELECT .5COMMIT".to_vec(),
        b"SELECT $1COMMIT".to_vec(),
        b"SELECT $ 1COMMIT".to_vec(),
        b"SELECT 1\x0bCOMMIT".to_vec(),
        bytes("SELECT £1COMMIT"),
        bytes("SELECT 1 AS a\u{A0}COMMIT"),
        bytes("SELECT 1 AS a\u{3000}COMMIT"),
        bytes("SELECT 1 AS a\u{2003}COMMIT"),
        bytes("SELECT 1 AS a\u{85}COMMIT"),
        bytes("SELECT 1 AS a\u{200B}COMMIT"),
        // A sign after an exponent or a currency sign is the literal's, so `--` is no comment.
        b"SELECT 1e--1 COMMIT".to_vec(),
        b"SELECT 1.5E--1 COMMIT".to_vec(),
        b"SELECT $--1 COMMIT".to_vec(),
        b"SELECT $ --1 COMMIT".to_vec(),
        b"SELECT \\--1 COMMIT".to_vec(),
        bytes("SELECT £--1 COMMIT"),
    ];
    // The same text as UTF-16, the input's other encoding.
    let utf16: Vec<u8> = [0xFF, 0xFE]
        .into_iter()
        .chain(
            "SELECT 1 AS a\u{A0}COMMIT"
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        )
        .collect();
    refused.push(utf16);
    for input in &refused {
        fs::write(&file, input).unwrap();
        let r = sqlh_args(&[DEAD, &["-i", file.to_str().unwrap()]].concat());
        assert_eq!(r.code, 5, "{input:?}: {}", r.stdout);
        assert_eq!(r.stdout.lines().next(), Some(COMMIT), "{input:?}");
    }
    // Refused in --check too, and NOEXEC there can't be hidden the same way.
    for sql in [
        "SELECT 1 --c\rSET NOEXEC OFF",
        // Letters the servers ignore in a word they don't reserve, and read as others'.
        "SET NOEXEC\u{218} OFF\nSELECT 1 AS ran_for_real",
        "SET NOE\u{1F00}XEC OFF\nSELECT 1 AS ran_for_real",
        "SET \u{274}OEXEC OFF; SELECT 1 AS ran_for_real",
        "SET N\u{153}XEC OFF; SELECT 1 AS ran_for_real",
    ] {
        for flags in [&["--check"][..], &["--check", "--allow-write"][..]] {
            let r = sqlh_args(&[DEAD, flags, &["-Q", sql]].concat());
            assert_eq!(r.code, 5, "{sql:?}: {}", r.stdout);
            assert!(
                r.stdout.contains("SET NOEXEC can't be used"),
                "{sql:?}: {}",
                r.stdout
            );
        }
    }

    // A word the servers don't reserve, with such a letter, is the statement to them.
    for (sql, refused) in [
        (
            "SELECT 1; DISABLE\u{218} TRIGGER t ON DATABASE",
            "DISABLE is not allowed",
        ),
        (
            "SELECT 1; \u{280}ECEIVE TOP (1) * FROM dbo.q",
            "RECEIVE is not allowed",
        ),
        (
            "SELECT NEXT\u{218} VALUE FOR dbo.s",
            "NEXT VALUE FOR dbo.s advances",
        ),
        (
            "SELECT 1 a; ADD SIGNATURE TO dbo.p BY CERTIFICATE c",
            "ADD SIGNATURE would write",
        ),
        // A repeat mark, in place of the second of two letters.
        (
            "SELECT 1 a; ADD SENSITIVITY CLAS\u{30FC}IFICATION TO t.c WITH (LABEL = 'a')",
            "ADD SENSITIVITY CLASSIFICATION would write",
        ),
        // A name with leading dots or a temp procedure's is an implicit call to them.
        (".sqlh_nope", ".sqlh_nope starts the batch"),
        ("...sqlh_nope", "...sqlh_nope starts the batch"),
        ("##sqlh_nope 1", "##sqlh_nope starts the batch"),
    ] {
        let r = sqlh_args(&[DEAD, &["-Q", sql]].concat());
        assert_eq!(r.code, 5, "{sql:?}: {}", r.stdout);
        assert!(r.stdout.contains(refused), "{sql:?}: {}", r.stdout);
    }

    // Reads with the same characters get past the guard, to the closed port.
    for sql in [
        "SELECT 1 --c\rSELECT 2",
        "SELECT 1\u{A0}AS\u{3000}x",
        "SELECT 1e5, 0xFF, $1.50, $ 1, £1 --COMMIT\n",
        "SELECT 0xDELETE FROM t",
        "SELECT 1EXEC",
        "SELECT 1e+--1 COMMIT",
        "SELECT $---1 COMMIT",
        // A real read isn't refused for a name that only looks like a keyword.
        "SELECT TOP 1 Id AS Dele\u{301}te FROM dbo.Users",
        "SELECT TOP 1 Id AS \u{FF33}\u{FF21}\u{FF36}\u{FF25} FROM dbo.Users",
        "SELECT TOP 1 Id AS SEND\u{65F6}\u{95F4} FROM dbo.Users",
        "SELECT TOP 1 Id AS CLAS\u{30FC}IFICATION FROM dbo.Users",
    ] {
        assert_reached_connect(&sqlh_args(&[DEAD, &["-Q", sql]].concat()), sql);
    }
}

// An unknown statement's advice says what the flag does: under --check it only compiles.
#[test]
fn under_check_a_refusal_does_not_promise_that_the_flag_runs_it() {
    let dir = scratch("refusal_under_check");
    let config = dir.join("profiles.toml");
    fs::write(
        &config,
        "[profiles.flagged]\nserver = \"127.0.0.1,1\"\nauth = \"windows\"\nlogin_timeout = 1\n\
         write_policy = \"flag\"\n",
    )
    .unwrap();
    let with = |sql: &str, extra: &[&str]| {
        run(sqlh()
            .args(["--profile", "flagged", "-Q", sql])
            .args(extra)
            .env("SQLH_CONFIG", &config))
    };
    for (sql, refused) in [
        (
            "EXEC sp_WhoIsActive",
            "EXEC sp_WhoIsActive isn't on sqlh's list of read-only procedures, so sqlh can't tell \
             what it does; nothing was run. Rerun with --allow-write to compile it as written",
        ),
        (
            "sp_WhoIsActive",
            "sp_WhoIsActive starts the batch, so SQL Server would run it as a stored procedure (a \
             typo?); it isn't on sqlh's list of read-only procedures; nothing was run. Fix it if \
             it's a typo, or rerun with --allow-write to compile it as written",
        ),
        (
            "DBCC FREEPROCCACHE",
            "DBCC FREEPROCCACHE isn't on sqlh's list of read-only DBCC commands; nothing was run. \
             Rerun with --allow-write to compile it as written",
        ),
        (
            "EXEC dbo.sp_who",
            "EXEC dbo.sp_who: only a bare, sys. or master. name is taken as the system procedure \
             (another schema, database or linked server can name a different one); nothing was \
             run. Call it as sys.sp_who, or rerun with --allow-write to compile it as written",
        ),
    ] {
        let r = with(sql, &["--check"]);
        assert_eq!(r.code, 5, "{sql}: {}", r.stdout);
        assert_eq!(
            r.stdout.lines().next().unwrap_or(""),
            format!("-- blocked: line 1: {refused}"),
            "{sql}"
        );
        assert_reached_connect(&with(sql, &["--check", "--allow-write"]), sql);
    }
}

// Exit 5 is more than writes now: a read that costs too much, and what sqlh doesn't know.
#[test]
fn help_names_exit_5_for_what_it_is() {
    let help = sqlh_args(&["--help"]).stdout;
    assert!(help.contains(" 5 blocked  6 cancelled"), "{help}");
    assert!(!help.contains("write blocked"), "{help}");
}

// Decision 23 (command-categories.md §6.9): a refusal says what sqlh knows about the statement and
// what lifts it, whatever the profile allows. Agents act on these words, so they are held whole.
#[test]
fn refusals_say_what_they_are_and_what_lifts_them() {
    let dir = scratch("refusal_wording");
    let config = dir.join("profiles.toml");
    fs::write(
        &config,
        "[profiles.flagged]\nserver = \"127.0.0.1,1\"\nauth = \"windows\"\nlogin_timeout = 1\n\
         write_policy = \"flag\"\n\n\
         [profiles.denied]\nserver = \"127.0.0.1,1\"\nauth = \"windows\"\nlogin_timeout = 1\n\
         write_policy = \"deny\"\n",
    )
    .unwrap();
    const DENIED: &str = "profile denied doesn't allow writes (write_policy = \"deny\")";
    const DENIED_ALONE: &str = "Profile denied doesn't allow writes (write_policy = \"deny\")";
    const AS_WRITTEN: &str = "Rerun with --allow-write to run it as written";
    const FLUSH: &str = "Read sys.query_store_runtime_stats instead: it has the rows not yet \
                         flushed too; aggregate by plan_id, execution_type and \
                         runtime_stats_interval_id";
    const STATS_REWRITE: &str = "Name the database and object, or use 'LIMITED'";
    const QUOTE_IT: &str = "Quote the message instead, as in RAISERROR('%s', 16, 1, @msg)";
    let cases: Vec<(&str, &str, String, String)> = vec![
        (
            "EXEC sp_WhoIsActive",
            "EXEC sp_WhoIsActive isn't on sqlh's list of read-only procedures, so sqlh can't \
             tell what it does",
            AS_WRITTEN.into(),
            DENIED_ALONE.into(),
        ),
        (
            "sp_WhoIsActive",
            "sp_WhoIsActive starts the batch, so SQL Server would run it as a stored procedure \
             (a typo?); it isn't on sqlh's list of read-only procedures",
            "Fix it if it's a typo, or rerun with --allow-write to run it as written".into(),
            format!("Fix it if it's a typo; {DENIED}"),
        ),
        (
            "DBCC PAGE (N'Sales', 1, 100, 3)",
            "DBCC PAGE isn't on sqlh's list of read-only DBCC commands",
            "Read sys.dm_db_page_info (SQL Server 2019 and later) instead, or rerun with \
             --allow-write"
                .into(),
            format!("Read sys.dm_db_page_info (SQL Server 2019 and later) instead; {DENIED}"),
        ),
        (
            "DBCC FREEPROCCACHE",
            "DBCC FREEPROCCACHE isn't on sqlh's list of read-only DBCC commands",
            AS_WRITTEN.into(),
            DENIED_ALONE.into(),
        ),
        (
            "ALTER EVENT SESSION [system_health] ON SERVER STATE = STOP",
            "ALTER EVENT SESSION would write",
            "Rerun with --allow-write if the write is intended".into(),
            DENIED_ALONE.into(),
        ),
        (
            "EXEC sys.sp_query_store_flush_db",
            "EXEC sys.sp_query_store_flush_db isn't on sqlh's list of read-only procedures: it \
             writes Query Store's in-memory data to disk",
            FLUSH.into(),
            format!("{FLUSH}; {DENIED}"),
        ),
        (
            "DELETE dbo.T",
            "DELETE dbo.T would write",
            "Rerun with --allow-write if the write is intended".into(),
            DENIED_ALONE.into(),
        ),
        // Decision 30(d): no write, so the rewrite alone, under any policy.
        (
            "SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, 'DETAILED')",
            "sys.dm_db_index_physical_stats(NULL, ..., 'DETAILED') would read every page of \
             every index in every database",
            STATS_REWRITE.into(),
            STATS_REWRITE.into(),
        ),
        (
            "SELECT * FROM sys.dm_db_index_physical_stats(DEFAULT, 1, 1, 1, N'sampled')",
            "sys.dm_db_index_physical_stats(NULL, ..., 'SAMPLED') would read at least 1% of the \
             pages of every index in every database",
            STATS_REWRITE.into(),
            STATS_REWRITE.into(),
        ),
        // Decision 55: no write either, and the flag runs it.
        (
            "SELECT AI_GENERATE_EMBEDDINGS(N'x' USE MODEL m)",
            "AI_GENERATE_EMBEDDINGS is not allowed in read-only mode: it can send its text to an \
             outside endpoint (if it is a column name, write it as [AI_GENERATE_EMBEDDINGS])",
            AS_WRITTEN.into(),
            DENIED_ALONE.into(),
        ),
        // Decisions 56 and 57, the same.
        (
            "SELECT VECTOR_DISTANCE(N'x' USE MODEL m) AS d",
            "USE MODEL is not allowed in read-only mode: it names an external model, which can \
             send text to an outside endpoint",
            AS_WRITTEN.into(),
            DENIED_ALONE.into(),
        ),
        (
            "SELECT * FROM sys.fn_ledger_retrieve_digests_from_url(N'https://example.invalid/x')",
            "sys.fn_ledger_retrieve_digests_from_url is not allowed in read-only mode: it reads \
             from a URL the query names, which can carry text off the server",
            AS_WRITTEN.into(),
            DENIED_ALONE.into(),
        ),
        // Decision 59.
        (
            "RAISERROR(14152, 10, 1)",
            "RAISERROR with a message number, or a variable that can hold one, can write to the \
             error log, which a rollback can't undo",
            format!("{QUOTE_IT}, or rerun with --allow-write to run it as written"),
            format!("{QUOTE_IT}; {DENIED}"),
        ),
        // Decision 62.
        (
            "EXEC SP_WHO2",
            "EXEC SP_WHO2: only the lowercase spelling is taken as the system procedure (in a \
             case-sensitive database another case can name a different one)",
            "Write it as sp_who2, or rerun with --allow-write to run it as written".into(),
            format!("Write it as sp_who2; {DENIED}"),
        ),
        // Decision 61.
        (
            "WITH #c AS (SELECT * FROM dbo.T) DELETE FROM #c",
            "#c here isn't a temp table but an alias or a common table expression's name, \
             through which a write would reach the table behind it",
            "Name it without the #, or rerun with --allow-write to run it as written".into(),
            format!("Name it without the #; {DENIED}"),
        ),
    ];
    let with = |profile: &str, sql: &str, extra: &[&str]| {
        run(sqlh()
            .args(["--profile", profile, "-Q", sql])
            .args(extra)
            .env("SQLH_CONFIG", &config))
    };
    for (sql, reason, flagged, denied) in &cases {
        for (profile, advice) in [("flagged", flagged), ("denied", denied)] {
            let r = with(profile, sql, &[]);
            assert_eq!(r.code, 5, "{profile}: {sql}: {}", r.stdout);
            assert_eq!(
                r.stdout.lines().next().unwrap_or(""),
                format!("-- blocked: line 1: {reason}; nothing was run. {advice}"),
                "{profile}: {sql}"
            );
            assert!(
                last_line(&r.stdout).starts_with("-- failed (exit 5): blocked by the read-only"),
                "{profile}: {sql}: {}",
                r.stdout
            );
            let r = with(profile, sql, &["--format", "json"]);
            assert_eq!(r.code, 5, "{profile}: {sql}: {}", r.stdout);
            let document: serde_json::Value =
                serde_json::from_str(r.stdout.trim_end()).expect("a JSON document");
            assert_eq!(
                document["error"],
                format!("line 1: {reason}; nothing was run. {advice}"),
                "{profile}: {sql}"
            );
        }
        // Under a deny profile, none of them offers a flag that would be a usage error.
        assert!(!denied.contains("--allow-write"), "{sql}");
        // Every one of them is lifted as its advice says, or as the flag does for the flush.
        let r = with("flagged", sql, &["--allow-write"]);
        assert_reached_connect(&r, sql);
    }
    // The line is the statement's, past a batch that is fine.
    let r = with("flagged", "SELECT 1\nEXEC dbo.usp_x", &[]);
    assert_eq!(
        r.stdout.lines().next().unwrap_or(""),
        "-- blocked: line 2: EXEC dbo.usp_x isn't on sqlh's list of read-only procedures, so \
         sqlh can't tell what it does; nothing was run. Rerun with --allow-write to run it as \
         written"
    );
}

// Decision 30(e): what `sqlh mcp` refuses for its reused session is the CLI's to run, under every
// policy: each of these gets past the guard to the (closed) server, as it did before.
#[test]
fn the_cli_keeps_the_session_state_mcp_refuses() {
    let dir = scratch("cli_session_state");
    let config = dir.join("profiles.toml");
    fs::write(
        &config,
        "[profiles.flagged]\nserver = \"127.0.0.1,1\"\nauth = \"windows\"\nlogin_timeout = 1\n\
         write_policy = \"flag\"\n\n\
         [profiles.denied]\nserver = \"127.0.0.1,1\"\nauth = \"windows\"\nlogin_timeout = 1\n\
         write_policy = \"deny\"\n\n\
         [profiles.allowed]\nserver = \"127.0.0.1,1\"\nauth = \"windows\"\nlogin_timeout = 1\n\
         write_policy = \"allow\"\n",
    )
    .unwrap();
    let reaches_connect = |profile: &str, extra: &[&str], sql: &str| {
        let r = run(sqlh()
            .args(["--profile", profile, "-Q", sql])
            .args(extra)
            .env("SQLH_CONFIG", &config));
        assert_reached_connect(&r, &format!("{profile} {extra:?}: {sql}"));
    };
    for sql in [
        "SET AUTOPILOT ON",
        "SET IDENTITY_INSERT #t ON",
        "OPEN SYMMETRIC KEY k DECRYPTION BY CERTIFICATE c",
        "OPEN MASTER KEY DECRYPTION BY PASSWORD = 'x'",
    ] {
        reaches_connect("flagged", &[], sql);
        reaches_connect("denied", &[], sql);
    }
    reaches_connect("flagged", &["--check"], "SET AUTOPILOT ON");
    reaches_connect("flagged", &["--allow-write"], "SET AUTOPILOT ON");
    reaches_connect("allowed", &[], "SET AUTOPILOT ON");
}

// Decision 30(d) from the command line: refused before anything connects, wherever the guard
// runs, and passed by a run with writes on, where it doesn't, and by what the advice offers.
#[test]
fn the_wildcard_stats_call_is_refused_before_connecting() {
    let dir = scratch("wildcard_stats");
    let config = dir.join("profiles.toml");
    fs::write(
        &config,
        "[profiles.flagged]\nserver = \"127.0.0.1,1\"\nauth = \"windows\"\nlogin_timeout = 1\n\
         write_policy = \"flag\"\n\n\
         [profiles.allowed]\nserver = \"127.0.0.1,1\"\nauth = \"windows\"\nlogin_timeout = 1\n\
         write_policy = \"allow\"\n",
    )
    .unwrap();
    const CALL: &str = "SELECT 1\n\nSELECT * FROM [sys].[DM_DB_INDEX_PHYSICAL_STATS](NULL, NULL, NULL, NULL, N'detailed')";
    const REFUSED: &str = "-- blocked: line 3: sys.dm_db_index_physical_stats(NULL, ..., \
                           'DETAILED') would read every page of every index in every database; \
                           nothing was run. Name the database and object, or use 'LIMITED'";
    let with = |profile: &str, sql: &str, extra: &[&str]| {
        run(sqlh()
            .args(["--profile", profile, "-Q", sql])
            .args(extra)
            .env("SQLH_CONFIG", &config))
    };
    for extra in [&[][..], &["--check"][..], &["--read-uncommitted"][..]] {
        let r = with("flagged", CALL, extra);
        assert_eq!(r.code, 5, "{extra:?}: {}", r.stdout);
        assert_eq!(r.stdout.lines().next().unwrap_or(""), REFUSED, "{extra:?}");
    }
    // A later batch's call stops the batches before it too: the guard reads the whole input.
    let r = with("flagged", &format!("SELECT 1\nGO\n{CALL}"), &[]);
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert!(r.stdout.contains("would read every page"), "{}", r.stdout);

    // The classifier doesn't run in a run with writes on, so neither does this check.
    assert_reached_connect(&with("flagged", CALL, &["--allow-write"]), "--allow-write");
    assert_reached_connect(&with("allowed", CALL, &[]), "write_policy = allow");

    // Decision 30(d), as amended: what the servers take as no database, and a mode in binary.
    for (first, mode) in [
        ("0", "'DETAILED'"),
        ("'0'", "N'DETAILED'"),
        ("''", "'DETAILED'"),
        ("N''", "'DETAILED'"),
        ("0.5", "'DETAILED'"),
        ("-0", "'DETAILED'"),
        ("0x010000", "'DETAILED'"),
        ("NULL", "0x440045005400410049004C0045004400"),
        ("0", "0x440045005400410049004C00450044"),
        ("''", "0x4400\\\n45005400410049004C0045004400"),
        ("0x\\\r", "'DETAILED'"),
        ("NULL", "0x440045005400410049004C0045004400\\\r"),
    ] {
        let call =
            format!("SELECT * FROM sys.dm_db_index_physical_stats({first}, 5, 1, 1, {mode})");
        let r = with("flagged", &call, &[]);
        assert_eq!(r.code, 5, "{call}: {}", r.stdout);
        assert!(r.stdout.contains("would read every page"), "{}", r.stdout);
    }
    for (first, mode) in [
        ("5", "'DETAILED'"),
        ("1", "'DETAILED'"),
        ("DB_ID()", "'DETAILED'"),
        ("1.0", "'DETAILED'"),
        ("0", "'LIMITED'"),
        ("''", "N'limited'"),
        ("0", "0x4C0049004D0049005400450044"),
        ("NULL", "0x44455441494C4544"),
        ("5", "0x440045005400410049004C0045004400"),
    ] {
        let call =
            format!("SELECT * FROM sys.dm_db_index_physical_stats({first}, 5, 1, 1, {mode})");
        assert_reached_connect(&with("flagged", &call, &[]), &call);
    }
    assert_reached_connect(
        &with(
            "flagged",
            "SELECT * FROM sys.dm_db_index_operational_stats(0, 5, 1, 0x4400)",
            &[],
        ),
        "another function",
    );

    for sql in [
        "SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, 'LIMITED')",
        "SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, NULL)",
        "SELECT * FROM sys.dm_db_index_physical_stats(DB_ID(), NULL, NULL, NULL, 'DETAILED')",
        "SELECT * FROM sys.dm_db_index_physical_stats(DB_ID(N'Sales'), NULL, NULL, NULL, 'SAMPLED')",
        "DECLARE @m sysname = N'DETAILED'; \
         SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, @m)",
        "DECLARE @d int; SELECT * FROM sys.dm_db_index_physical_stats(@d, NULL, NULL, NULL, 'DETAILED')",
    ] {
        assert_reached_connect(&with("flagged", sql, &[]), sql);
    }
}

// plan-history.md 2.14: the read-only guard takes memory in proportion to the size of the input,
// not to the number of tokens in it. It used to keep about 56 bytes for each token: 10 MB of
// one-character tokens peaked at 795 MB of working set, 9.9 MB of `SELECT 1` lines at 233 MB.
// Now it keeps none, and each run below peaks at about what it takes without the guard (36 MB:
// the input as read, as decoded and as split into batches), 54 MB for the one whose refusal
// quotes a 10 MB name. The guard runs before anything connects, so no server is needed: the
// first two pass it and end at the dead address, the others are refused.
#[cfg(windows)]
#[test]
fn the_guard_takes_memory_in_proportion_to_the_input() {
    // A small multiple of the 10 MB input limit; the old guard needed 23 to 86 times.
    const LIMIT: usize = 80_000_000;
    let dir = scratch("guard_memory");
    let file = dir.join("input.sql");
    let cases = [
        ("one-character tokens", "(".repeat(10_000_000), 2, "exit 2"),
        (
            "SELECT 1 lines",
            "SELECT 1\n".repeat(1_111_111),
            2,
            "exit 2",
        ),
        (
            "a refusal after 9,999,000 one-character tokens",
            format!("{}\nDELETE FROM dbo.T", "(".repeat(9_999_000)),
            5,
            "-- blocked: line 2: DELETE dbo.T would write; nothing was run.",
        ),
        (
            "a refusal of a 10 MB name",
            format!("EXEC {}a", "a.".repeat(4_999_990)),
            5,
            "-- blocked: line 1: EXEC a.a.a.a…[+9999974] isn't",
        ),
        // R18: the clauses the classifier remembers are capped, and a call's arguments are
        // read a bounded number of times.
        (
            "10 MB of TOP clauses that never close",
            "DELETE TOP (".repeat(833_000),
            5,
            "-- blocked: line 1: DELETE ? would write; nothing was run.",
        ),
        (
            "9.5 MB of sp_spaceused calls in parentheses",
            "EXEC sp_spaceused (".repeat(500_000),
            5,
            "-- blocked: line 1: this input is too complex for the read-only check: the \
             arguments of sp_spaceused have more than 8 parentheses; nothing was run.",
        ),
    ];
    for (what, sql, code, expected) in cases {
        assert!(sql.len() <= 10_000_000, "{what}: {} bytes", sql.len());
        fs::write(&file, &sql).unwrap();
        let (r, peak) = run_measured(sqlh().args(DEAD).arg("-i").arg(&file));
        assert_eq!(r.code, code, "{what}: {}", r.stdout);
        assert!(
            r.stdout.contains(expected) || r.stderr.contains(expected),
            "{what}: {} {}",
            r.stdout.chars().take(300).collect::<String>(),
            r.stderr.chars().take(300).collect::<String>()
        );
        assert!(peak < LIMIT, "{what}: peak working set {} MB", peak >> 20);
    }
}

// R18: the guard's work is bounded, not only its memory. `UPDATE TOP (` repeated N times, `@t`,
// then `) @t ` N times, is not SQL a server accepts, but it is a few hundred kilobytes that the
// classifier passes, and its lookahead used to read the rest of the input again from every
// UPDATE: 0.2 s at 2,000 deep, 0.9 s at 4,000, 3.4 s at 8,000 and 15 s at 16,000 (release
// build), all before the run could be cancelled or timed. Now the clauses are read in one pass
// (tens of milliseconds at the deepest), and input nested past what the guard remembers is
// refused before anything connects. A refused `DELETE` is appended to each, so a run that was
// classified to the end shows by the guard's refusal of it (exit 5) and not by a connect.
#[test]
fn nested_input_is_classified_or_refused_in_bounded_time() {
    // The bound is the test's, with headroom for a debug build on a busy machine; the guard's
    // own time is in DESIGN.md §11 and notes/memory.md.
    const BOUND: Duration = Duration::from_secs(5);
    let dir = scratch("guard_nested");
    let file = dir.join("input.sql");
    let nested = |n: usize| format!("{}@t{}", "UPDATE TOP (".repeat(n), ") @t ".repeat(n));
    let timed = |sql: &str, extra: &[&str]| {
        fs::write(&file, sql).unwrap();
        let started = Instant::now();
        let r = run(sqlh().args(DEAD).args(extra).arg("-i").arg(&file));
        (r, started.elapsed())
    };
    for n in [2_000, 4_000, 8_000, 16_000] {
        let (r, took) = timed(&format!("{}\nDELETE FROM dbo.T", nested(n)), &[]);
        assert_eq!(r.code, 5, "{n}: {}", r.stdout);
        assert!(
            r.stdout.contains(
                "-- blocked: line 2: DELETE dbo.T would write; nothing was run. Rerun with \
                 --allow-write if the write is intended"
            ),
            "{n}: {}",
            r.stdout
        );
        assert!(took < BOUND, "{n} deep: {took:?}");
    }
    // Nothing after it: classified to the end and let through to the connect (which fails: exit
    // 2, after the connect timeout, so only the deepest passing case runs).
    let (r, took) = timed(&nested(16_000), &[]);
    assert_reached_connect(&r, "16,000 deep");
    assert!(took < BOUND + Duration::from_secs(5), "{took:?}");

    // Past what the guard remembers: refused, with a message that says what to do.
    let (r, took) = timed(&nested(20_000), &[]);
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert!(
        r.stdout.contains(
            "-- blocked: line 1: this input is too complex for the read-only check: TOP ( \
             clauses are nested more than 16384 deep; nothing was run. Simplify it or split it \
             into smaller batches with GO, or rerun with --allow-write if the write is intended"
        ),
        "{}",
        r.stdout
    );
    assert!(took < BOUND, "{took:?}");
    // --allow-write skips the classifier, so it lifts this refusal as it does the others.
    let (r, _) = timed(&nested(20_000), &["--allow-write"]);
    assert_reached_connect(&r, "20,000 deep with --allow-write");

    // A call's arguments in parentheses, one inside the next: refused at the first call.
    let (r, took) = timed(&"EXEC sp_spaceused (".repeat(20_000), &[]);
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert!(
        r.stdout
            .contains("this input is too complex for the read-only check"),
        "{}",
        r.stdout
    );
    assert!(took < BOUND, "{took:?}");

    // After a GO the refusal's line is the line in the file, not in the batch.
    let (r, _) = timed(&format!("SELECT 1\nGO\nSELECT 2\n{}", nested(20_000)), &[]);
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert!(
        r.stdout
            .contains("-- blocked: line 4: this input is too complex"),
        "{}",
        r.stdout
    );
}

/// Runs `command` to its end and also returns the child's peak working set in bytes. Windows
/// keeps that with the process handle, which `Child` holds until it is dropped, so it can be
/// read after the child has exited. The pipes are drained in the order a run writes them: a
/// run of sqlh writes little to stderr.
#[cfg(windows)]
fn run_measured(command: &mut Command) -> (Run, usize) {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    /// PROCESS_MEMORY_COUNTERS.
    #[repr(C)]
    #[derive(Default)]
    struct MemoryCounters {
        size: u32,
        page_faults: u32,
        peak_working_set: usize,
        working_set: usize,
        peak_paged_pool: usize,
        paged_pool: usize,
        peak_non_paged_pool: usize,
        non_paged_pool: usize,
        pagefile: usize,
        peak_pagefile: usize,
    }

    // kernel32 exports GetProcessMemoryInfo under this name since Windows 7.
    unsafe extern "system" {
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            counters: *mut MemoryCounters,
            size: u32,
        ) -> i32;
    }

    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("sqlh starts");
    let (mut stdout, mut stderr) = (String::new(), String::new());
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    let status = child.wait().expect("sqlh ends");
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    let mut counters = MemoryCounters {
        size: std::mem::size_of::<MemoryCounters>() as u32,
        ..Default::default()
    };
    // SAFETY: the handle is the child's own process handle, which `child` keeps open; the
    // counters are a correctly sized, writable struct, and `size` says how big it is.
    let read =
        unsafe { K32GetProcessMemoryInfo(child.as_raw_handle(), &mut counters, counters.size) };
    assert_ne!(read, 0, "peak memory: {}", std::io::Error::last_os_error());
    let run = Run {
        code: status.code().expect("an exit code, not a signal"),
        stdout,
        stderr,
    };
    (run, counters.peak_working_set)
}

// plan-history.md 2.7: $(var) substitution is checked against the 10 MB limit while the text is
// built, so a reference repeated 200,000 times to a 3,000-byte value is refused when it reaches the
// limit, not after it has been expanded: that would be 600 MB, and the whole run now takes a
// few megabytes more than the file it reads.
#[cfg(windows)]
#[test]
fn a_runaway_substitution_is_refused_without_being_built() {
    let dir = scratch("f06_expansion");
    let file = dir.join("expand.sql");
    fs::write(&file, "$(big)".repeat(200_000)).unwrap();
    let value = format!("big={}", "x".repeat(3_000));
    let (r, peak) = run_measured(sqlh().args(DEAD).args(["-v", &value, "-i"]).arg(&file));
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert!(
        r.stdout
            .contains("after $(var) substitution the SQL is over the 10 MB limit; run it in parts"),
        "{}",
        r.stdout
    );
    assert!(peak < 100 << 20, "peak working set {} MB", peak >> 20);
}

// F10: a truncated UTF-16 file is an error, not a silent loss of the last byte.
#[test]
fn odd_length_utf16_is_rejected() {
    let dir = scratch("f10_utf16");
    let file = dir.join("u16.sql");
    fs::write(&file, [0xFF, 0xFE, 0x53, 0x00, 0xFF]).unwrap();
    let r = sqlh_args(&["-i", &file.display().to_string()]);
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert!(r.stdout.contains("odd number of bytes"), "{}", r.stdout);
}

// NUL is valid UTF-8, so wide text with no usable BOM used to decode, and the guard refused it for
// a false reason (`S starts the batch`), offering a flag that would send it to the server.
#[test]
fn wide_text_without_a_usable_bom_is_a_usage_error() {
    const SQL: &str = "SELECT 1 AS a";
    let units = || SQL.encode_utf16();
    let le: Vec<u8> = units().flat_map(u16::to_le_bytes).collect();
    let be: Vec<u8> = units().flat_map(u16::to_be_bytes).collect();
    let chars = || SQL.chars().map(u32::from);
    let le32: Vec<u8> = [0xFF, 0xFE, 0, 0]
        .into_iter()
        .chain(chars().flat_map(u32::to_le_bytes))
        .collect();
    let be32: Vec<u8> = [0, 0, 0xFE, 0xFF]
        .into_iter()
        .chain(chars().flat_map(u32::to_be_bytes))
        .collect();
    let dir = scratch("wide_without_bom");
    let file = dir.join("wide.sql");
    for input in [&le, &be, &le32, &be32] {
        fs::write(&file, input).unwrap();
        let r = sqlh_args(&[DEAD, &["-i", file.to_str().unwrap()]].concat());
        assert_eq!(r.code, 3, "{input:?}: {}", r.stdout);
        assert!(r.stdout.contains("without a BOM"), "{}", r.stdout);
        assert!(!r.stdout.contains("--allow-write"), "{}", r.stdout);
        let r = run_with_stdin(sqlh().args(DEAD), input);
        assert_eq!(r.code, 3, "stdin {input:?}: {}", r.stdout);
        assert!(r.stdout.contains("stdin: looks like"), "{}", r.stdout);
    }
}

// F13 (plan-history.md §1): Git Bash's mintty gives a program a pipe named `msys-<hex>-pty<n>-...`,
// which Rust's `IsTerminal` takes for a terminal but which has no console mode, so echo can't be
// turned off. `profiles add` must refuse to prompt there, and read nothing. PowerShell makes the
// pipe, so no unsafe code is needed here; it offers a line that must never be read. sqlh can
// open the pipe, refuse and exit before PowerShell waits for it, and `WaitForConnection` then
// throws "The pipe is being closed" (ERROR_NO_DATA), which ended the script before its `exit`
// (exit 0; CI on `main`, 2026-12-06, reproduced with a pause before the wait). So the wait is in
// a `try`, as the write is: either way sqlh's own exit code and output decide. `Process.Start`
// keeps the handle it created cmd with; `Start-Process -PassThru` looks cmd up by its id, so one
// that had already exited had no `ExitCode`, and the script exited 0 (CI on PR #37, 2026-12-19).
#[cfg(windows)]
#[test]
fn a_mintty_terminal_gets_no_password_prompt() {
    let dir = scratch("mintty_prompt");
    let config = dir.join("profiles.toml");
    let out = dir.join("out.txt");
    let pipe = format!("msys-{:016x}-pty0-from-master", std::process::id());
    let script = format!(
        "$server = [IO.Pipes.NamedPipeServerStream]::new('{pipe}', [IO.Pipes.PipeDirection]::Out); \
         $s = [Diagnostics.ProcessStartInfo]::new('cmd.exe', '/d /c \"\"{exe}\" profiles add probe \
         -S 127.0.0.1,1 -U someone < \\\\.\\pipe\\{pipe} > \"{out}\" 2>&1\"'); \
         $s.UseShellExecute = $false; $p = [Diagnostics.Process]::Start($s); \
         try {{ $server.WaitForConnection() }} catch {{ }}; \
         try {{ $w = [IO.StreamWriter]::new($server); $w.AutoFlush = $true; \
         $w.Write(\"not-a-password-canary`r`n\") }} catch {{ }}; \
         if (-not $p.WaitForExit(60000)) {{ $p.Kill(); exit 99 }}; exit $p.ExitCode",
        exe = exe().display(),
        out = out.display(),
    );
    let mut command = Command::new("powershell.exe");
    isolated(&mut command)
        .env("SQLH_CONFIG", &config)
        .args(["-NoProfile", "-Command", &script]);
    let r = run(&mut command);
    let text = fs::read_to_string(&out).unwrap_or_default();
    assert_eq!(r.code, 3, "{text}{}{}", r.stdout, r.stderr);
    assert!(
        text.contains("can't hide the password in this terminal")
            && text.contains("prefix it with winpty"),
        "{text}"
    );
    assert!(!text.contains("canary"), "{text}");
    assert!(!config.exists(), "a profile was saved");
}

// Windows PowerShell 5.1, as --help says to set it up, sends two BOMs before piped SQL when the
// command's output is captured; sqlh drops each at the start and reaches the server, where the
// second used to be refused as `<U+FEFF>SELECT starts the batch` (found at release, 2026-11-08).
#[test]
fn piped_sql_with_a_run_of_boms_reaches_the_server() {
    for input in [
        &b"\xEF\xBB\xBF\xEF\xBB\xBFSELECT 1 AS a\r\n"[..],
        b"\xEF\xBB\xBFSELECT 1 AS a\r\n",
    ] {
        let r = run_with_stdin(sqlh().args(DEAD), input);
        assert_eq!(r.code, 2, "{input:?}: {}", r.stdout);
    }
    // A mark that starts a later batch isn't the encoding's: still refused, and shown.
    let r = run_with_stdin(
        sqlh().args(DEAD),
        b"\xEF\xBB\xBFSELECT 1 AS a\r\nGO\r\n\xEF\xBB\xBFSELECT 2 AS b\r\n",
    );
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert!(
        r.stdout.contains("<U+FEFF>SELECT starts the batch"),
        "{}",
        r.stdout
    );
    #[cfg(windows)]
    {
        let script = format!(
            "$OutputEncoding = [Text.Encoding]::UTF8; $r = 'SELECT 1 AS a' | & '{}' -S 127.0.0.1,1 \
             -l 1; $r; exit $LASTEXITCODE",
            exe().display()
        );
        let mut command = Command::new("powershell.exe");
        isolated(&mut command).args(["-NoProfile", "-Command", &script]);
        let r = run(&mut command);
        assert_eq!(r.code, 2, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.contains("cannot connect"), "{}", r.stdout);
    }
}

// The password sqlh logs in with never reaches SQL text, so no row, refusal or server error can
// print it (DESIGN.md §4.3, §8).
#[test]
fn the_password_variable_is_never_substituted_from_the_environment() {
    const CANARY: &str = "canary-not-a-password";
    for sql in [
        "SELECT '$(SQLCMDPASSWORD)' AS a",
        "DELETE [$(SQLCMDPASSWORD)]",
        "SELECT 1 AS a FROM [$(sqlcmdpassword)]",
    ] {
        let r = run(sqlh().env("SQLCMDPASSWORD", CANARY).args([
            "-S",
            "127.0.0.1,1",
            "-U",
            "nobody",
            "-Q",
            sql,
        ]));
        assert_eq!(r.code, 3, "{sql}: {}", r.stdout);
        assert!(
            r.stdout.contains("$(SQLCMDPASSWORD) isn't substituted"),
            "{}",
            r.stdout
        );
        assert!(!r.stdout.contains(CANARY) && !r.stderr.contains(CANARY));
    }
    // With -x the reference is the text, and with a value given on purpose it is that value.
    let r = run(sqlh().env("SQLCMDPASSWORD", CANARY).args([
        "-S",
        "127.0.0.1,1",
        "-U",
        "nobody",
        "-x",
        "-Q",
        "DELETE [$(SQLCMDPASSWORD)]",
    ]));
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert!(
        r.stdout.contains("DELETE [$(SQLCMDPASSWORD)] would write"),
        "{}",
        r.stdout
    );
    assert!(!r.stdout.contains(CANARY) && !r.stderr.contains(CANARY));
    let r = run(sqlh().env("SQLCMDPASSWORD", CANARY).args([
        "-S",
        "127.0.0.1,1",
        "-U",
        "nobody",
        "-v",
        "SQLCMDPASSWORD=given",
        "-Q",
        "DELETE [$(SQLCMDPASSWORD)]",
    ]));
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert!(
        r.stdout.contains("DELETE [given] would write"),
        "{}",
        r.stdout
    );
}

#[test]
fn a_batch_terminator_with_no_word_in_it_is_a_usage_error() {
    for terminator in ["", " ", "G O"] {
        let r = sqlh_args(&[DEAD, &["-c", terminator, "-Q", "SELECT 1"]].concat());
        assert_eq!(r.code, 3, "{terminator:?}: {}", r.stdout);
        assert!(r.stdout.contains("one word"), "{}", r.stdout);
    }
}

// Each is refused before anything connects, so `DEAD` is never reached.
#[test]
fn a_refusal_is_short_and_shows_a_byte_order_mark() {
    let dir = scratch("guard_shown");
    let file = dir.join("input.sql");
    let long = "x".repeat(5_000_000);
    for (sql, starts) in [
        (
            format!("DELETE [{long}]"),
            "-- blocked: line 1: DELETE [xxx",
        ),
        (format!("{long} 1"), "-- blocked: line 1: xxx"),
    ] {
        fs::write(&file, sql).unwrap();
        let r = sqlh_args(&[DEAD, &["-i", file.to_str().unwrap()]].concat());
        assert_eq!(r.code, 5, "{}", &r.stdout[..100]);
        assert!(r.stdout.starts_with(starts), "{}", &r.stdout[..100]);
        assert!(r.stdout.len() < 500, "{}", r.stdout.len());
    }
    const BOM: &str = "<U+FEFF>SELECT starts the batch: U+FEFF is a byte order mark, which SQL \
                       Server doesn't read as whitespace, so it would run this as a stored \
                       procedure; nothing was run. Remove the mark";
    let r = sqlh_args(&[DEAD, &["-Q", "\u{FEFF}SELECT 1 AS a"]].concat());
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert_eq!(
        r.stdout.lines().next(),
        Some(format!("-- blocked: line 1: {BOM}").as_str())
    );
    assert!(!r.stdout.contains('\u{FEFF}'), "{}", r.stdout);
    // Two files' text run together: `decode` took the first BOM, and this one is at line 3.
    fs::write(&file, "\u{FEFF}SELECT 1 AS a\nGO\n\u{FEFF}SELECT 1 AS a").unwrap();
    let name = file.to_str().unwrap();
    let r = sqlh_args(&[DEAD, &["-i", name]].concat());
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert!(
        r.stdout.starts_with("-- blocked: line 3: <U+FEFF>SELECT"),
        "{}",
        r.stdout
    );
    assert!(!r.stdout.contains('\u{FEFF}'), "{}", r.stdout);
}

// A list's later names aren't left unread when an earlier one has a dot, and `#x` before a dot is
// no temp table (the guard's own tests have every statement).
#[test]
fn a_write_past_a_dotted_temp_name_never_connects() {
    for (sql, what) in [
        ("DROP TABLE #a.b, dbo.t", "DROP TABLE #a.b"),
        ("DROP TABLE IF EXISTS #a.b, dbo.t", "DROP TABLE #a.b"),
        ("DROP TABLE #x.dbo.t", "DROP TABLE #x.dbo.t"),
        ("DELETE #x.dbo.t", "DELETE #x.dbo.t"),
    ] {
        let r = sqlh_args(&[DEAD, &["-Q", sql]].concat());
        assert_eq!(r.code, 5, "{sql}: {}", r.stdout);
        assert_eq!(
            r.stdout.lines().next(),
            Some(
                format!(
                    "-- blocked: line 1: {what} would write; nothing was run. Rerun with \
                     --allow-write if the write is intended"
                )
                .as_str()
            )
        );
    }
}

// Decision 30(d) under a database whose collation folds accents, as measured by OBJECT_ID on one
// (DESIGN.md §7). This shape is never sent to a server: the refusal comes before any connection.
#[test]
fn an_accented_spelling_of_the_scan_never_connects() {
    for sql in [
        "SELECT * FROM s\u{FD}s.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
        "SELECT * FROM s\u{FD}\u{301}s.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
        "SELECT * FROM [\u{24C8}ys].dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
        "SELECT * FROM sys.dm_db_\u{ED}ndex_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
        "SELECT * FROM [some db].s\u{FD}s.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
    ] {
        let r = sqlh_args(&[DEAD, &["-Q", sql]].concat());
        assert_eq!(r.code, 5, "{sql}: {}", r.stdout);
        assert_eq!(
            r.stdout.lines().next(),
            Some(
                "-- blocked: line 1: sys.dm_db_index_physical_stats(NULL, ..., 'DETAILED') would \
                 read every page of every index in every database; nothing was run. Name the \
                 database and object, or use 'LIMITED'"
            ),
            "{sql}"
        );
    }
    // The scoped call and the mode that doesn't scan get as far as connecting.
    for sql in [
        "SELECT * FROM s\u{FD}s.dm_db_index_physical_stats(DB_ID(),NULL,NULL,NULL,'DETAILED')",
        "SELECT * FROM s\u{FD}s.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'LIMITED')",
    ] {
        let r = sqlh_args(&[DEAD, &["-Q", sql]].concat());
        assert_eq!(r.code, 2, "{sql}: {}", r.stdout);
    }
}

// Decision 64: `--allow-write` lifts decision 30(d)'s refusal, which doesn't offer it: the scan gets
// as far as the connect.
#[test]
fn allow_write_lets_the_scan_of_every_index_run() {
    let sql = "SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, 'DETAILED')";
    let r = sqlh_args(&[DEAD, &["-Q", sql]].concat());
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert!(!r.stdout.contains("--allow-write"), "{}", r.stdout);
    let r = sqlh_args(&[DEAD, &["--allow-write", "-Q", sql]].concat());
    assert_eq!(r.code, 2, "{}{}", r.stdout, r.stderr);
}

// Decision 55: a read-only run never connects, so the call can't reach a server; `--allow-write`
// gets it as far as the connect, as it does `OPENROWSET`.
#[test]
fn ai_generate_embeddings_never_connects_unless_writes_are_allowed() {
    const REASON: &str = "-- blocked: line 1: AI_GENERATE_EMBEDDINGS is not allowed in read-only \
                          mode: it can send its text to an outside endpoint (if it is a column \
                          name, write it as [";
    for (sql, spelled) in [
        (
            "SELECT AI_GENERATE_EMBEDDINGS(N'x' USE MODEL m)",
            "AI_GENERATE_EMBEDDINGS",
        ),
        (
            "SELECT ai_generate_embeddings /*c*/ (N'x', m)",
            "ai_generate_embeddings",
        ),
        (
            "SELECT Ai_Generate_Embeddings\u{A0}(N'x' USE MODEL m)",
            "Ai_Generate_Embeddings",
        ),
    ] {
        let r = sqlh_args(&[DEAD, &["-Q", sql]].concat());
        assert_eq!(r.code, 5, "{sql}: {}", r.stdout);
        assert_eq!(
            r.stdout.lines().next().unwrap_or(""),
            format!(
                "{REASON}{spelled}]); nothing was run. Rerun with --allow-write to run it as \
                 written"
            ),
            "{sql}"
        );
        let r = sqlh_args(&[DEAD, &["--allow-write", "-Q", sql]].concat());
        assert_eq!(r.code, 2, "{sql}: {}{}", r.stdout, r.stderr);
        assert!(
            r.stdout.starts_with("-- error: cannot connect")
                || r.stderr.starts_with("-- error: cannot connect"),
            "{sql}: {}{}",
            r.stdout,
            r.stderr
        );
    }
    // What a variable makes is what the guard reads.
    let r = sqlh_args(
        &[
            DEAD,
            &[
                "-v",
                "w=EMBEDDINGS",
                "-Q",
                "SELECT AI_GENERATE_$(w)(N'x', m)",
            ],
        ]
        .concat(),
    );
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert!(r.stdout.starts_with(REASON), "{}", r.stdout);
    let r = sqlh_args(
        &[
            DEAD,
            &["--check", "-Q", "SELECT AI_GENERATE_EMBEDDINGS(N'x', m)"],
        ]
        .concat(),
    );
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert!(
        r.stdout
            .lines()
            .next()
            .unwrap_or("")
            .ends_with("nothing was run. Rerun with --allow-write to compile it as written"),
        "{}",
        r.stdout
    );
    // Its advice, the word as text, another name: past the guard, to the closed port.
    for sql in [
        "SELECT [AI_GENERATE_EMBEDDINGS] FROM dbo.t",
        "SELECT 'AI_GENERATE_EMBEDDINGS(x)' AS a -- AI_GENERATE_EMBEDDINGS(x)",
        "SELECT AI_GENERATE_EMBEDDINGSX, XAI_GENERATE_EMBEDDINGS FROM dbo.t",
        "SELECT * FROM AI_GENERATE_CHUNKS(source = N'x', chunk_type = FIXED, chunk_size = 5)",
    ] {
        let r = sqlh_args(&[DEAD, &["-Q", sql]].concat());
        assert_eq!(r.code, 2, "{sql}: {}{}", r.stdout, r.stderr);
    }
    // sqlh's own SQL isn't classified, so a schema command takes the word as a name.
    for command in [
        &["describe", "dbo.AI_GENERATE_EMBEDDINGS"][..],
        &["def", "AI_GENERATE_EMBEDDINGS"],
        &["deps", "AI_GENERATE_EMBEDDINGS"],
        &["tables", "AI_GENERATE_EMBEDDINGS"],
        &["find", "AI_GENERATE_EMBEDDINGS"],
        &["find", "AI_GENERATE_EMBEDDINGS", "--text"],
    ] {
        let r = sqlh_args(&[DEAD, command].concat());
        assert_eq!(r.code, 2, "{command:?}: {}{}", r.stdout, r.stderr);
    }
}

// Decision 56: a call of the function that reads a URL is refused before anything connects, by
// any name that resolves to it, and `--allow-write` takes it to the server.
#[test]
fn the_function_that_reads_a_url_never_connects_unless_writes_are_allowed() {
    const REFUSAL: &str = "-- blocked: line 1: sys.fn_ledger_retrieve_digests_from_url is not \
                           allowed in read-only mode: it reads from a URL the query names, which \
                           can carry text off the server; nothing was run. Rerun with \
                           --allow-write to run it as written";
    for sql in [
        "SELECT * FROM sys.fn_ledger_retrieve_digests_from_url(N'https://example.invalid/x')",
        "SELECT * FROM fn_ledger_retrieve_digests_from_url /*c*/ (@p)",
        "SELECT * FROM master..FN_LEDGER_RETRIEVE_DIGESTS_FROM_URL(@p)",
        "SELECT * FROM [sys].[fn_ledger_retrieve_digests_from_url](@p)",
        "SELECT * FROM sys.objects CROSS APPLY sys.fn_ledger_retrieve_digests_from_url(name) AS u",
    ] {
        let r = sqlh_args(&[DEAD, &["-Q", sql]].concat());
        assert_eq!(r.code, 5, "{sql}: {}", r.stdout);
        assert_eq!(r.stdout.lines().next().unwrap_or(""), REFUSAL, "{sql}");
        let r = sqlh_args(&[DEAD, &["--allow-write", "-Q", sql]].concat());
        assert_eq!(r.code, 2, "{sql}: {}{}", r.stdout, r.stderr);
    }
    // What a variable makes is what the guard reads.
    let r = sqlh_args(
        &[
            DEAD,
            &[
                "-v",
                "f=fn_ledger_retrieve_digests_from_url",
                "-Q",
                "SELECT * FROM sys.$(f)(@p)",
            ],
        ]
        .concat(),
    );
    assert_eq!(r.code, 5, "{}", r.stdout);
    // A column of that name, the name as text, a name mostly beyond ASCII: to the closed port.
    for sql in [
        "SELECT fn_ledger_retrieve_digests_from_url FROM dbo.t",
        "SELECT 'sys.fn_ledger_retrieve_digests_from_url(@p)' AS a",
        "SELECT * FROM \u{8868}.\u{95A2}\u{6570}(1)",
    ] {
        let r = sqlh_args(&[DEAD, &["-Q", sql]].concat());
        assert_eq!(r.code, 2, "{sql}: {}{}", r.stdout, r.stderr);
    }
}

// Decision 57: `USE MODEL` inside a call never connects, and `USE model`, the statement, does.
#[test]
fn use_model_inside_a_call_never_connects_unless_writes_are_allowed() {
    const REFUSAL: &str = "-- blocked: line 1: USE MODEL is not allowed in read-only mode: it \
                           names an external model, which can send text to an outside endpoint; \
                           nothing was run. Rerun with --allow-write to run it as written";
    let sql = "SELECT VECTOR_DISTANCE(N'x' USE MODEL m) AS d";
    let r = sqlh_args(&[DEAD, &["-Q", sql]].concat());
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert_eq!(r.stdout.lines().next().unwrap_or(""), REFUSAL);
    for args in [
        &["--allow-write", "-Q", sql][..],
        &["-Q", "USE model; SELECT 1 AS a"],
        &[
            "-Q",
            "SELECT * FROM t OPTION (USE HINT ('FORCE_LEGACY_CARDINALITY_ESTIMATION'))",
        ],
    ] {
        let r = sqlh_args(&[DEAD, args].concat());
        assert_eq!(r.code, 2, "{args:?}: {}{}", r.stdout, r.stderr);
    }
}

// Decision 59: a numbered RAISERROR never connects, and a quoted message does.
#[test]
fn a_numbered_raiserror_never_connects_unless_writes_are_allowed() {
    const REFUSAL: &str = "-- blocked: line 1: RAISERROR with a message number, or a variable \
                           that can hold one, can write to the error log, which a rollback can't \
                           undo; nothing was run. Quote the message instead, as in \
                           RAISERROR('%s', 16, 1, @msg), or rerun with --allow-write to run it as \
                           written";
    let sql = "RAISERROR(14152, 10, 1)";
    let r = sqlh_args(&[DEAD, &["-Q", sql]].concat());
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert_eq!(r.stdout.lines().next().unwrap_or(""), REFUSAL);
    for args in [
        &["--allow-write", "-Q", sql][..],
        &["-Q", "RAISERROR('%s', 16, 1, N'x')"],
    ] {
        let r = sqlh_args(&[DEAD, args].concat());
        assert_eq!(r.code, 2, "{args:?}: {}{}", r.stdout, r.stderr);
    }
}

// Decision 62: a listed procedure in another case never connects, and in its own spelling does.
#[test]
fn a_listed_procedure_in_another_case_never_connects() {
    const REFUSAL: &str = "-- blocked: line 1: a procedure call Sp_Who: only the lowercase \
                           spelling is taken as the system procedure (in a case-sensitive database \
                           another case can name a different one); nothing was run. Write it as \
                           sp_who, or rerun with --allow-write to run it as written";
    let r = sqlh_args(&[DEAD, &["-Q", "Sp_Who"]].concat());
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert_eq!(r.stdout.lines().next().unwrap_or(""), REFUSAL);
    // R54: `master` too, since a database compares by the server's collation.
    for sql in [
        "EXEC MASTER.dbo.xp_readerrorlog",
        "EXEC [MASTER].[dbo].[xp_readerrorlog]",
    ] {
        let r = sqlh_args(&[DEAD, &["-Q", sql]].concat());
        assert_eq!(r.code, 5, "{sql}: {}", r.stdout);
        assert!(
            r.stdout.contains("Write it as xp_readerrorlog"),
            "{sql}: {}",
            r.stdout
        );
    }
    for args in [
        &["--allow-write", "-Q", "Sp_Who"][..],
        &["-Q", "sp_who"],
        &["-Q", "EXEC master.dbo.sp_who"],
    ] {
        let r = sqlh_args(&[DEAD, args].concat());
        assert_eq!(r.code, 2, "{args:?}: {}{}", r.stdout, r.stderr);
    }
}

// Decision 61: a write through an alias named like a temp table never connects, and one to the
// temp table does.
#[test]
fn a_write_through_an_alias_named_like_a_temp_table_never_connects() {
    const REFUSAL: &str = "-- blocked: line 1: #o here isn't a temp table but an alias or a \
                           common table expression's name, through which a write would reach the \
                           table behind it; nothing was run. Name it without the #, or rerun with \
                           --allow-write to run it as written";
    let sql = "UPDATE #o SET a = 1 FROM dbo.Orders AS #o";
    let r = sqlh_args(&[DEAD, &["-Q", sql]].concat());
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert_eq!(r.stdout.lines().next().unwrap_or(""), REFUSAL);
    for args in [
        &["--allow-write", "-Q", sql][..],
        &[
            "-Q",
            "UPDATE #o SET a = 1 FROM #o JOIN dbo.Orders AS o ON o.a = #o.a",
        ],
    ] {
        let r = sqlh_args(&[DEAD, args].concat());
        assert_eq!(r.code, 2, "{args:?}: {}{}", r.stdout, r.stderr);
    }
}

// plan-history.md 2.13, Windows shells and paths. The measurements are in
// docs/notes/windows-shells.md.

/// The text format writes a backslash as two (DESIGN.md §5.1).
fn text_escaped(text: &str) -> String {
    text.replace('\\', r"\\")
}

/// The sentence the Git Bash hint ends with, for the Windows spelling `windows`.
fn git_bash_hint(windows: &str) -> String {
    format!(
        "that is a Git Bash path, which only Git Bash converts; in cmd.exe and PowerShell write \
         {windows} or {}",
        windows.replace('\\', "/")
    )
}

/// The first line of the output of a run that ended in a usage error.
fn error_line(r: &Run) -> &str {
    assert_eq!(r.code, 3, "{}", r.stdout);
    r.stdout.lines().next().unwrap_or("")
}

// cmd.exe and PowerShell don't convert Git Bash's /c/dir paths, and Windows reads them as \c\dir
// on the current drive. A path in that form that isn't found says so and names the spellings
// that work, for -i, -o and SQLH_CONFIG. (Git Bash converts such arguments before sqlh sees
// them, so this is what cmd.exe and PowerShell users get.) The folder named below must not
// exist on the current drive, which the first assertion checks.
#[test]
fn a_git_bash_path_that_is_not_found_names_the_windows_spelling() {
    let gone = Path::new("/c/sqlh-no-such-dir");
    assert!(
        !gone.exists(),
        "this test needs a folder named \\c\\sqlh-no-such-dir to be missing on the current drive"
    );

    let r = sqlh_args(&["-i", "/c/sqlh-no-such-dir/in.sql"]);
    let line = error_line(&r);
    assert!(
        line.starts_with("-- error: -i /c/sqlh-no-such-dir/in.sql: "),
        "{line}"
    );
    let hint = text_escaped(&git_bash_hint(r"C:\sqlh-no-such-dir\in.sql"));
    assert!(line.ends_with(&format!("; {hint}")), "{line}");

    // In json the same text is a string, so a backslash is the JSON escape of one.
    let r = sqlh_args(&["--format", "json", "-i", "/c/sqlh-no-such-dir/in.sql"]);
    assert_eq!(r.code, 3, "{}", r.stdout);
    let doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("a json document");
    let error = doc["error"].as_str().expect("an error string");
    assert!(
        error.ends_with(&format!(
            "; {}",
            git_bash_hint(r"C:\sqlh-no-such-dir\in.sql")
        )),
        "{error}"
    );

    // -o: the folder isn't found for the output file either, and isn't created.
    let r = sqlh_args(&["-Q", "SELECT 1", "-o", "/c/sqlh-no-such-dir/out.txt"]);
    let line = error_line(&r);
    assert!(
        line.starts_with("-- error: -o /c/sqlh-no-such-dir/out.txt: "),
        "{line}"
    );
    let hint = text_escaped(&git_bash_hint(r"C:\sqlh-no-such-dir\out.txt"));
    assert!(line.ends_with(&format!("; {hint}")), "{line}");

    // SQLH_CONFIG: a missing profiles file is normally "no profiles yet", and saving one
    // creates its folder, which here would be \c\sqlh-no-such-dir on the current drive. Every
    // command that reads or writes the file refuses it first.
    let config = "/c/sqlh-no-such-dir/profiles.toml";
    let hint = text_escaped(&git_bash_hint(r"C:\sqlh-no-such-dir\profiles.toml"));
    for args in [
        vec!["profiles", "list"],
        vec!["profiles", "rm", "nothing"],
        vec!["--profile", "dev", "-Q", "SELECT 1"],
    ] {
        let r = run(sqlh().env("SQLH_CONFIG", config).args(&args));
        assert_eq!(
            error_line(&r),
            format!(
                "-- error: SQLH_CONFIG /c/sqlh-no-such-dir/profiles.toml: the folder wasn't \
                 found; {hint}"
            ),
            "{args:?}"
        );
    }
    assert!(!gone.exists(), "a command created the folder");

    // The hint is only for a Git Bash path. Other paths that aren't found get the plain error.
    for path in [
        r"C:\sqlh-no-such-dir\in.sql",
        "C:/sqlh-no-such-dir/in.sql",
        "/tmp/sqlh-no-such-dir/in.sql",
        "//localhost/sqlh-no-such-share/in.sql",
        "sqlh-no-such-dir/in.sql",
    ] {
        let r = sqlh_args(&["-i", path]);
        let line = error_line(&r);
        assert!(
            line.starts_with("-- error: -i ") && !line.contains("Git Bash"),
            "{path}: {line}"
        );
    }
}

/// `dir\rel` as a UNC path to this computer's administrative share (`\\localhost\C$\...`), if it
/// can be reached. It can't on a machine without the share or without the right to use it.
#[cfg(windows)]
fn unc_to_this_machine(dir: &Path, rel: &str) -> Option<String> {
    let native = dir.display().to_string();
    let (drive, rest) = native.split_once(":\\")?;
    let unc = format!(r"\\localhost\{drive}$\{rest}\{rel}");
    // The directory is what has to be reachable; the file may not exist yet.
    let reachable = fs::metadata(Path::new(&unc).parent()?).is_ok();
    reachable.then_some(unc)
}

/// The ways to write the path of `rel` (relative to `dir`, written with backslashes) when the
/// working directory is `dir`. A UNC form comes last when this machine's own share can be
/// reached.
fn spellings(dir: &Path, rel: &str) -> Vec<(&'static str, String)> {
    let native = dir.join(rel).display().to_string();
    let parent = dir.file_name().unwrap().to_string_lossy().into_owned();
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut forms = vec![
        ("backslashes", native.clone()),
        ("forward slashes", native.replace('\\', "/")),
        (
            "mixed slashes",
            format!("{}/{}", dir.display(), rel.replace('\\', "/")),
        ),
        ("relative", rel.to_owned()),
        ("relative with .", format!(r".\{rel}")),
        ("relative with ..", format!(r"..\{parent}\{rel}")),
        ("relative, forward slashes", rel.replace('\\', "/")),
    ];
    #[cfg(windows)]
    if let Some(unc) = unc_to_this_machine(dir, rel) {
        forms.push(("UNC", unc));
    }
    forms
}

// plan-history.md 2.13: -i, -o and SQLH_CONFIG take C:\dir, C:/dir, mixed slashes, relative paths
// (with . and ..), UNC paths and paths with spaces. A blocked statement ends the run at the
// guard (exit 5) without connecting, so exit 5 means the input was read, the output file got
// the refusal, and (for SQLH_CONFIG) the profile was found: without it the exit would be 3.
// The folder and the files have a space in their names, so every form is one with spaces too.
// The forms run side by side, each with its own output file: the UNC ones are slow.
#[test]
fn path_forms_work_for_input_output_and_config() {
    let blocked = "UPDATE dbo.T SET x = 1";
    let profiles =
        "[profiles.win]\nserver = \"127.0.0.1,1\"\nauth = \"windows\"\nlogin_timeout = 1\n";
    let dir = scratch("path forms");
    let dir = dir.as_path();
    fs::write(dir.join("in file.sql"), blocked).unwrap();
    fs::write(dir.join("profiles file.toml"), profiles).unwrap();
    let inputs = spellings(dir, "in file.sql");
    let configs = spellings(dir, "profiles file.toml");
    if !inputs.iter().any(|(name, _)| *name == "UNC") {
        eprintln!("skipped: no UNC path to this machine (\\\\localhost\\C$) is reachable");
    }
    std::thread::scope(|scope| {
        for (n, ((name, input_form), (_, config_form))) in inputs.iter().zip(&configs).enumerate() {
            scope.spawn(move || {
                // -i
                let r = run(sqlh().current_dir(dir).args(["-i", input_form]));
                assert_eq!(r.code, 5, "-i {name}: {input_form}: {}", r.stdout);
                assert!(
                    r.stdout.contains("-- blocked: line 1: UPDATE dbo.T"),
                    "-i {name}: {input_form}"
                );

                // -o: the refusal lands in the file, and nothing else is left in the folder.
                let output = format!("out {n}.txt");
                let output_form = &spellings(dir, &output)[n].1;
                let r = run(sqlh()
                    .current_dir(dir)
                    .args(["-Q", blocked, "-o", output_form]));
                assert_eq!(
                    r.code, 5,
                    "-o {name}: {output_form}: {}{}",
                    r.stdout, r.stderr
                );
                let written = fs::read_to_string(dir.join(&output))
                    .unwrap_or_else(|e| panic!("-o {name}: {output_form}: {e}"));
                assert!(
                    written.starts_with("-- blocked: line 1: UPDATE dbo.T"),
                    "-o {name}: {written}"
                );

                // SQLH_CONFIG
                let r = run(sqlh()
                    .current_dir(dir)
                    .env("SQLH_CONFIG", config_form)
                    .args(["--profile", "win", "-Q", blocked]));
                assert_eq!(r.code, 5, "SQLH_CONFIG {name}: {config_form}: {}", r.stdout);

                // The same file spelled two ways is still the same file: -o can't overwrite -i.
                let native = dir.join("in file.sql").display().to_string();
                let r = run(sqlh()
                    .current_dir(dir)
                    .args(["-i", input_form, "-o", &native]));
                assert_eq!(r.code, 3, "-i {name} -o {native}: {}", r.stdout);
                assert!(
                    r.stdout.contains("would overwrite the input file"),
                    "-i {name} -o {native}: {}",
                    r.stdout
                );
            });
        }
    });
    assert_eq!(
        fs::read_to_string(dir.join("in file.sql")).unwrap(),
        blocked
    );
    let left = names(dir);
    assert!(
        !left.iter().any(|n| n.ends_with(".partial")),
        "a .partial file was left: {left:?}"
    );
}

/// Runs `command` with `input` on stdin.
fn run_with_stdin(command: &mut Command, input: &[u8]) -> Run {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("sqlh starts");
    let writer = feed(&mut child, input);
    let r = finish(child);
    writer
        .join()
        .expect("the writer ends")
        .expect("input is accepted");
    r
}

/// Writes `input` to `child`'s piped stdin on a thread of its own, then closes it, so the
/// watchdog that waits for the child covers the write too (R43): a child that stops reading
/// would otherwise hold a write longer than the pipe's 4 KiB for good, before any watchdog
/// started. A kill breaks the pipe, so the writer always ends.
fn feed(
    child: &mut std::process::Child,
    input: &[u8],
) -> std::thread::JoinHandle<std::io::Result<()>> {
    let mut stdin = child.stdin.take().expect("a piped stdin");
    let input = input.to_vec();
    std::thread::spawn(move || std::io::Write::write_all(&mut stdin, &input))
}

/// Runs `command` with `sql` on its stdin, under the watchdog at `limit`, and never panics:
/// a fixture's cleanup calls it (`Live::write`) while a failed test unwinds, where a second
/// panic would abort the test process. Whatever goes wrong comes back as a failed run (exit
/// code -1) with the error and what the run wrote: a spawn or write error, a run killed at
/// `limit`, and an OS error the watchdog meets (`try_bounded_child`, R45). `faults` makes
/// one of those fail on purpose, for the test that shows it; `feed` makes the writer
/// thread's start fail.
fn write_never_panicking(command: &mut Command, sql: &str, limit: Duration, faults: Faults) -> Run {
    let failed = |error: String, stdout: String, stderr: String| Run {
        code: -1,
        stdout,
        stderr: if stderr.is_empty() {
            error
        } else {
            format!("{error}\n{stderr}")
        },
    };
    let child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(e) => return failed(e.to_string(), String::new(), String::new()),
    };
    // The SQL is written on a thread of its own, so the watchdog covers the write too.
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return failed("no piped stdin".into(), String::new(), String::new());
    };
    let input = sql.as_bytes().to_vec();
    let started = if faults.feed {
        Err(std::io::Error::other(
            "the writer thread couldn't be started (injected)",
        ))
    } else {
        std::thread::Builder::new().spawn(move || std::io::Write::write_all(&mut stdin, &input))
    };
    let writer = match started {
        Ok(writer) => writer,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return failed(e.to_string(), String::new(), String::new());
        }
    };
    let watched = try_bounded_child(child, Instant::now(), limit, faults);
    let written = writer.join();
    match watched {
        Err(WatchFailed { error, run }) => failed(error.to_string(), run.stdout, run.stderr),
        Ok(b) if b.killed => failed(
            format!("still running after {limit:?}, killed"),
            b.run.stdout,
            b.run.stderr,
        ),
        Ok(b) => match written {
            Ok(Err(e)) => failed(e.to_string(), b.run.stdout, b.run.stderr),
            _ => b.run,
        },
    }
}

// plan-history.md 2.13: what a shell pipes to sqlh is whatever its encoding makes of the text.
// UTF-8 with or without a BOM, and UTF-16 with one (what `>` in Windows PowerShell 5.1 writes), are
// read as they are. Anything else (cmd.exe at an OEM code page, PowerShell with $OutputEncoding
// set to the console's) isn't valid UTF-8 and is refused with what to change. Text already
// turned into "?" can't be told from a question mark; DESIGN.md §4.1 and --help warn about it.
#[test]
fn piped_text_in_another_encoding_is_refused_and_utf8_is_read_as_it_is() {
    // OEM code page 437: e acute is the single byte 0x82, at offset 11.
    let oem = b"UPDATE [Caf\x82] SET x = 1";
    for args in [vec![], vec!["-i", "-"]] {
        let r = run_with_stdin(sqlh().args(&args), oem);
        assert_eq!(
            error_line(&r),
            "-- error: stdin: not valid UTF-8 (byte 11); save it as UTF-8, or UTF-16 with a BOM. \
             Piped text is encoded by the shell: in cmd.exe run chcp 65001 first, in Windows \
             PowerShell run $OutputEncoding = [Text.Encoding]::UTF8 first, or pass the SQL with \
             -Q or -i",
            "{args:?}"
        );
    }
    // The same bytes in a file were saved that way, so the advice is about saving it.
    let dir = scratch("piped_encodings");
    fs::write(dir.join("oem.sql"), oem).unwrap();
    let r = sqlh_args(&["-i", &dir.join("oem.sql").display().to_string()]);
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert!(r.stdout.contains("not valid UTF-8 (byte 11);") && !r.stdout.contains("chcp"));

    // UTF-8 (what PowerShell 7 and Git Bash send), with a BOM (what Windows PowerShell 5.1
    // sends after $OutputEncoding = [Text.Encoding]::UTF8), and UTF-16 with a BOM: the
    // identifier arrives intact, which the refusal shows.
    let sql = "UPDATE [Caf\u{e9} \u{2026}] SET x = 1";
    let mut with_bom = vec![0xEF, 0xBB, 0xBF];
    with_bom.extend_from_slice(sql.as_bytes());
    let mut utf16 = vec![0xFF, 0xFE];
    utf16.extend(sql.encode_utf16().flat_map(u16::to_le_bytes));
    for (what, bytes) in [
        ("utf-8", sql.as_bytes().to_vec()),
        ("utf-8 with a BOM", with_bom),
        ("utf-16 with a BOM", utf16),
    ] {
        let r = run_with_stdin(&mut sqlh(), &bytes);
        assert_eq!(r.code, 5, "{what}: {}", r.stdout);
        assert!(
            r.stdout
                .contains("-- blocked: line 1: UPDATE [Caf\u{e9} \u{2026}] would write"),
            "{what}: {}",
            r.stdout
        );
    }
}

// schema-commands.md: what a schema command refuses before connecting. A temporary table is
// another session's (exit 1, like an unknown name); --check, and SQL given with -Q, have no
// meaning for a command that runs its own SQL (exit 3). Nothing connects: the server named is
// a closed port, which would be exit 2.
#[test]
fn schema_commands_refuse_what_they_cannot_answer_before_connecting() {
    let closed = ["-S", "127.0.0.1,1", "-l", "1"];
    let run = |args: &[&str]| run(sqlh().args(closed).args(args));
    let r = run(&["describe", "#orders"]);
    assert_eq!(r.code, 1, "{}", r.stdout);
    assert!(
        r.stdout.contains(
            "-- error: #orders is a temporary table, which only the session that made it can see"
        ),
        "{}",
        r.stdout
    );
    let r = run(&["--check", "tables"]);
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert!(
        r.stdout
            .contains("--check compiles your SQL; a schema command runs its own"),
        "{}",
        r.stdout
    );
    let r = run(&["-Q", "SELECT 1", "dbs"]);
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert!(
        r.stdout.contains("give it without -Q or -i"),
        "{}",
        r.stdout
    );
    let r = run(&["describe", "a", "--text"]);
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert!(
        r.stdout.contains("--text only applies to sqlh find"),
        "{}",
        r.stdout
    );
    // R27: a name is parsed before connecting; an invalid part, or a server, is refused.
    let long = format!("[{}].p", "s".repeat(129));
    for (name, why) in [
        (long.as_str(), "a part is longer than 128 characters"),
        ("a.b.c.d.e", "it has more than four parts"),
        ("[dbo.p", "a delimited part isn't closed"),
        ("srv.db.dbo.p", "names a server (srv)"),
    ] {
        let r = run(&["def", name]);
        assert_eq!(r.code, 3, "{name}: {}", r.stdout);
        assert!(r.stdout.contains(why), "{name}: {}", r.stdout);
    }
}

// schema-commands.md §6.9: errorlog's options are checked before anything connects, each
// refusal exit 3 with its reason; the server named is a closed port, which would be exit 2.
#[test]
fn errorlog_refuses_its_bad_options_before_connecting() {
    let run = |args: &[&str]| run(sqlh().args(DEAD).args(args));
    let since = "expected 30m, 12h, 7d or a server-local time like 2026-11-20 08:00 (no offset)";
    for (args, wanted) in [
        (
            &["errorlog", "--since", "0m"][..],
            format!("--since 0m: {since}"),
        ),
        (
            &["errorlog", "--since", "3651d"][..],
            format!("--since 3651d: {since}"),
        ),
        (
            &["errorlog", "--since", "2026-02-29"][..],
            format!("--since 2026-02-29: {since}"),
        ),
        (
            &["errorlog", "--since", "2026-11-20T08:00+01:00"][..],
            format!("--since 2026-11-20T08:00+01:00: {since}"),
        ),
        (
            &["errorlog", "--search", " "][..],
            "--search takes 1 to 500 characters and no control characters".into(),
        ),
        (
            &["errorlog", "--search", "a\tb"][..],
            "--search takes 1 to 500 characters and no control characters".into(),
        ),
        (
            &["errorlog", "--archive", "100"][..],
            "--archive 100: expected 0 to 99".into(),
        ),
        (
            &["errorlog", "--archive", "-1"][..],
            "--archive -1: expected 0 to 99".into(),
        ),
        (
            &["errorlog", "--since", "1h", "--archive", "1"][..],
            "--since and --archive don't combine: --since reads back through the archives its \
             window needs"
                .into(),
        ),
        (
            &["errorlog", "x"][..],
            "errorlog takes --since, --search, --agent and --archive, not \"x\"".into(),
        ),
        (
            &["--since", "1h", "-Q", "SELECT 1"][..],
            "--since only applies to sqlh errorlog".into(),
        ),
        (
            &["tables", "--search", "x"][..],
            "--search only applies to sqlh errorlog and sqlh profiles list".into(),
        ),
        (
            &["--agent", "SELECT 1"][..],
            "--agent only applies to sqlh errorlog".into(),
        ),
        (
            &["dbs", "--archive", "1"][..],
            "--archive only applies to sqlh errorlog".into(),
        ),
        (
            &["--check", "errorlog"][..],
            "--check compiles your SQL; a schema command runs its own".into(),
        ),
        (
            &["-Q", "SELECT 1", "errorlog"][..],
            "a schema command runs its own SQL; give it without -Q or -i".into(),
        ),
    ] {
        let r = run(args);
        assert_eq!(r.code, 3, "{args:?}: {}{}", r.stdout, r.stderr);
        assert!(
            r.stdout.contains(&format!("-- error: {wanted}")),
            "{args:?}: {}",
            r.stdout
        );
    }
}

// schema-commands.md §6.8: activity takes nothing, and what it is given is refused before
// anything connects, exit 3; the server named is a closed port, which would be exit 2.
#[test]
fn activity_refuses_what_it_is_given_before_connecting() {
    let run = |args: &[&str]| run(sqlh().args(DEAD).args(args));
    for (args, wanted) in [
        (&["activity", "--plans"][..], "invalid option '--plans'"),
        (
            &["activity", "54"][..],
            "activity takes no arguments, not \"54\"",
        ),
        (
            &["activity", "--since", "1h"][..],
            "--since only applies to sqlh errorlog",
        ),
        (
            &["activity", "--text"][..],
            "--text only applies to sqlh find",
        ),
        (
            &["--check", "activity"][..],
            "--check compiles your SQL; a schema command runs its own",
        ),
        (
            &["-Q", "SELECT 1", "activity"][..],
            "a schema command runs its own SQL; give it without -Q or -i",
        ),
    ] {
        let r = run(args);
        assert_eq!(r.code, 3, "{args:?}: {}{}", r.stdout, r.stderr);
        assert!(
            r.stdout.contains(&format!("-- error: {wanted}")),
            "{args:?}: {}",
            r.stdout
        );
    }
}

// AGENTS.md: models read --help, so it stays short. plan-history.md 2.13 holds it at 62 lines.
#[test]
fn help_stays_within_its_line_budget() {
    let r = sqlh_args(&["--help"]);
    assert_eq!(r.code, 0);
    let lines = r.stdout.lines().count();
    assert!(lines <= 62, "--help is {lines} lines");
}

/// `text` as UTF-16LE in base64, the form PowerShell's `-EncodedCommand` takes.
#[cfg(windows)]
fn base64_of_utf16(text: &str) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut encoded = String::new();
    for chunk in bytes.chunks(3) {
        let group = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        let digit = |shift: u32| DIGITS[(group >> shift) as usize & 63] as char;
        encoded.push(digit(18));
        encoded.push(digit(12));
        encoded.push(if chunk.len() > 1 { digit(6) } else { '=' });
        encoded.push(if chunk.len() > 2 { digit(0) } else { '=' });
    }
    encoded
}

/// A shell a person types commands in.
#[cfg(windows)]
#[derive(Clone, Copy)]
enum Shell {
    Cmd,
    PowerShell51,
    PowerShell7,
}

#[cfg(windows)]
impl Shell {
    fn name(self) -> &'static str {
        match self {
            Shell::Cmd => "cmd.exe",
            Shell::PowerShell51 => "Windows PowerShell 5.1",
            Shell::PowerShell7 => "PowerShell 7",
        }
    }

    /// Whether the shell is installed. cmd.exe and Windows PowerShell 5.1 come with Windows.
    fn installed(self) -> bool {
        match self {
            Shell::Cmd | Shell::PowerShell51 => true,
            Shell::PowerShell7 => Command::new("pwsh.exe")
                .args(["-NoProfile", "-Command", "exit 0"])
                .output()
                .is_ok(),
        }
    }

    /// Runs `line` the way it is typed at the prompt, in `dir`, with `sqlh` resolving to the
    /// binary under test, in a console of its own so no window opens and no earlier
    /// code page applies.
    fn run(self, line: &str, dir: &Path, env: &[(&str, String)]) -> Run {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut command = match self {
            Shell::Cmd => {
                // /s takes off exactly the outer quotes, as typing at a prompt would, and /d
                // skips the AutoRun commands some machines have in the registry.
                let mut command = Command::new("cmd.exe");
                command.raw_arg(format!("/d /s /c \"{line}\""));
                command
            }
            Shell::PowerShell51 | Shell::PowerShell7 => {
                // -EncodedCommand (the script as base64 of UTF-16) puts the line in front of
                // the parser unchanged, and unlike a script file no execution policy can
                // block it.
                let script = format!("{line}\r\nexit $LASTEXITCODE\r\n");
                let exe = if matches!(self, Shell::PowerShell7) {
                    "pwsh.exe"
                } else {
                    "powershell.exe"
                };
                let mut command = Command::new(exe);
                command.args(["-NoProfile", "-NonInteractive", "-EncodedCommand"]);
                command.arg(base64_of_utf16(&script));
                command
            }
        };
        let sqlh_dir = exe().parent().unwrap();
        let path = std::env::var("PATH").unwrap_or_default();
        // Isolated from the machine's profiles and SQLCMD* variables, as `sqlh()` is, before
        // the caller's own `env` (a test's profiles file). Without the profiles file, a
        // default profile on the machine answered first (R76).
        isolated(&mut command)
            .current_dir(dir)
            .env("PATH", format!("{};{path}", sqlh_dir.display()))
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        run(&mut command)
    }
}

// plan-history.md 2.13: the examples in --help run as written in cmd.exe, Windows PowerShell 5.1
// and PowerShell 7, the shells a person (or an agent's harness) is likely to be in. (Git Bash is
// checked by hand: docs/notes/windows-shells.md.) A listener that closes every connection
// stands in for the server, and `myserver` is swapped for it, so the run gets as far as the
// connect (exit 2) only if the shell handed sqlh the arguments the help meant: the input file
// was found and read, the options parsed, the profile found, and the server named is the one
// in the line. The examples use no other name for a server, so nothing else is rewritten.
#[cfg(windows)]
#[test]
fn the_help_examples_run_as_written_in_every_shell() {
    let help = sqlh_args(&["--help"]);
    assert_eq!(help.code, 0);
    let examples: Vec<String> = help
        .stdout
        .lines()
        .skip_while(|l| !l.starts_with("EXAMPLES"))
        .skip(1)
        .take_while(|l| l.starts_with("  sqlh "))
        .map(|l| {
            let command = l.trim().split("   (").next().unwrap_or("");
            command.to_owned()
        })
        .collect();
    assert!(
        examples.len() >= 4,
        "--help has {} examples",
        examples.len()
    );

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = format!("127.0.0.1,{}", listener.local_addr().unwrap().port());
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            drop(connection);
        }
    });

    let base = scratch("help_examples");
    let config = base.join("profiles.toml");
    fs::write(
        &config,
        format!("[profiles.dev]\nserver = \"{server}\"\nauth = \"windows\"\nlogin_timeout = 10\n"),
    )
    .unwrap();
    let env = [
        ("SQLH_CONFIG", config.display().to_string()),
        // Only the example that names a login needs a password; this one is never sent.
        ("SQLCMDPASSWORD", "not-a-real-password".to_owned()),
    ];

    let shells: Vec<Shell> = [Shell::Cmd, Shell::PowerShell51, Shell::PowerShell7]
        .into_iter()
        .filter(|shell| {
            let installed = shell.installed();
            if !installed {
                eprintln!("skipped: {} isn't installed here", shell.name());
            }
            installed
        })
        .collect();
    // Each shell in its own thread, as starting Windows PowerShell takes a moment, and in a
    // working directory of its own, since one example writes report.txt.
    let results: Vec<_> = shells
        .iter()
        .map(|&shell| {
            let dir = base.join(format!("shell-{}", shell as u8));
            fs::create_dir_all(dir.join("my queries")).unwrap();
            fs::write(dir.join("report.sql"), "SELECT 1").unwrap();
            fs::write(dir.join("my queries").join("report.sql"), "SELECT 1").unwrap();
            let (env, server, examples) = (env.clone(), server.clone(), examples.clone());
            std::thread::spawn(move || {
                examples
                    .iter()
                    .enumerate()
                    .map(|(n, example)| {
                        let line = example
                            .replace("myserver,1433", &server)
                            .replace("myserver", &server);
                        // Each example writes its own report.txt, so clear the last one's.
                        let _ = fs::remove_file(dir.join("report.txt"));
                        let r = shell.run(&line, &dir, &env);
                        let output = fs::read_to_string(dir.join("report.txt")).unwrap_or_default();
                        (n, line, r, output)
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    for (shell, result) in shells.iter().zip(results) {
        for (n, line, r, report) in result.join().unwrap() {
            let what = format!("{}, example {}: {line}", shell.name(), n + 1);
            // -o sends the output to report.txt; the others print it.
            let text = format!("{}{report}", r.stdout);
            assert_eq!(r.code, 2, "{what}\n{text}\n{}", r.stderr);
            assert!(
                text.contains(&format!("-- error: cannot connect to {server}")),
                "{what}\n{text}\n{}",
                r.stderr
            );
        }
    }
}

// plan-history.md 2.13, DESIGN.md §4.1: `-Q "..."` with single quotes inside reaches sqlh as typed
// in every shell, a space, brackets and a non-ASCII letter included. A blocked statement shows the
// name it writes to, so the refusal proves what arrived. The same line with a character that
// belongs to a shell would not: DESIGN.md lists them, and docs/notes/windows-shells.md has the
// measurements, so they aren't re-run here.
#[cfg(windows)]
#[test]
fn the_documented_q_form_reaches_sqlh_intact_in_every_shell() {
    let line = "sqlh -Q \"UPDATE [it's a caf\u{e9}] SET x = 'it''s'\"";
    let base = scratch("q_form");
    let results: Vec<_> = [Shell::Cmd, Shell::PowerShell51, Shell::PowerShell7]
        .into_iter()
        .filter(|shell| shell.installed())
        .map(|shell| {
            let dir = base.join(format!("shell-{}", shell as u8));
            fs::create_dir_all(&dir).unwrap();
            std::thread::spawn(move || (shell, shell.run(line, &dir, &[])))
        })
        .collect();
    assert!(!results.is_empty());
    for result in results {
        let (shell, r) = result.join().unwrap();
        assert_eq!(r.code, 5, "{}: {}{}", shell.name(), r.stdout, r.stderr);
        assert!(
            r.stdout
                .contains("-- blocked: line 1: UPDATE [it's a caf\u{e9}] would write"),
            "{}: {}",
            shell.name(),
            r.stdout
        );
    }
}

// plan-history.md 2.13: sqlh leaves the console's code page as it found it. It used to switch the
// console to UTF-8 whenever stdout was a console and never switch back, so every program run
// afterwards in that console (and every later PowerShell 5.1 session) inherited UTF-8. The
// switch was never needed: Rust writes a console as UTF-16. The check needs a console that
// sqlh's stdout is, so a hidden one is made, started at code page 437 whatever this machine's
// default is, and the code page is read back after sqlh has run in it.
#[cfg(windows)]
#[test]
fn sqlh_leaves_the_console_code_page_alone() {
    let exe = exe().display().to_string();
    let dir = scratch("console_code_page");
    let result = dir.join("code-page.txt");
    // `chcp` sets both code pages; reading the output one needs the API, here through
    // PowerShell, because `chcp` and `mode con` report the input page.
    let inner = format!(
        "chcp 437>nul & \"{exe}\" --help & \"{exe}\" -Q \"UPDATE dbo.T SET x = 1\" \
         & powershell.exe -NoProfile -Command [Console]::OutputEncoding.CodePage > \"{}\"",
        result.display()
    );
    // Started without redirected handles, the child's stdout is its own hidden console, and
    // so is sqlh's inside it. Windows PowerShell does that through .NET.
    let launcher = "$i = New-Object System.Diagnostics.ProcessStartInfo; \
        $i.FileName = 'cmd.exe'; $i.Arguments = '/d /s /c \"' + $env:SQLH_TEST_LINE + '\"'; \
        $i.UseShellExecute = $false; $i.CreateNoWindow = $true; \
        $p = [System.Diagnostics.Process]::Start($i); $p.WaitForExit()";
    let r = run(Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", launcher])
        .env("SQLH_TEST_LINE", inner)
        .stdin(Stdio::null()));
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let page = fs::read_to_string(&result).expect("the code page was written");
    assert_eq!(
        page.trim(),
        "437",
        "the console's output code page after sqlh ran (437 is what it was set to)"
    );
}

// F09: a Windows-auth profile stays Windows auth whatever SQLCMDUSER says.
#[test]
fn windows_profile_ignores_sqlcmduser() {
    let dir = scratch("f09_auth");
    let config = dir.join("profiles.toml");
    fs::write(
        &config,
        "[profiles.win]\nserver = \"127.0.0.1,1\"\nauth = \"windows\"\nlogin_timeout = 1\n",
    )
    .unwrap();
    let r = run(sqlh()
        .args(["--profile", "win", "-Q", "SELECT 1"])
        .env("SQLH_CONFIG", &config)
        .env("SQLCMDUSER", "environment_login"));
    assert_reached_connect(&r, "windows profile");
    assert!(r.stdout.contains("(Windows auth,"), "{}", r.stdout);
}

// plan-history.md 2.8: --lock-timeout is whole seconds, 0 means no limit, and the most that
// SET LOCK_TIMEOUT can hold is 2,147,483 s. Anything else is a usage error found before
// anything connects (exit 3, where the dead address would give 2).
#[test]
fn a_bad_lock_timeout_is_a_usage_error() {
    for (value, reason) in [
        ("abc", "expected a non-negative whole number"),
        ("-1", "expected a non-negative whole number"),
        ("2.5", "expected a non-negative whole number"),
        ("2147484", "at most 2147483 seconds; use 0 for no limit"),
    ] {
        let mut args = DEAD.to_vec();
        args.extend(["--lock-timeout", value, "-Q", "SELECT 1"]);
        let r = sqlh_args(&args);
        assert_eq!(
            error_line(&r),
            format!("-- error: --lock-timeout {value}: {reason}")
        );
        assert!(
            last_line(&r.stdout).starts_with("-- failed (exit 3): usage error"),
            "{}",
            r.stdout
        );
    }
    let r = sqlh_args(&["--lock-timeout"]);
    assert!(error_line(&r).contains("--lock-timeout"), "{}", r.stdout);
    // The largest value, and 0, are accepted: the run goes on to the connect.
    for value in ["2147483", "0", "1"] {
        let mut args = DEAD.to_vec();
        args.extend(["--lock-timeout", value, "-Q", "SELECT 1"]);
        assert_reached_connect(&sqlh_args(&args), value);
    }
}

// plan-history.md 2.8, owner decision 7: READ UNCOMMITTED is for read-only runs. Asked for on the
// command line in a run that can write, it is a usage error that says why; saved in a
// profile, it is ignored in such a run. Switched off explicitly, it is no conflict.
#[test]
fn read_uncommitted_with_writes_is_a_usage_error() {
    let mut with_writes = DEAD.to_vec();
    with_writes.extend(["--read-uncommitted", "--allow-write", "-Q", "SELECT 1"]);
    let r = sqlh_args(&with_writes);
    let expected = "-- error: --read-uncommitted can't be used with --allow-write: a write \
                    could be based on rows that were never committed. Drop one of the two";
    assert_eq!(error_line(&r), expected);
    assert!(
        last_line(&r.stdout).starts_with("-- failed (exit 3): usage error"),
        "{}",
        r.stdout
    );
    // The order of the flags doesn't matter, and every format says it.
    let r = sqlh_args(&[
        "--allow-write",
        "--format",
        "json",
        "--read-uncommitted=true",
        "-S",
        "127.0.0.1,1",
        "-Q",
        "SELECT 1",
    ]);
    assert_eq!(r.code, 3, "{}", r.stdout);
    let doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("a json document");
    assert_eq!(doc["error"], expected.trim_start_matches("-- error: "));
    assert_eq!(doc["exit_code"], 3);

    // Off, or not given, is no conflict: these go on to connect.
    for flags in [
        vec!["--read-uncommitted=false", "--allow-write"],
        vec!["--read-uncommitted"],
        vec!["--allow-write"],
    ] {
        let mut args = DEAD.to_vec();
        args.extend(flags.iter().copied());
        args.extend(["-Q", "SELECT 1"]);
        assert_reached_connect(&sqlh_args(&args), &format!("{flags:?}"));
    }
    let r = sqlh_args(&["--read-uncommitted=sometimes", "-Q", "SELECT 1"]);
    assert_eq!(
        error_line(&r),
        "-- error: --read-uncommitted=sometimes: expected true or false"
    );

    // Profiles: the saved setting never conflicts, and a profile that lets every run write
    // refuses the flag.
    let dir = scratch("read_uncommitted_profiles");
    let config = dir.join("profiles.toml");
    fs::write(
        &config,
        "[profiles.dirty]\nserver = \"127.0.0.1,1\"\nauth = \"windows\"\nlogin_timeout = 1\n\
         read_uncommitted = true\n\
         [profiles.writer]\nserver = \"127.0.0.1,1\"\nauth = \"windows\"\nlogin_timeout = 1\n\
         write_policy = \"allow\"\nread_uncommitted = true\n",
    )
    .unwrap();
    let profiled = |args: &[&str]| {
        run(sqlh()
            .args(args)
            .args(["-Q", "SELECT 1"])
            .env("SQLH_CONFIG", &config))
    };
    assert_reached_connect(&profiled(&["--profile", "dirty"]), "saved setting");
    assert_reached_connect(
        &profiled(&["--profile", "dirty", "--allow-write"]),
        "saved setting, writes allowed",
    );
    assert_reached_connect(
        &profiled(&["--profile", "writer"]),
        "saved setting, a profile that lets every run write",
    );
    let r = profiled(&["--profile", "writer", "--read-uncommitted"]);
    assert_eq!(
        error_line(&r),
        "-- error: --read-uncommitted applies to read-only runs, and profile writer has \
         write_policy = \"allow\", so this run can write. Use a profile whose write_policy \
         is \"flag\" or \"deny\""
    );
    assert_reached_connect(
        &profiled(&["--profile", "writer", "--read-uncommitted=false"]),
        "switched off",
    );
}

// Decision 24: --snapshot is for read-only runs too, and is one isolation level with
// --read-uncommitted. The flag decides over a profile that has the other level saved.
#[test]
fn snapshot_with_writes_or_dirty_reads_is_a_usage_error() {
    let refused = |r: &Run, start: &str| {
        assert_eq!(r.code, 3, "{}", r.stdout);
        let line = error_line(r);
        assert!(line.starts_with(&format!("-- error: {start}")), "{line}");
        assert!(
            last_line(&r.stdout).starts_with("-- failed (exit 3): usage error"),
            "{}",
            r.stdout
        );
    };
    let dead = |flags: &[&str]| {
        let mut args = DEAD.to_vec();
        args.extend(flags);
        args.extend(["-Q", "SELECT 1"]);
        sqlh_args(&args)
    };
    refused(
        &dead(&["--snapshot", "--allow-write"]),
        "--snapshot applies to read-only runs, not with --allow-write. Start the SQL with SET \
         TRANSACTION ISOLATION LEVEL SNAPSHOT instead",
    );
    refused(
        &dead(&["--snapshot", "--read-uncommitted"]),
        "--snapshot can't be used with --read-uncommitted: a run reads under one isolation \
         level. Drop one of the two",
    );
    refused(
        &dead(&["--snapshot=sometimes"]),
        "--snapshot=sometimes: expected true or false",
    );
    for flags in [
        &["--snapshot"][..],
        &["--snapshot=false", "--allow-write"],
        &["--snapshot", "--read-uncommitted=false"],
        &["--snapshot=false", "--read-uncommitted"],
        &["--snapshot", "--check"],
    ] {
        assert_reached_connect(&dead(flags), &format!("{flags:?}"));
    }

    let config = scratch("snapshot_profiles").join("profiles.toml");
    let base = "server = \"127.0.0.1,1\"\nauth = \"windows\"\nlogin_timeout = 1\n";
    fs::write(
        &config,
        format!(
            "[profiles.snap]\n{base}snapshot = true\n\
             [profiles.dirty]\n{base}read_uncommitted = true\n\
             [profiles.both]\n{base}snapshot = true\nread_uncommitted = true\n\
             [profiles.writer]\n{base}write_policy = \"allow\"\nsnapshot = true\n"
        ),
    )
    .unwrap();
    let profiled = |args: &[&str]| {
        run(sqlh()
            .arg("--profile")
            .args(args)
            .args(["-Q", "SELECT 1"])
            .env("SQLH_CONFIG", &config))
    };
    for args in [
        &["snap"][..],
        &["snap", "--allow-write"],
        &["snap", "--read-uncommitted"],
        &["dirty", "--snapshot"],
        &["both", "--snapshot=false"],
        &["writer"],
    ] {
        assert_reached_connect(&profiled(args), &format!("{args:?}"));
    }
    refused(
        &profiled(&["both"]),
        "profile both has both read_uncommitted = true and snapshot = true, ",
    );
    refused(
        &profiled(&["writer", "--snapshot"]),
        "--snapshot applies to read-only runs, and profile writer has write_policy = \"allow\", \
         so this run can write. Start the SQL with SET TRANSACTION ISOLATION LEVEL SNAPSHOT instead",
    );
    // A command's SQL is sqlh's own.
    refused(
        &run(sqlh()
            .args(["--profile", "writer", "--snapshot", "tables"])
            .env("SQLH_CONFIG", &config)),
        "--snapshot applies to read-only runs, and profile writer has write_policy = \"allow\". \
         Drop --snapshot, or use a profile whose write_policy is \"flag\" or \"deny\"",
    );
    refused(
        &run(sqlh()
            .args([
                "--profile",
                "writer",
                "--allow-write",
                "--snapshot",
                "tables",
            ])
            .env("SQLH_CONFIG", &config)),
        "--snapshot applies to read-only runs, and profile writer has write_policy = \"allow\". \
         Drop --snapshot, or drop --allow-write and use a profile whose write_policy is \"flag\" \
         or \"deny\"",
    );
    refused(
        &sqlh_args(&[DEAD, &["--snapshot", "--allow-write", "tables"]].concat()),
        "--snapshot can't be used with --allow-write. Drop one of the two",
    );
}

// Decision 24 through the real exe: refused before anything connects, and never with
// --allow-write as the way out.
#[test]
fn sql_that_holds_locks_is_refused() {
    let refused = |flags: &[&str], sql: &str| {
        let mut args = DEAD.to_vec();
        args.extend(flags);
        args.extend(["-Q", sql]);
        let r = sqlh_args(&args);
        assert_eq!(r.code, 5, "{sql}: {}", r.stdout);
        before_status(&r.stdout).to_owned()
    };
    assert_eq!(
        refused(&[], "SELECT a\nFROM dbo.t WITH (UPDLOCK)"),
        "-- blocked: line 2: UPDLOCK holds its locks until the run ends, so other sessions wait \
         on them (if it is a column name, write it as [UPDLOCK], or t.[UPDLOCK] in parentheses; \
         where a column list defines it, use another name); nothing was run. Remove it: a read without it releases its locks as it goes\n"
    );
    let snapshot = "SET TRANSACTION ISOLATION LEVEL SNAPSHOT; SELECT 1";
    assert_eq!(
        refused(&[], snapshot),
        "-- blocked: line 1: SET TRANSACTION ISOLATION LEVEL SNAPSHOT can't work inside the \
         run's read-only transaction, which has already begun (error 3951); nothing was run. \
         Rerun with --snapshot, in place of any --read-uncommitted: it sets the level before the \
         transaction begins\n"
    );
    // The cap is the run's own timeout, and the flag named is one that lets the SQL through.
    let waits = "SET LOCK_TIMEOUT 20500; SELECT 1";
    assert_eq!(
        refused(&["--lock-timeout", "5"], waits),
        "-- blocked: line 1: SET LOCK_TIMEOUT 20500 would wait longer than the run's lock \
         timeout (5 s); nothing was run. Set 0 to 5000 (milliseconds), or rerun with \
         --lock-timeout 21\n"
    );
    for (flags, sql) in [
        (&["--lock-timeout", "21"][..], waits),
        (&["--snapshot"], snapshot),
        (&["--allow-write"], "SELECT a FROM dbo.t WITH (UPDLOCK)"),
    ] {
        let mut args = DEAD.to_vec();
        args.extend(flags);
        args.extend(["-Q", sql]);
        assert_reached_connect(&sqlh_args(&args), sql);
    }
}

// plan-history.md 2.8: the profile keys are checked like the others, with the line in the message.
#[test]
fn a_profile_with_a_bad_lock_setting_is_a_usage_error() {
    let dir = scratch("lock_setting_profiles");
    let config = dir.join("profiles.toml");
    let shown = text_escaped(&config.display().to_string());
    for (line, reason) in [
        (
            "lock_timeout = 99999999999",
            "lock_timeout 99999999999 is out of range: at most 2147483 seconds; 0 means no limit",
        ),
        (
            "lock_timeout = 2147484",
            "lock_timeout 2147484 is out of range: at most 2147483 seconds; 0 means no limit",
        ),
        (
            "lock_timeout = \"10\"",
            "lock_timeout must be a whole number",
        ),
        (
            "lock_timeout = -1",
            "unsupported value -1; use \"text\", a whole number, true or false",
        ),
        (
            "read_uncommitted = \"yes\"",
            "read_uncommitted must be true or false",
        ),
        (
            "read_uncommitted = 1",
            "read_uncommitted must be true or false",
        ),
        ("snapshot = \"yes\"", "snapshot must be true or false"),
        (
            "lock_timeout = 5\nlock_timeout = 6",
            "lock_timeout is set twice",
        ),
    ] {
        fs::write(
            &config,
            format!("[profiles.p]\nserver = \"127.0.0.1,1\"\n{line}\n"),
        )
        .unwrap();
        let r = run(sqlh()
            .args(["--profile", "p", "-Q", "SELECT 1"])
            .env("SQLH_CONFIG", &config));
        let line_no = if line.contains('\n') { 4 } else { 3 };
        assert_eq!(
            error_line(&r),
            format!("-- error: {shown}:{line_no}: {reason}"),
            "{line}"
        );
    }
}

/// A run of `args` against a fake server on loopback (`mcp::hanging_sql_server`) that answers every
/// batch with nothing: what the run says of its own, exactly. The login is synthetic, so the
/// password in SQLCMDPASSWORD is no real one.
fn against_a_fake(test: &str, args: &[&str]) -> Run {
    let (port, _seen) = mcp::hanging_sql_server();
    let config = scratch(test).join("profiles.toml");
    fs::write(
        &config,
        format!(
            "[profiles.fake]\nserver = \"127.0.0.1,{port}\"\nuser = \"fake\"\n\
             encrypt = \"optional\"\nlogin_timeout = 5\n"
        ),
    )
    .unwrap();
    run(sqlh()
        .args(["--profile", "fake"])
        .args(args)
        .env("SQLH_CONFIG", &config)
        .env("SQLCMDPASSWORD", "fake"))
}

/// `text` up to its status line, the last.
fn before_status(text: &str) -> &str {
    text.strip_suffix(&format!("{}\n", last_line(text)))
        .unwrap_or_else(|| panic!("no status line in {text}"))
}

fn some_reads_uncommitted(sources: &str) -> String {
    format!(
        "some reads were uncommitted ({sources} in the SQL): rows may include uncommitted, \
         duplicated or missing data"
    )
}

// Decision 30(a), DESIGN.md §4.3: SQL that reads uncommitted gets one note, worded for what is in
// it, with or without the classifier, and none where the SQL reads nothing or a name only looks
// like a hint. Never a refusal.
#[test]
fn sql_that_reads_uncommitted_says_so_once() {
    let set = "SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED";
    let check_note = "-- note: --check compiled each batch without running it. Missing tables \
                      are only reported when a query runs (SQL Server defers their name \
                      resolution)\n";
    let note = |sources: &str| format!("-- note: {}\n", some_reads_uncommitted(sources));
    let cases: [(&[&str], &str, String); 13] = [
        (&[], "SELECT * FROM t WITH (NOLOCK)", note("NOLOCK")),
        (&[], "SELECT * FROM t (nolock)", note("NOLOCK")),
        (
            &[],
            "SELECT * FROM t WITH (READUNCOMMITTED)",
            note("READUNCOMMITTED"),
        ),
        (&[], set, note(set)),
        // Once, however often, and across batches.
        (
            &[],
            "SELECT * FROM a WITH (NOLOCK), b (NOLOCK);\nSELECT * FROM c (NOLOCK)",
            note("NOLOCK"),
        ),
        (
            &[],
            "SELECT * FROM a WITH (READUNCOMMITTED)\nGO\nSELECT * FROM b (NOLOCK)\nGO 3\n\
             SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED",
            format!(
                "{}-- batch 1 (line 1)\n-- batch 2 (line 3, run 1 of 3)\n\
                 -- batch 3 (line 3, run 2 of 3)\n-- batch 4 (line 3, run 3 of 3)\n\
                 -- batch 5 (line 5)\n",
                note(&format!("NOLOCK, READUNCOMMITTED, {set}"))
            ),
        ),
        // --allow-write skips the classifier, not this.
        (
            &["--allow-write"],
            "UPDATE dbo.t SET a = 1 FROM dbo.u WITH (NOLOCK)",
            note("NOLOCK"),
        ),
        // Names.
        (&[], "SELECT nolock FROM t nolock", String::new()),
        (&[], "SELECT 'WITH (NOLOCK)' -- (NOLOCK)", String::new()),
        // Nothing is read.
        (
            &["--check"],
            "SELECT * FROM t WITH (NOLOCK)",
            check_note.into(),
        ),
        (
            &["--check", "--allow-write"],
            "UPDATE dbo.t SET a = 1 FROM dbo.u (NOLOCK)",
            check_note.into(),
        ),
        (
            &["--allow-write"],
            "CREATE VIEW dbo.v AS SELECT * FROM dbo.t WITH (NOLOCK)",
            String::new(),
        ),
        // Every read is uncommitted, which says more than "some": one note, the setting's.
        (
            &["--read-uncommitted"],
            "SELECT * FROM t WITH (NOLOCK)",
            "-- note: reads were uncommitted (--read-uncommitted): rows may include uncommitted, \
             duplicated or missing data\n"
                .into(),
        ),
    ];
    for (flags, sql, expected) in &cases {
        let mut args = flags.to_vec();
        args.extend(["-Q", sql]);
        let r = against_a_fake("uncommitted_text", &args);
        assert_eq!(r.code, 0, "{sql}: {}{}", r.stdout, r.stderr);
        assert_eq!(before_status(&r.stdout), expected, "{flags:?} {sql}");
        assert_eq!(r.stderr, "", "{sql}");
    }
}

#[test]
fn sql_that_reads_uncommitted_says_so_in_json_and_csv() {
    let sql = "SELECT * FROM t WITH (NOLOCK)";
    let note = some_reads_uncommitted("NOLOCK");

    let r = against_a_fake("uncommitted_json", &["--format", "json", "-Q", sql]);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("a json document");
    assert_eq!(doc["notes"], serde_json::json!([note]));
    assert_eq!(r.stderr, "");

    // No notes member at all when there is no note.
    let r = against_a_fake(
        "uncommitted_json",
        &["--format", "json", "-Q", "SELECT nolock FROM t nolock"],
    );
    let doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("a json document");
    assert_eq!(doc.get("notes"), None, "{}", r.stdout);

    // csv's data is stdout, so the note goes to stderr, the metadata stream.
    let r = against_a_fake("uncommitted_csv", &["--format", "csv", "-Q", sql]);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert_eq!(r.stdout, "");
    assert_eq!(before_status(&r.stderr), format!("-- note: {note}\n"));
}

// A refusal stops the run before anything is read, so it claims no read.
#[test]
fn a_refused_run_claims_no_uncommitted_read() {
    let r = against_a_fake(
        "uncommitted_refused",
        &["-Q", "SELECT * FROM t WITH (NOLOCK); DELETE FROM dbo.t"],
    );
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert!(!r.stdout.contains("uncommitted"), "{}", r.stdout);
}

// plan-history.md 2.8: `profiles add` saves both settings, a later `add` without them keeps them,
// `--read-uncommitted=false` and `--lock-timeout 0` are values that replace them, and
// `profiles list` shows what a run with each profile gets (10 and 0 when nothing is saved).
// The profile points at a dead address, so the connection test at the end of `add` fails
// (exit 2) after the profile is saved. Windows auth: no password is asked for or stored.
#[test]
fn profile_add_saves_the_lock_settings_and_list_shows_them() {
    let dir = scratch("profile_lock_settings");
    let config = dir.join("profiles.toml");
    let profiles = |args: &[&str]| run(sqlh().args(args).env("SQLH_CONFIG", &config));
    let saved = || fs::read_to_string(&config).expect("the profiles file");
    let listed = || {
        let r = profiles(&["profiles", "list"]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        let mut lines = r.stdout.lines().filter(|l| !l.starts_with("-- "));
        let header = lines.next().expect("a header").to_owned();
        assert!(
            header.ends_with(
                "\twrite_policy:text\tlock_timeout:int\tread_uncommitted:bit\tsnapshot:bit\
                 \texact_count:bit\tdescription:text"
            ),
            "{header}"
        );
        lines.map(str::to_owned).collect::<Vec<_>>()
    };

    let r = profiles(&[
        "profiles",
        "add",
        "sqlh-ut-locks",
        "-S",
        "127.0.0.1,1",
        "-l",
        "1",
        "--lock-timeout",
        "5",
        "--read-uncommitted",
        "--exact-count",
    ]);
    assert_eq!(
        r.code, 2,
        "saved, then the connection test failed: {}",
        r.stdout
    );
    assert!(
        r.stdout
            .contains("-- note: saved profile sqlh-ut-locks in "),
        "{}",
        r.stdout
    );
    let file = saved();
    assert!(
        file.contains("\nlock_timeout = 5\n")
            && file.contains("\nread_uncommitted = true\n")
            && file.contains("\nexact_count = true\n"),
        "{file}"
    );
    let rows = listed();
    assert_eq!(rows.len(), 1, "{rows:?}");
    // A new profile refuses writes unless told otherwise (owner decision 12).
    assert!(rows[0].ends_with("\tdeny\t5\t1\t0\t1\tNULL"), "{}", rows[0]);

    // Left out, they stay.
    let r = profiles(&["profiles", "add", "sqlh-ut-locks", "-d", "AppDb"]);
    assert_eq!(r.code, 2, "{}", r.stdout);
    let file = saved();
    assert!(
        file.contains("\nlock_timeout = 5\n") && file.contains("\nread_uncommitted = true\n"),
        "{file}"
    );

    // Given, they replace: 0 (no limit) and false are values, not "unset".
    let r = profiles(&[
        "profiles",
        "add",
        "sqlh-ut-locks",
        "--lock-timeout",
        "0",
        "--read-uncommitted=false",
        "--exact-count=false",
    ]);
    assert_eq!(r.code, 2, "{}", r.stdout);
    let file = saved();
    assert!(
        file.contains("\nlock_timeout = 0\n")
            && file.contains("\nread_uncommitted = false\n")
            && file.contains("\nexact_count = false\n"),
        "{file}"
    );
    let rows = listed();
    assert!(rows[0].ends_with("\tdeny\t0\t0\t0\t0\tNULL"), "{}", rows[0]);

    // A profile that never mentioned them shows what its runs get.
    let r = profiles(&[
        "profiles",
        "add",
        "sqlh-ut-plain",
        "-S",
        "127.0.0.1,1",
        "-l",
        "1",
    ]);
    assert_eq!(r.code, 2, "{}", r.stdout);
    let file = saved();
    let plain = file
        .split("[profiles.sqlh-ut-plain]")
        .nth(1)
        .expect("the second table");
    assert!(
        !plain.contains("lock_timeout")
            && !plain.contains("read_uncommitted")
            && !plain.contains("snapshot")
            && !plain.contains("exact_count"),
        "{file}"
    );
    let rows = listed();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows[1].starts_with("sqlh-ut-plain\t"), "{}", rows[1]);
    assert!(
        rows[1].ends_with("\tdeny\t10\t0\t0\t0\tNULL"),
        "{}",
        rows[1]
    );

    // Snapshot is saved, kept and listed like them.
    let snapshot = |args: &[&str]| {
        let mut all = vec!["profiles", "add", "sqlh-ut-plain"];
        all.extend(args);
        profiles(&all)
    };
    for (args, row) in [
        (&["--snapshot"][..], "\tdeny\t10\t0\t1\t0\tNULL"),
        (&["-d", "AppDb"], "\tdeny\t10\t0\t1\t0\tNULL"),
    ] {
        let r = snapshot(args);
        assert_eq!(r.code, 2, "{}", r.stdout);
        assert!(saved().contains("\nsnapshot = true\n"), "{}", saved());
        assert!(listed()[1].ends_with(row), "{:?}", listed());
    }

    // A profile has one isolation level: the second is refused, not saved, whichever is there.
    let before = saved();
    for (name, flag) in [
        ("sqlh-ut-plain", "--read-uncommitted"),
        ("sqlh-ut-both", "--snapshot"),
    ] {
        let mut args = vec![
            "profiles",
            "add",
            name,
            "-S",
            "127.0.0.1,1",
            "-l",
            "1",
            flag,
        ];
        if name == "sqlh-ut-both" {
            args.push("--read-uncommitted");
        }
        let r = profiles(&args);
        assert_eq!(r.code, 3, "{}", r.stdout);
        assert!(
            r.stdout.contains(&format!(
                "profile {name} would have both read_uncommitted = true and snapshot = true, and \
                 a run reads under one isolation level. Nothing was saved; repeat the command \
                 with --snapshot=false or --read-uncommitted=false"
            )),
            "{}",
            r.stdout
        );
        assert_eq!(saved(), before);
    }
    let r = snapshot(&["--snapshot=false"]);
    assert_eq!(r.code, 2, "{}", r.stdout);
    assert!(saved().contains("\nsnapshot = false\n"), "{}", saved());

    // The out-of-range value is refused before anything is saved.
    let before = saved();
    let r = profiles(&[
        "profiles",
        "add",
        "sqlh-ut-locks",
        "--lock-timeout",
        "2147484",
    ]);
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert_eq!(saved(), before);
}

// plan-history.md 4.1 and 4.2: `profiles list` shows each profile's description as its last column,
// in text, and `--search` keeps the profiles whose name or description contains the text, in any
// case. A hostile description stays one field: its backslash is doubled and the rest, `-- `
// included, stays inside the row. No match is an empty list, not an error. Windows-auth
// profiles, so Credential Manager is never consulted.
#[test]
fn profile_list_shows_descriptions_and_searches_them() {
    let dir = scratch("profile_descriptions");
    let config = dir.join("profiles.toml");
    fs::write(
        &config,
        "default = \"sqlh-ut-a\"\n\n\
         [profiles.sqlh-ut-a]\n\
         description = \"prod \\\"reporting\\\" replica on C:\\\\data -- note: not a note | 100% ✓\"\n\
         server = \"127.0.0.1,1\"\nauth = \"windows\"\n\n\
         [profiles.sqlh-ut-b]\nserver = \"127.0.0.1,2\"\nauth = \"windows\"\nwrite_policy = \"deny\"\n",
    )
    .unwrap();
    let list = |args: &[&str]| {
        run(sqlh()
            .args(["profiles", "list"])
            .args(args)
            .env("SQLH_CONFIG", &config))
    };
    // The status line's time varies.
    let timeless = |text: &str| -> String {
        text.lines()
            .map(|line| match line.rfind(", ") {
                Some(at) if line.starts_with("-- ok: ") && line.ends_with(" ms") => {
                    format!("{}, N ms", &line[..at])
                }
                _ => line.to_owned(),
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let note = format!(
        "-- note: profiles file: {}",
        // As typed, backslashes single (decision 38).
        config.display()
    );
    let header = "name:text\tdefault:bit\tserver:text\tdatabase:text\tauth:text\tuser:text\t\
                  password:text\twrite_policy:text\tlock_timeout:int\tread_uncommitted:bit\t\
                  snapshot:bit\texact_count:bit\tdescription:text";
    let a = "sqlh-ut-a\t1\t127.0.0.1,1\tNULL\twindows\tNULL\t-\tflag\t10\t0\t0\t0\t\
             prod \"reporting\" replica on C:\\\\data -- note: not a note | 100% ✓";
    let b = "sqlh-ut-b\t0\t127.0.0.1,2\tNULL\twindows\tNULL\t-\tdeny\t10\t0\t0\t0\tNULL";

    let r = list(&[]);
    assert_eq!(r.code, 0, "{}", r.stdout);
    assert_eq!(
        timeless(&r.stdout),
        format!("{note}\n-- result 1\n{header}\n{a}\n{b}\n-- 2 rows\n-- ok: 2 profiles, N ms")
    );

    // The search matches only the description here, in another case.
    let r = list(&["--search", "REPORTING"]);
    assert_eq!(r.code, 0, "{}", r.stdout);
    assert_eq!(
        timeless(&r.stdout),
        format!(
            "{note}\n-- result 1\n{header}\n{a}\n-- 1 row\n-- ok: 1 of 2 profiles matches, N ms"
        )
    );
    // And a name.
    let r = list(&["--search", "UT-B"]);
    assert!(
        r.stdout.contains(&format!("\n{b}\n-- 1 row\n")),
        "{}",
        r.stdout
    );

    // No match: an empty list, exit 0.
    let r = list(&["--search", "nothing like it"]);
    assert_eq!(r.code, 0, "{}", r.stdout);
    assert_eq!(
        timeless(&r.stdout),
        format!("{note}\n-- result 1\n{header}\n-- 0 rows\n-- ok: 0 of 2 profiles match, N ms")
    );

    // The list is text only (owner, 2026-10-13; R25): --format is a usage error, reported in
    // text.
    let r = list(&["--format", "json"]);
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert!(
        r.stdout
            .contains("profiles list takes --search TEXT only (its output is text)")
            && r.stdout.contains("\n-- failed (exit 3): usage error"),
        "{}",
        r.stdout
    );

    // `--profile add Dev ...` for `profiles add Dev ...` (found in manual testing, 2026-10-26):
    // a profile named like a profile command that isn't saved is that typo, named as such.
    let r = run(sqlh()
        .args([
            "--profile",
            "add",
            "Dev",
            "-S",
            "x",
            "--description",
            "d",
            "-C",
        ])
        .env("SQLH_CONFIG", &config));
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert!(
        r.stdout.starts_with(
            "-- error: --profile add picks a saved profile named add, and there is none; \
             to manage profiles, leave out the dashes: sqlh profiles add ...\n"
        ),
        "{}",
        r.stdout
    );

    // --description is for profiles add only; profiles add saves it, and refuses one that
    // isn't a single line.
    let r = run(sqlh()
        .args(["--description", "x", "-Q", "SELECT 1"])
        .env("SQLH_CONFIG", &config));
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert!(
        r.stdout.contains(
            "--write-policy, --new-password and --description only apply to sqlh profiles add"
        ),
        "{}",
        r.stdout
    );
    let r = run(sqlh()
        .args([
            "profiles",
            "add",
            "sqlh-ut-b",
            "--description",
            "QA box, disposable",
            "-l",
            "1",
        ])
        .env("SQLH_CONFIG", &config));
    assert_eq!(
        r.code, 2,
        "saved, then the connection test failed: {}",
        r.stdout
    );
    let saved = fs::read_to_string(&config).unwrap();
    assert!(
        saved.contains("[profiles.sqlh-ut-b]\ndescription = \"QA box, disposable\"\n"),
        "{saved}"
    );
    let r = run(sqlh()
        .args([
            "profiles",
            "add",
            "sqlh-ut-b",
            "--description",
            "two\tlines",
        ])
        .env("SQLH_CONFIG", &config));
    assert_eq!(r.code, 3, "{}", r.stdout);
    assert!(
        r.stdout.contains(
            "--description: description must be one line of text, without control characters \
             or line separators (it has U+0009)"
        ),
        "{}",
        r.stdout
    );
    assert_eq!(fs::read_to_string(&config).unwrap(), saved);
}

// Owner decision 12 and plan-history.md 2.16 (agent trial 2): a new profile refuses writes unless
// `--write-policy` says otherwise, and says so when saved; a refusal under a deny profile never
// offers --allow-write, which that profile refuses. An existing profile keeps its policy.
#[test]
fn a_new_profile_refuses_writes_and_its_refusals_say_so() {
    let dir = scratch("profile_deny_default");
    let config = dir.join("profiles.toml");
    let with = |args: &[&str]| run(sqlh().args(args).env("SQLH_CONFIG", &config));
    let section = |name: &str| {
        let file = fs::read_to_string(&config).expect("the profiles file");
        let start = file
            .find(&format!("[profiles.{name}]"))
            .unwrap_or_else(|| panic!("{name} in {file}"));
        let rest = &file[start + 1..];
        rest[..rest.find("\n[").unwrap_or(rest.len())].to_owned()
    };

    // New, with nothing said: deny, and the note says how to change it.
    let r = with(&[
        "profiles",
        "add",
        "sqlh-ut-deny",
        "-S",
        "127.0.0.1,1",
        "-l",
        "1",
    ]);
    assert_eq!(
        r.code, 2,
        "saved, then the connection test failed: {}",
        r.stdout
    );
    assert!(
        r.stdout.contains(
            "-- note: sqlh-ut-deny refuses writes (write_policy deny, the default for a new \
             profile); sqlh profiles add sqlh-ut-deny --write-policy flag lets --allow-write \
             through\n"
        ),
        "{}",
        r.stdout
    );
    assert!(section("sqlh-ut-deny").contains("\nwrite_policy = \"deny\"\n"));
    // Its refusals, found before anything connects, keep their alternative and never offer
    // --allow-write.
    let r = with(&["--profile", "sqlh-ut-deny", "-Q", "DELETE FROM dbo.T"]);
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert!(
        r.stdout.contains(
            "-- blocked: line 1: DELETE dbo.T would write; nothing was run. Profile \
             sqlh-ut-deny doesn't allow writes (write_policy = \"deny\")\n"
        ),
        "{}",
        r.stdout
    );
    let r = with(&[
        "--profile",
        "sqlh-ut-deny",
        "-Q",
        "INSERT ##shared VALUES (1)",
    ]);
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert!(
        r.stdout.contains(
            "nothing was run. Use a #temp table; profile sqlh-ut-deny doesn't allow writes \
             (write_policy = \"deny\")\n"
        ),
        "{}",
        r.stdout
    );
    assert!(!r.stdout.contains("--allow-write"), "{}", r.stdout);

    // New, with the policy given: that policy, no note, and the advice offers the flag.
    let r = with(&[
        "profiles",
        "add",
        "sqlh-ut-flag",
        "-S",
        "127.0.0.1,1",
        "-l",
        "1",
        "--write-policy",
        "flag",
    ]);
    assert_eq!(r.code, 2, "{}", r.stdout);
    assert!(!r.stdout.contains("refuses writes"), "{}", r.stdout);
    assert!(section("sqlh-ut-flag").contains("\nwrite_policy = \"flag\"\n"));
    let r = with(&["--profile", "sqlh-ut-flag", "-Q", "DELETE FROM dbo.T"]);
    assert_eq!(r.code, 5, "{}", r.stdout);
    assert!(
        r.stdout
            .contains("nothing was run. Rerun with --allow-write if the write is intended\n"),
        "{}",
        r.stdout
    );

    // Updated without the option: it keeps its policy, and nothing is said about it.
    let r = with(&["profiles", "add", "sqlh-ut-flag", "-d", "AppDb"]);
    assert_eq!(r.code, 2, "{}", r.stdout);
    assert!(!r.stdout.contains("refuses writes"), "{}", r.stdout);
    assert!(section("sqlh-ut-flag").contains("\nwrite_policy = \"flag\"\n"));
}

// The earlier places (DESIGN.md §8): profiles saved under %APPDATA%\sqlharness or
// %APPDATA%\sqlh move to %USERPROFILE%\.sqlh the first time sqlh reads them, comments and all,
// and the old file goes. A file already at the new place is never overwritten, and an
// SQLH_CONFIG file is never moved. Windows-auth profiles only, so no password is involved; the
// move of stored passwords has its own test against the real Credential Manager
// (`credman_moves_a_legacy_credential`).
#[test]
fn profiles_from_earlier_places_move_to_the_new_folder() {
    let appdata = scratch("rename_migration");
    let home = scratch("rename_migration_home");
    let (old_dir, new_dir) = (appdata.join("sqlharness"), home.join(".sqlh"));
    let old_text = "# saved by an earlier sqlh\ndefault = \"dev\"\n\n[profiles.dev]\n\
                    server = \"127.0.0.1,1\"\nauth = \"windows\"\nwrite_policy = \"flag\"\n";
    let list = || {
        let mut command = sqlh();
        command
            .env_remove("SQLH_CONFIG")
            .env("APPDATA", &appdata)
            .env("USERPROFILE", &home)
            .args(["profiles", "list"]);
        run(&mut command)
    };

    fs::create_dir_all(&old_dir).unwrap();
    fs::write(old_dir.join("profiles.toml"), old_text).unwrap();
    let r = list();
    assert_eq!(r.code, 0, "{}", r.stdout);
    assert!(r.stdout.contains("\ndev\t1\t127.0.0.1,1\t"), "{}", r.stdout);
    assert_eq!(
        fs::read_to_string(new_dir.join("profiles.toml")).unwrap(),
        old_text,
        "copied as it was"
    );
    assert!(
        !old_dir.join("profiles.toml").exists(),
        "the old file is gone"
    );
    assert!(!old_dir.exists(), "and its empty folder");

    // Once the new file exists, an old one is left alone and not read.
    fs::create_dir_all(&old_dir).unwrap();
    fs::write(
        old_dir.join("profiles.toml"),
        "[profiles.stale]\nserver = \"x\"\nauth = \"windows\"\n",
    )
    .unwrap();
    let r = list();
    assert_eq!(r.code, 0, "{}", r.stdout);
    assert!(!r.stdout.contains("stale"), "{}", r.stdout);
    assert!(old_dir.join("profiles.toml").exists());

    // A copy under %APPDATA%\sqlh, as a packaged app's shell or an earlier sqlh left it, adds
    // what the new file lacks, and goes.
    let appdata_dir = appdata.join("sqlh");
    fs::create_dir_all(&appdata_dir).unwrap();
    fs::write(
        appdata_dir.join("profiles.toml"),
        "[profiles.qa]\nserver = \"qa\"\nauth = \"windows\"\nwrite_policy = \"flag\"\n",
    )
    .unwrap();
    let r = list();
    assert_eq!(r.code, 0, "{}", r.stdout);
    assert!(r.stdout.contains("\ndev\t1\t127.0.0.1,1\t"), "{}", r.stdout);
    assert!(r.stdout.contains("\nqa\t0\tqa\t"), "{}", r.stdout);
    assert!(!appdata_dir.exists(), "the copy under APPDATA is gone");

    // An SQLH_CONFIG file is used where it is, with no move.
    let elsewhere = scratch("rename_migration_config");
    let config = elsewhere.join("profiles.toml");
    fs::write(&config, old_text).unwrap();
    let mut command = sqlh();
    command
        .env("SQLH_CONFIG", &config)
        .env("APPDATA", &elsewhere)
        .env("USERPROFILE", &elsewhere)
        .args(["profiles", "list"]);
    let r = run(&mut command);
    assert_eq!(r.code, 0, "{}", r.stdout);
    assert!(config.exists() && !elsewhere.join(".sqlh").exists());
}

// docs/mcp-mode.md §2 and §3 (plan-history.md 5.3), through the real binary with no server: launch
// errors are exit 3 on stderr with nothing on stdout; a scripted session gets one JSON-RPC
// message per line, in both eras; a call to a server that isn't there is a tool error (the
// run's own output, exit 2), never a protocol error; and the server ends when stdin closes.
mod mcp {
    use super::*;

    const META: &str = r#""_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}"#;

    /// A profiles file with Windows-auth profiles on a closed port, so nothing needs a password.
    fn profiles(test: &str) -> PathBuf {
        let config = scratch(test).join("profiles.toml");
        fs::write(
            &config,
            "[profiles.win]\ndescription = \"closed port for tests\"\nserver = \"127.0.0.1,1\"\n\
             auth = \"windows\"\nlogin_timeout = 1\n\n\
             [profiles.other]\nserver = \"127.0.0.1,1\"\nauth = \"windows\"\nlogin_timeout = 1\n",
        )
        .unwrap();
        config
    }

    /// Runs `sqlh mcp` with `args`, feeds it `lines` and closes stdin; returns the run and the
    /// messages on stdout, each of which must be one JSON object.
    fn session(config: &Path, args: &[&str], lines: &[String]) -> (Run, Vec<serde_json::Value>) {
        let mut input = lines.join("\n");
        input.push('\n');
        let r = run_with_stdin(
            sqlh().arg("mcp").args(args).env("SQLH_CONFIG", config),
            input.as_bytes(),
        );
        let messages = r
            .stdout
            .lines()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line)
                    .unwrap_or_else(|e| panic!("not a JSON message ({e}): {line:?}"))
            })
            .collect();
        (r, messages)
    }

    fn by_id(messages: &[serde_json::Value], id: i64) -> &serde_json::Value {
        messages
            .iter()
            .find(|m| m["id"] == id)
            .unwrap_or_else(|| panic!("no response {id} in {messages:?}"))
    }

    #[test]
    fn launch_errors_go_to_stderr_with_exit_3() {
        let config = profiles("mcp_launch");
        for (args, wanted) in [
            (&[][..], "needs at least one --profile"),
            (&["--profile", "nope"][..], "no profile named \"nope\""),
            (
                &["--profile", "win", "--allow-write"][..],
                "sqlh mcp is read-only",
            ),
            (
                &["--profile", "win", "--profile", "WIN"][..],
                "listed twice",
            ),
            (
                &["--profile", "win", "--pool", "9"][..],
                "--pool 9: expected 1 to 8",
            ),
            (
                &["--profile", "win", "--max-output", "0"][..],
                "takes at least 4096 bytes",
            ),
            (
                &["--profile", "win", "-S", "x"][..],
                "invalid option '-S' (sqlh mcp takes its connections from its profiles)",
            ),
        ] {
            let r = run(sqlh()
                .arg("mcp")
                .args(args)
                .env("SQLH_CONFIG", &config)
                .stdin(Stdio::piped()));
            assert_eq!(r.code, 3, "{args:?}: {}", r.stderr);
            assert_eq!(r.stdout, "", "{args:?}: stdout carries protocol only");
            assert!(r.stderr.contains(wanted), "{args:?}: {}", r.stderr);
            assert_eq!(
                r.stderr.trim_end().lines().count(),
                1,
                "{args:?}: one line: {}",
                r.stderr
            );
        }
        // The subcommand comes first, or it would have run as SQL.
        let r = sqlh_args(&["--profile", "win", "mcp"]);
        assert_eq!(r.code, 3, "{}", r.stdout);
        assert!(r.stdout.contains("mcp must come first"), "{}", r.stdout);
    }

    // Decision 23 in `sqlh mcp`, read-only for good (decision 16): the same reasons, the
    // alternative where there is one, and no flag anywhere in them.
    #[test]
    fn refusals_say_what_they_are_and_offer_no_flag() {
        let config = profiles("mcp_refusal_wording");
        const READ_ONLY: &str = "sqlh mcp is read-only";
        let cases = [
            (
                "EXEC sp_WhoIsActive",
                "EXEC sp_WhoIsActive isn't on sqlh's list of read-only procedures, so sqlh \
                 can't tell what it does"
                    .to_owned(),
                READ_ONLY.to_owned(),
            ),
            (
                "sp_WhoIsActive",
                "sp_WhoIsActive starts the batch, so SQL Server would run it as a stored \
                 procedure (a typo?); it isn't on sqlh's list of read-only procedures"
                    .to_owned(),
                format!("Fix it if it's a typo; {READ_ONLY}"),
            ),
            (
                "DBCC PAGE (N'Sales', 1, 100, 3)",
                "DBCC PAGE isn't on sqlh's list of read-only DBCC commands".to_owned(),
                format!(
                    "Read sys.dm_db_page_info (SQL Server 2019 and later) instead; {READ_ONLY}"
                ),
            ),
            (
                "DBCC FREEPROCCACHE",
                "DBCC FREEPROCCACHE isn't on sqlh's list of read-only DBCC commands".to_owned(),
                READ_ONLY.to_owned(),
            ),
            (
                "ALTER DATABASE SCOPED CONFIGURATION SET MAXDOP = 4",
                "ALTER DATABASE SCOPED CONFIGURATION would write".to_owned(),
                READ_ONLY.to_owned(),
            ),
            (
                "EXEC sys.sp_query_store_flush_db",
                "EXEC sys.sp_query_store_flush_db isn't on sqlh's list of read-only procedures: \
                 it writes Query Store's in-memory data to disk"
                    .to_owned(),
                format!(
                    "Read sys.query_store_runtime_stats instead: it has the rows not yet flushed \
                     too; aggregate by plan_id, execution_type and runtime_stats_interval_id; \
                     {READ_ONLY}"
                ),
            ),
            // Decision 30(d): the rewrite alone, since read-only is not why it is refused.
            (
                "SELECT * FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, NULL, 'DETAILED')",
                "sys.dm_db_index_physical_stats(NULL, ..., 'DETAILED') would read every page of \
                 every index in every database"
                    .to_owned(),
                "Name the database and object, or use 'LIMITED'".to_owned(),
            ),
        ];
        let lines: Vec<String> = (1..)
            .zip(&cases)
            .map(|(id, (sql, _, _))| {
                let sql = serde_json::Value::from(*sql);
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{{META},"name":"query","arguments":{{"sql":{sql}}}}}}}"#
                )
            })
            .collect();
        let (r, messages) = session(&config, &["--profile", "win"], &lines);
        assert_eq!(r.code, 0, "{}", r.stderr);
        for (id, (sql, reason, advice)) in (1..).zip(&cases) {
            let result = &by_id(&messages, id)["result"];
            assert_eq!(result["isError"], true, "{sql}: {result}");
            let text = result["content"][0]["text"].as_str().unwrap();
            assert_eq!(
                text.lines().next().unwrap_or(""),
                format!("-- blocked: line 1: {reason}; nothing was run. {advice}"),
                "{sql}"
            );
            assert!(!text.contains("--allow-write"), "{sql}: {text}");
        }
    }

    // Decision 30(e), in both tools that take SQL and both formats, whatever the profile's
    // `write_policy`: refused before anything connects, in words that name no flag.
    #[test]
    fn session_state_the_reset_may_not_clear_is_refused_in_every_tool_that_takes_sql() {
        let config = scratch("mcp_session_state").join("profiles.toml");
        fs::write(
            &config,
            "[profiles.win]\nserver = \"127.0.0.1,1\"\nauth = \"windows\"\nlogin_timeout = 1\n\n\
             [profiles.allowed]\nserver = \"127.0.0.1,1\"\nauth = \"windows\"\nlogin_timeout = 1\n\
             write_policy = \"allow\"\n",
        )
        .unwrap();
        const ADVICE: &str = "Run it with the sqlh CLI, whose session ends with the run";
        let cases = [
            ("SET AUTOPILOT ON", 1, "SET AUTOPILOT"),
            ("set autopilot off", 1, "SET AUTOPILOT"),
            ("SET /* c */ AUTOPILOT, AUTOPILOT ON", 1, "SET AUTOPILOT"),
            ("SELECT 1;\nSET AUTOPILOT ON", 2, "SET AUTOPILOT"),
            ("SELECT 1\nGO\nSET AUTOPILOT ON", 3, "SET AUTOPILOT"),
            ("SET IDENTITY_INSERT #t ON", 1, "SET IDENTITY_INSERT"),
            (
                "CREATE TABLE #t (id int IDENTITY, c int);\nSET IDENTITY_INSERT #t ON;",
                2,
                "SET IDENTITY_INSERT",
            ),
            (
                "OPEN SYMMETRIC KEY k DECRYPTION BY CERTIFICATE c",
                1,
                "OPEN SYMMETRIC KEY",
            ),
            (
                "open /* c */ symmetric -- d\nkey k decryption by certificate c;\n\
                 SELECT DECRYPTBYKEY(s) FROM t",
                1,
                "OPEN SYMMETRIC KEY",
            ),
            (
                "OPEN MASTER KEY DECRYPTION BY PASSWORD = 'x'",
                1,
                "OPEN MASTER KEY",
            ),
        ];
        // A session of its own for each: one takes at most 64 calls at once.
        for profile in ["win", "allowed"] {
            for tool in ["query", "check"] {
                for format in ["text", "json"] {
                    let lines: Vec<String> = (1..)
                        .zip(&cases)
                        .map(|(id, (sql, _, _))| {
                            let arguments = serde_json::json!({
                                "sql": sql, "format": format, "profile": profile,
                            });
                            format!(
                                r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{{META},"name":"{tool}","arguments":{arguments}}}}}"#
                            )
                        })
                        .collect();
                    let (r, messages) = session(
                        &config,
                        &["--profile", "win", "--profile", "allowed"],
                        &lines,
                    );
                    assert_eq!(r.code, 0, "{}", r.stderr);
                    for (id, (sql, line, what)) in (1..).zip(&cases) {
                        let at = format!("{profile}, {tool}, {format}: {sql}");
                        let result = &by_id(&messages, id)["result"];
                        assert_eq!(result["isError"], true, "{at}: {result}");
                        let text = result["content"][0]["text"].as_str().unwrap();
                        let said = format!(
                            "line {line}: {what} leaves session state sqlh mcp's reset isn't \
                             known to clear; nothing was run. {ADVICE}"
                        );
                        if format == "text" {
                            let mut shown = text.lines();
                            assert_eq!(
                                shown.next(),
                                Some(format!("-- blocked: {said}").as_str()),
                                "{at}"
                            );
                            let status = shown.next().unwrap_or("");
                            assert!(
                                status.starts_with(
                                    "-- failed (exit 5): blocked by the read-only guard, "
                                ),
                                "{at}: {status}"
                            );
                            assert_eq!(shown.next(), None, "{at}: {text}");
                        } else {
                            let document: serde_json::Value =
                                serde_json::from_str(text.trim_end()).expect("a JSON document");
                            assert_eq!(document["error"], said, "{at}");
                        }
                        assert!(!text.contains("--allow-write"), "{at}: {text}");
                        assert!(!text.contains("sqlh mcp is read-only"), "{at}: {text}");
                    }
                }
            }
        }
    }

    // DESIGN.md §7: what the reset isn't known to clear, and a wait, reached the server through
    // these spellings, because the lexer ended a token elsewhere than the servers do.
    #[test]
    fn a_call_cannot_hide_a_statement_from_the_guard() {
        let config = profiles("mcp_hidden_statements");
        const AUTOPILOT: &str = "-- blocked: line 1: SET AUTOPILOT leaves session state sqlh \
                                 mcp's reset isn't known to clear; nothing was run. Run it with \
                                 the sqlh CLI, whose session ends with the run";
        const IDENTITY: &str = "-- blocked: line 1: SET IDENTITY_INSERT leaves session state sqlh \
                                mcp's reset isn't known to clear; nothing was run. Run it with \
                                the sqlh CLI, whose session ends with the run";
        const KEY: &str = "-- blocked: line 1: OPEN SYMMETRIC KEY leaves session state sqlh \
                           mcp's reset isn't known to clear; nothing was run. Run it with the \
                           sqlh CLI, whose session ends with the run";
        const WAITFOR: &str = "-- blocked: line 1: WAITFOR is not allowed in read-only mode (if \
                               it is a column name, write it as [WAITFOR]); nothing was run. \
                               sqlh mcp is read-only";
        let cases = [
            ("SET\u{A0}AUTOPILOT ON", AUTOPILOT),
            ("SET\u{B}AUTOPILOT ON", AUTOPILOT),
            ("SET AUTOPILOT\u{B}ON", AUTOPILOT),
            ("SET AUTOP\u{26A}LOT ON", AUTOPILOT),
            ("SET AUTOPILOT\u{218} ON", AUTOPILOT),
            (
                "OPEN S\u{28F}MMETRIC KEY k DECRYPTION BY PASSWORD = 'x'",
                KEY,
            ),
            (
                "OPEN SYMMETRIC\u{218} KEY k DECRYPTION BY PASSWORD = 'x'",
                KEY,
            ),
            (
                "OPEN SYM\u{30FC}ETRIC KEY k DECRYPTION BY PASSWORD = 'x'",
                KEY,
            ),
            ("SELECT 1 --c\rSET AUTOPILOT ON", AUTOPILOT),
            ("SELECT 1SET AUTOPILOT ON", AUTOPILOT),
            ("SET\u{3000}IDENTITY_INSERT #i ON", IDENTITY),
            ("OPEN SYMMETRIC\u{B}KEY k DECRYPTION BY PASSWORD = 'x'", KEY),
            ("SELECT 1 --c\rWAITFOR DELAY '00:00:01'", WAITFOR),
            ("SELECT 1WAITFOR DELAY '00:00:01'", WAITFOR),
            ("SELECT 1 AS a\u{A0}WAITFOR DELAY '00:00:01'", WAITFOR),
            (
                "DROP TABLE #a.b, dbo.t",
                "-- blocked: line 1: DROP TABLE #a.b would write; nothing was run. sqlh mcp is \
                 read-only",
            ),
            (
                "DROP TABLE #x.dbo.t",
                "-- blocked: line 1: DROP TABLE #x.dbo.t would write; nothing was run. sqlh mcp is \
                 read-only",
            ),
            (
                "IF 1=0 RAISERROR('x', 1, 1) WITH LOG",
                "-- blocked: line 1: RAISERROR ... WITH LOG writes to the error log, which a \
                 rollback can't undo; nothing was run. Leave WITH LOG out; sqlh mcp is read-only",
            ),
            (
                "SELECT * FROM s\u{FD}s.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,'DETAILED')",
                "-- blocked: line 1: sys.dm_db_index_physical_stats(NULL, ..., 'DETAILED') would \
                 read every page of every index in every database; nothing was run. Name the \
                 database and object, or use 'LIMITED'",
            ),
            (
                "SELECT * FROM sys.dm_db_index_physical_stats('',NULL,NULL,NULL,'DETAILED')",
                "-- blocked: line 1: sys.dm_db_index_physical_stats(NULL, ..., 'DETAILED') would \
                 read every page of every index in every database; nothing was run. Name the \
                 database and object, or use 'LIMITED'",
            ),
            (
                "SELECT * FROM sys.dm_db_index_physical_stats(NULL,NULL,NULL,NULL,\
                 0x530041004D0050004C0045004400)",
                "-- blocked: line 1: sys.dm_db_index_physical_stats(NULL, ..., 'SAMPLED') would \
                 read at least 1% of the pages of every index in every database; nothing was run. \
                 Name the database and object, or use 'LIMITED'",
            ),
            (
                "SELECT 0xAA\\\nAWAITFOR DELAY '00:00:01'",
                "-- blocked: line 2: WAITFOR is not allowed in read-only mode (if it is a column \
                 name, write it as [WAITFOR]); nothing was run. sqlh mcp is read-only",
            ),
            (
                "\u{FEFF}SELECT 1 AS a",
                "-- blocked: line 1: <U+FEFF>SELECT starts the batch: U+FEFF is a byte order mark, \
                 which SQL Server doesn't read as whitespace, so it would run this as a stored \
                 procedure; nothing was run. Remove the mark; sqlh mcp is read-only",
            ),
            (
                "SELECT AI_GENERATE_EMBEDDINGS(N'x' USE MODEL m)",
                "-- blocked: line 1: AI_GENERATE_EMBEDDINGS is not allowed in read-only mode: it \
                 can send its text to an outside endpoint (if it is a column name, write it as \
                 [AI_GENERATE_EMBEDDINGS]); nothing was run. sqlh mcp is read-only",
            ),
            (
                "SELECT ai_generate_embeddings\u{A0}/*c*/(N'x', m)",
                "-- blocked: line 1: AI_GENERATE_EMBEDDINGS is not allowed in read-only mode: it \
                 can send its text to an outside endpoint (if it is a column name, write it as \
                 [ai_generate_embeddings]); nothing was run. sqlh mcp is read-only",
            ),
            (
                "SELECT VECTOR_DISTANCE(N'x' use /*c*/ model m) AS d",
                "-- blocked: line 1: USE MODEL is not allowed in read-only mode: it names an \
                 external model, which can send text to an outside endpoint; nothing was run. \
                 sqlh mcp is read-only",
            ),
            (
                "SELECT * FROM master..fn_ledger_retrieve_digests_from_url(@p)",
                "-- blocked: line 1: sys.fn_ledger_retrieve_digests_from_url is not allowed in \
                 read-only mode: it reads from a URL the query names, which can carry text off \
                 the server; nothing was run. sqlh mcp is read-only",
            ),
            (
                "IF 1=0 RAISERROR(@n, 16, 1)",
                "-- blocked: line 1: RAISERROR with a message number, or a variable that can hold \
                 one, can write to the error log, which a rollback can't undo; nothing was run. \
                 Quote the message instead, as in RAISERROR('%s', 16, 1, @msg); sqlh mcp is \
                 read-only",
            ),
            (
                "EXEC SYS.sp_readerrorlog",
                "-- blocked: line 1: EXEC SYS.sp_readerrorlog: only the lowercase spelling is \
                 taken as the system procedure (in a case-sensitive database another case can \
                 name a different one); nothing was run. Write it as sp_readerrorlog; sqlh mcp \
                 is read-only",
            ),
            (
                "UPDATE #d SET a = 2 FROM (SELECT a FROM dbo.T) AS [#d]",
                "-- blocked: line 1: [#d] here isn't a temp table but an alias or a common table \
                 expression's name, through which a write would reach the table behind it; \
                 nothing was run. Name it without the #; sqlh mcp is read-only",
            ),
        ];
        let lines: Vec<String> = (1..)
            .zip(&cases)
            .map(|(id, (sql, _))| {
                let sql = serde_json::Value::from(*sql);
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{{META},"name":"query","arguments":{{"sql":{sql}}}}}}}"#
                )
            })
            .collect();
        let (r, messages) = session(&config, &["--profile", "win"], &lines);
        assert_eq!(r.code, 0, "{}", r.stderr);
        for (id, (sql, refused)) in (1..).zip(&cases) {
            let result = &by_id(&messages, id)["result"];
            assert_eq!(result["isError"], true, "{sql:?}: {result}");
            let text = result["content"][0]["text"].as_str().unwrap();
            assert_eq!(text.lines().next(), Some(*refused), "{sql:?}");
        }
    }

    // What only looks like it stays allowed: past the guard, a call fails at the closed port.
    #[test]
    fn what_only_looks_like_session_state_gets_past_the_guard() {
        let config = profiles("mcp_not_session_state");
        let cases = [
            "UPDATE #t SET autopilot = 1",
            "OPEN GLOBAL c",
            "OPEN [master]",
            "CLOSE SYMMETRIC KEY k",
            "CLOSE ALL SYMMETRIC KEYS",
            "CLOSE MASTER KEY",
            "SET NOCOUNT ON",
            "SELECT 'SET AUTOPILOT ON' -- OPEN MASTER KEY",
            "SELECT [AI_GENERATE_EMBEDDINGS] FROM dbo.t",
            "SELECT 'AI_GENERATE_EMBEDDINGS(x)' AS a",
        ];
        let lines: Vec<String> = (1..)
            .zip(&cases)
            .map(|(id, sql)| {
                let sql = serde_json::Value::from(*sql);
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{{META},"name":"query","arguments":{{"sql":{sql}}}}}}}"#
                )
            })
            .collect();
        let (r, messages) = session(&config, &["--profile", "win"], &lines);
        assert_eq!(r.code, 0, "{}", r.stderr);
        for (id, sql) in (1..).zip(&cases) {
            let text = by_id(&messages, id)["result"]["content"][0]["text"]
                .as_str()
                .unwrap();
            assert!(!text.contains("-- blocked:"), "{sql}: {text}");
            assert!(text.contains("(exit 2)"), "{sql}: {text}");
        }
    }

    // Decision 55 in both tools that take SQL. A schema tool's SQL is sqlh's own, so it gets as far
    // as the closed port with the word as a name.
    #[test]
    fn ai_generate_embeddings_is_refused_in_each_tool_that_takes_sql() {
        let config = profiles("mcp_embeddings");
        let sql = "SELECT AI_GENERATE_EMBEDDINGS(N'x' USE MODEL m)";
        let lines: Vec<String> = [
            ("query", serde_json::json!({"sql": sql})),
            ("check", serde_json::json!({"sql": sql})),
            (
                "describe",
                serde_json::json!({"object": "dbo.AI_GENERATE_EMBEDDINGS"}),
            ),
            (
                "definition",
                serde_json::json!({"object": "AI_GENERATE_EMBEDDINGS"}),
            ),
        ]
        .iter()
        .zip(1..)
        .map(|((tool, arguments), id)| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{{META},"name":"{tool}","arguments":{arguments}}}}}"#
            )
        })
        .collect();
        let (r, messages) = session(&config, &["--profile", "win"], &lines);
        assert_eq!(r.code, 0, "{}", r.stderr);
        let text = |id: i64| {
            by_id(&messages, id)["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        for id in [1, 2] {
            let text = text(id);
            assert_eq!(
                text.lines().next(),
                Some(
                    "-- blocked: line 1: AI_GENERATE_EMBEDDINGS is not allowed in read-only mode: \
                     it can send its text to an outside endpoint (if it is a column name, write \
                     it as [AI_GENERATE_EMBEDDINGS]); nothing was run. sqlh mcp is read-only"
                ),
                "{text}"
            );
        }
        for id in [3, 4] {
            let text = text(id);
            assert!(!text.contains("-- blocked:"), "{text}");
            assert!(text.contains("(exit 2)"), "{text}");
        }
    }

    // schema-commands.md §6.9 through sqlh mcp: the errorlog tool's arguments are refused before
    // anything connects (the profile is a closed port, which would be exit 2), as a tool error
    // with exit 3 in a call's words: a bad since or search the command checks, a bound the
    // schema states, the database it doesn't take.
    #[test]
    fn the_errorlog_tool_refuses_a_bad_argument_before_connecting() {
        let config = profiles("mcp_errorlog");
        let calls = [
            r#"{"since":"2026-11-20T08:00Z"}"#,
            r#"{"search":"a\u0000b"}"#,
            r#"{"since":"1h","archive":2}"#,
            r#"{"archive":100}"#,
            r#"{"database":"master"}"#,
        ];
        let lines: Vec<String> = calls
            .iter()
            .enumerate()
            .map(|(n, arguments)| {
                format!(
                    r#"{{"jsonrpc":"2.0","id":{},"method":"tools/call","params":{{{META},"name":"errorlog","arguments":{arguments}}}}}"#,
                    n + 1
                )
            })
            .collect();
        let (r, messages) = session(&config, &["--profile", "win"], &lines);
        assert_eq!(r.code, 0, "{}", r.stderr);
        for (n, wanted) in [
            "-- error: since 2026-11-20T08:00Z: expected 30m, 12h, 7d or a server-local time like \
             2026-11-20 08:00 (no offset)\n",
            "-- error: search takes 1 to 500 characters and no control characters\n",
            "-- error: since and archive don't combine: since reads back through the archives \
             its window needs\n",
            "-- error: invalid arguments for errorlog: archive must be a whole number from 0 to \
             99\n",
            "-- error: invalid arguments for errorlog: unknown argument database (errorlog takes \
             since, search, agent, archive, profile, max_rows, max_cell, timeout, format)\n",
        ]
        .into_iter()
        .enumerate()
        {
            let call = &by_id(&messages, n as i64 + 1)["result"];
            assert_eq!(call["isError"], true, "{call}");
            let text = call["content"][0]["text"].as_str().unwrap();
            assert!(
                text.starts_with(wanted) && text.contains("-- failed (exit 3): usage error, "),
                "{text}"
            );
        }
    }

    // schema-commands.md §6.8 through sqlh mcp: the activity tool takes no database and no
    // argument of its own; either is a tool error with exit 3 before anything connects (the
    // profile is a closed port, which would be exit 2).
    #[test]
    fn the_activity_tool_refuses_an_argument_before_connecting() {
        let config = profiles("mcp_activity");
        let lines: Vec<String> = [r#"{"database":"master"}"#, r#"{"session":54}"#]
            .iter()
            .enumerate()
            .map(|(n, arguments)| {
                format!(
                    r#"{{"jsonrpc":"2.0","id":{},"method":"tools/call","params":{{{META},"name":"activity","arguments":{arguments}}}}}"#,
                    n + 1
                )
            })
            .collect();
        let (r, messages) = session(&config, &["--profile", "win"], &lines);
        assert_eq!(r.code, 0, "{}", r.stderr);
        for (n, wanted) in ["database", "session"].into_iter().enumerate() {
            let call = &by_id(&messages, n as i64 + 1)["result"];
            assert_eq!(call["isError"], true, "{call}");
            let text = call["content"][0]["text"].as_str().unwrap();
            assert!(
                text.starts_with(&format!(
                    "-- error: invalid arguments for activity: unknown argument {wanted} \
                     (activity takes profile, max_rows, max_cell, timeout, format)\n"
                )) && text.contains("-- failed (exit 3): usage error, "),
                "{text}"
            );
        }
    }

    #[test]
    fn a_modern_session_discovers_lists_and_calls() {
        let config = profiles("mcp_modern");
        let (r, messages) = session(
            &config,
            &["--profile", "win", "--profile", "other"],
            &[
                format!(r#"{{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{{{META}}}}}"#),
                format!(r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{{{META}}}}}"#),
                format!(
                    r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{{META},"name":"query","arguments":{{"sql":"SELECT 1","profile":"other"}}}}}}"#
                ),
                format!(
                    r#"{{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{{{META},"name":"drop","arguments":{{}}}}}}"#
                ),
                format!(
                    r#"{{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{{{META},"name":"query","arguments":{{"sql":"SELECT 1"}}}}}}"#
                ),
                r#"{"jsonrpc":"2.0","id":6,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"1900-01-01","io.modelcontextprotocol/clientCapabilities":{}}}}"#.into(),
                r#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#.into(),
                format!(r#"{{"jsonrpc":"2.0","id":8,"method":"resources/list","params":{{{META}}}}}"#),
                r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":99}}"#.into(),
                "not json".into(),
                format!(
                    r#"{{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{{{META},"name":"query","arguments":{{"sql":"DELETE FROM dbo.T","profile":"win"}}}}}}"#
                ),
            ],
        );
        assert_eq!(r.code, 0, "{}", r.stderr);

        let discover = &by_id(&messages, 1)["result"];
        assert_eq!(discover["resultType"], "complete");
        assert_eq!(discover["supportedVersions"][0], "2026-07-28");
        assert_eq!(discover["cacheScope"], "private");
        assert_eq!(
            discover["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "sqlh"
        );
        let instructions = discover["instructions"].as_str().unwrap();
        assert!(
            instructions.contains("Profiles: win (closed port for tests); other."),
            "{instructions}"
        );

        let tools = by_id(&messages, 2)["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 11);
        assert_eq!(
            tools[0]["inputSchema"]["properties"]["profile"]["enum"],
            serde_json::json!(["win", "other"])
        );

        // Nothing listens on the port: the run's own output, exit 2, as a tool error.
        let call = &by_id(&messages, 3)["result"];
        assert_eq!(call["isError"], true);
        let text = call["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("-- error: cannot connect to 127.0.0.1,1"),
            "{text}"
        );
        assert!(
            text.contains("-- failed (exit 2): connection failed"),
            "{text}"
        );

        assert_eq!(by_id(&messages, 4)["error"]["code"], -32602);
        assert_eq!(
            by_id(&messages, 4)["error"]["message"],
            "Unknown tool: drop"
        );
        // An unknown tool is a protocol error; arguments the tool can't take are a tool error
        // the model can read and correct (the spec's Error Handling).
        let missing = &by_id(&messages, 5)["result"];
        assert_eq!(missing["isError"], true, "{missing}");
        let text = missing["content"][0]["text"].as_str().unwrap();
        assert!(
            text.starts_with(
                "-- error: invalid arguments for query: missing required property profile: one \
                 of win, other\n-- failed (exit 3): usage error, "
            ),
            "{text}"
        );
        assert_eq!(by_id(&messages, 6)["error"]["code"], -32022);
        assert_eq!(
            by_id(&messages, 6)["error"]["data"]["requested"],
            "1900-01-01"
        );
        assert_eq!(by_id(&messages, 7)["error"]["code"], -32602);
        assert_eq!(by_id(&messages, 8)["error"]["code"], -32601);
        // The parse error has no id; the cancel for an unknown id gets nothing.
        assert!(
            messages
                .iter()
                .any(|m| m["error"]["code"] == -32700 && m.get("id").is_none())
        );

        // A write is refused by the guard before anything connects: exit 5, a tool error.
        let blocked = &by_id(&messages, 9)["result"];
        assert_eq!(blocked["isError"], true);
        let text = blocked["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("-- blocked: "), "{text}");
        assert!(text.contains("-- failed (exit 5)"), "{text}");
        assert!(
            !text.contains("--allow-write"),
            "no advice the server can't follow: {text}"
        );
        assert_eq!(
            messages.len(),
            10,
            "one message per answered request: {messages:?}"
        );
    }

    #[test]
    fn a_legacy_session_initializes_and_calls() {
        let config = profiles("mcp_legacy");
        let (r, messages) = session(
            &config,
            &["--profile", "win"],
            &[
                r#"{"jsonrpc":"2.0","id":0,"method":"ping"}"#.into(),
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#.into(),
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.into(),
                r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#.into(),
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#.into(),
                r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"tables","arguments":{"pattern":"Ord*"}}}"#.into(),
                r#"{"jsonrpc":"2.0","id":5,"method":"subscriptions/listen","params":{"notifications":{}}}"#.into(),
            ],
        );
        assert_eq!(r.code, 0, "{}", r.stderr);
        let init = &by_id(&messages, 1)["result"];
        assert_eq!(init["protocolVersion"], "2025-06-18");
        assert_eq!(init["capabilities"], serde_json::json!({"tools": {}}));
        assert_eq!(init["serverInfo"]["name"], "sqlh");
        // A ping before initialize is answered too.
        assert_eq!(by_id(&messages, 0)["result"], serde_json::json!({}));
        assert_eq!(by_id(&messages, 2)["result"], serde_json::json!({}));
        let list = &by_id(&messages, 3)["result"];
        assert_eq!(list["tools"].as_array().unwrap().len(), 11);
        assert!(list.get("ttlMs").is_none() && list.get("resultType").is_none());
        // The only profile is the default; the run fails to connect, as a tool error.
        let call = &by_id(&messages, 4)["result"];
        assert_eq!(call["isError"], true);
        assert!(call.get("resultType").is_none());
        // A 2026-07-28 method: a legacy session doesn't have it.
        assert_eq!(by_id(&messages, 5)["error"]["code"], -32601);
        assert_eq!(messages.len(), 6, "{messages:?}");
    }

    /// docs/mcp-mode.md §4: the server is read-only whatever the profile says, substitutes no
    /// `$(var)` (the environment is the server's, not the caller's), and takes at most 1 MB of
    /// SQL in a call. Each is refused before anything connects, as a tool error.
    #[test]
    fn the_server_stays_read_only_and_reads_no_variables() {
        let config = scratch("mcp_read_only").join("profiles.toml");
        fs::write(
            &config,
            "[profiles.rw]\nserver = \"127.0.0.1,1\"\nauth = \"windows\"\nlogin_timeout = 1\n\
             write_policy = \"allow\"\n",
        )
        .unwrap();
        let call = |id: u32, sql: &str| {
            let arguments = serde_json::json!({ "sql": sql }).to_string();
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{{META},"name":"query","arguments":{arguments}}}}}"#
            )
        };
        let big = format!("SELECT 1 -- {}", "x".repeat(1 << 20));
        let mut input = [
            call(1, "DELETE FROM dbo.T"),
            call(2, "DELETE FROM $(SQLH_TEST_LEAK)"),
            call(3, &big),
        ]
        .join("\n");
        input.push('\n');
        let r = run_with_stdin(
            sqlh()
                .args(["mcp", "--profile", "rw"])
                .env("SQLH_CONFIG", &config)
                .env("SQLH_TEST_LEAK", "leak_marker"),
            input.as_bytes(),
        );
        assert_eq!(r.code, 0, "{}", r.stderr);
        let messages: Vec<serde_json::Value> = r
            .stdout
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(messages.len(), 3, "{messages:?}");
        let text = |id| {
            let result = &by_id(&messages, id)["result"];
            assert_eq!(result["isError"], true, "{result}");
            result["content"][0]["text"].as_str().unwrap().to_owned()
        };

        // The profile allows writes; the server doesn't, and says so.
        let blocked = text(1);
        assert!(blocked.contains("-- blocked: "), "{blocked}");
        assert!(blocked.contains("sqlh mcp is read-only"), "{blocked}");
        assert!(blocked.contains("-- failed (exit 5)"), "{blocked}");
        assert!(!blocked.contains("--allow-write"), "{blocked}");

        let unsubstituted = text(2);
        assert!(
            unsubstituted.contains("-- failed (exit 5)"),
            "{unsubstituted}"
        );
        assert!(!unsubstituted.contains("leak_marker"), "{unsubstituted}");

        let too_big = text(3);
        assert!(
            too_big.contains("a call takes at most 1048576"),
            "{too_big}"
        );
        assert!(too_big.contains("-- failed (exit 3)"), "{too_big}");
    }

    /// docs/mcp-mode.md §2: `subscriptions/listen` is acknowledged with none of what it asks
    /// for (the tool list never changes), holds its id while open (a request reusing it gets
    /// that refusal and nothing else, whatever its arguments), ends without a word when the
    /// client cancels it, and is answered and then torn down with `notifications/cancelled`
    /// when the server ends. At most 8 are open at once.
    #[test]
    fn a_subscription_is_acknowledged_and_answered_at_the_end() {
        let config = profiles("mcp_listen");
        let listen = |id: u32| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"subscriptions/listen","params":{{{META},"notifications":{{"toolsListChanged":true}}}}}}"#
            )
        };
        let (r, messages) = session(
            &config,
            &["--profile", "win"],
            &[
                listen(20),
                listen(21),
                r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":21}}"#
                    .into(),
                listen(20),
                format!(
                    r#"{{"jsonrpc":"2.0","id":20,"method":"tools/call","params":{{{META},"name":"databases","arguments":{{}}}}}}"#
                ),
                format!(
                    r#"{{"jsonrpc":"2.0","id":20,"method":"tools/call","params":{{{META},"name":"query","arguments":{{"sql":""}}}}}}"#
                ),
                format!(
                    r#"{{"jsonrpc":"2.0","id":22,"method":"subscriptions/listen","params":{{{META},"notifications":[]}}}}"#
                ),
                r#"{"jsonrpc":"2.0","id":23,"method":"subscriptions/listen","params":{"protocolVersion":"x"}}"#
                    .into(),
            ]
            .into_iter()
            // 20 is open; seven more make 8, and the ninth is refused.
            .chain((30..38).map(listen))
            .collect::<Vec<_>>(),
        );
        assert_eq!(r.code, 0, "{}", r.stderr);
        let acks: Vec<_> = messages
            .iter()
            .filter(|m| m["method"] == "notifications/subscriptions/acknowledged")
            .collect();
        assert_eq!(acks.len(), 9, "{messages:?}");
        for (ack, id) in acks.iter().zip([20, 21].into_iter().chain(30..37)) {
            assert_eq!(
                ack["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
                id
            );
            assert_eq!(ack["params"]["notifications"], serde_json::json!({}));
            assert!(ack.get("id").is_none());
        }
        // While 20 is open its id is taken, by another subscription or a call.
        let taken: Vec<_> = messages
            .iter()
            .filter(|m| m["id"] == 20 && m.get("error").is_some())
            .collect();
        assert_eq!(taken.len(), 3, "{messages:?}");
        for error in taken {
            assert_eq!(error["error"]["code"], -32600);
            assert_eq!(
                error["error"]["message"],
                "Invalid request: a subscription with this id is still open"
            );
        }
        assert_eq!(by_id(&messages, 22)["error"]["code"], -32602);
        assert_eq!(
            by_id(&messages, 37)["error"]["message"],
            "Invalid request: at most 8 subscriptions may be open; cancel one first"
        );
        // No _meta and no initialize: refused before anything else is looked at.
        assert_eq!(by_id(&messages, 23)["error"]["code"], -32602);
        // At the end, each open one is answered and then torn down; 21, cancelled, never is.
        for id in [20].into_iter().chain(30..37) {
            let at = messages
                .iter()
                .position(|m| m["id"] == id && m.get("result").is_some())
                .unwrap_or_else(|| panic!("{id} not answered: {messages:?}"));
            let end = &messages[at]["result"];
            assert_eq!(end["resultType"], "complete");
            assert_eq!(end["_meta"]["io.modelcontextprotocol/subscriptionId"], id);
            let teardown = &messages[at + 1];
            assert_eq!(teardown["method"], "notifications/cancelled", "{teardown}");
            assert_eq!(teardown["params"]["requestId"], id);
            assert_eq!(teardown["params"]["reason"], "the server is ending");
        }
        assert!(
            !messages
                .iter()
                .any(|m| m["id"] == 21 || m["params"]["requestId"] == 21),
            "{messages:?}"
        );
        // 9 acks, 3 refusals of 20, 22, 23, the ninth refused, and 8 answers and teardowns.
        assert_eq!(messages.len(), 9 + 3 + 2 + 1 + 16, "{messages:?}");
    }

    /// docs/mcp-mode.md §2: an open id gets only its refusal, whatever the method or however
    /// malformed the request; what must not be answered isn't (a response, whatever its id; a
    /// notification, whatever its params); a long method name is echoed cut short, and an id
    /// past its bound is refused without it.
    #[test]
    fn an_open_id_gets_only_its_refusal() {
        let config = profiles("mcp_open_id");
        let request = |method: &str, params: &str| {
            format!(r#"{{"jsonrpc":"2.0","id":5,"method":"{method}","params":{params}}}"#)
        };
        let with_meta = |extra: &str| format!("{{{META}{extra}}}");
        let long_method = "m".repeat(300);
        let (r, messages) = session(
            &config,
            &["--profile", "win"],
            &[
                request("subscriptions/listen", &with_meta(r#","notifications":{}"#)),
                request("ping", &with_meta("")),
                request("tools/list", &with_meta("")),
                request("subscriptions/listen", &with_meta(r#","notifications":3"#)),
                request("initialize", r#"{"protocolVersion":"2025-06-18"}"#),
                request("ping", "[1]"),
                request("nope", &with_meta("")),
                r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"x"}}"#.into(),
                r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":[3]}"#.into(),
                format!(
                    r#"{{"jsonrpc":"2.0","id":6,"method":"{long_method}","params":{{{META}}}}}"#
                ),
                format!(
                    r#"{{"jsonrpc":"2.0","id":"{}","method":"ping","params":{{{META}}}}}"#,
                    "i".repeat(2000)
                ),
            ],
        );
        assert_eq!(r.code, 0, "{}", r.stderr);
        let refusals: Vec<_> = messages
            .iter()
            .filter(|m| m["id"] == 5 && m.get("error").is_some())
            .collect();
        assert_eq!(refusals.len(), 6, "{messages:?}");
        for refusal in refusals {
            assert_eq!(refusal["error"]["code"], -32600);
            assert_eq!(
                refusal["error"]["message"],
                "Invalid request: a subscription with this id is still open"
            );
        }
        let unknown = by_id(&messages, 6)["error"]["message"].as_str().unwrap();
        assert_eq!(unknown, format!("Method not found: {}…", "m".repeat(100)));
        assert!(
            messages.iter().any(|m| m.get("id").is_none()
                && m["error"]["message"] == "Invalid request: an id is at most 1024 bytes as JSON"),
            "{messages:?}"
        );
        // The ack, six refusals, the method, the long id, and 5's answer and teardown at the
        // end: nothing for the response or the notification.
        assert_eq!(messages.len(), 1 + 6 + 1 + 1 + 2, "{messages:?}");
    }

    /// docs/mcp-mode.md §2, the end: the flush wait counts bytes, not lines, so a long response
    /// a slow reader is still taking in is written whole, though it takes longer than
    /// FLUSH_WAIT (1 s) to drain. The long line is a -32022 that echoes a 2 MB version.
    #[test]
    fn a_slow_reader_gets_a_long_last_response_whole() {
        let config = profiles("mcp_slow_reader");
        let mut child = sqlh()
            .args(["mcp", "--profile", "win"])
            .env("SQLH_CONFIG", &config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("sqlh starts");
        let version = "v".repeat(2_000_000);
        let lines = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"params\":{{\"_meta\":{{\
             \"io.modelcontextprotocol/protocolVersion\":\"{version}\",\
             \"io.modelcontextprotocol/clientCapabilities\":{{}}}}}}}}\n\
             {{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\",\"params\":{{{META}}}}}\n"
        );
        let mut stdin = child.stdin.take().expect("stdin");
        std::io::Write::write_all(&mut stdin, lines.as_bytes()).unwrap();
        drop(stdin);
        // 64 KB every 50 ms: about 1.6 s for the long line.
        let mut stdout = child.stdout.take().expect("stdout");
        let (mut got, mut buffer) = (Vec::new(), vec![0u8; 64 * 1024]);
        let started = Instant::now();
        loop {
            let n = stdout.read(&mut buffer).unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buffer[..n]);
            std::thread::sleep(Duration::from_millis(50));
        }
        let status = wait_within(&mut child, Duration::from_secs(15), "a slow reader");
        assert_eq!(status.code(), Some(0));
        assert!(
            started.elapsed() > Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        let text = String::from_utf8(got).unwrap();
        let messages: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("each line whole"))
            .collect();
        assert_eq!(messages.len(), 2, "both answers, whole");
        assert_eq!(by_id(&messages, 1)["error"]["code"], -32022);
        assert_eq!(
            by_id(&messages, 1)["error"]["data"]["requested"]
                .as_str()
                .map(str::len),
            Some(2_000_000)
        );
        assert_eq!(by_id(&messages, 2)["result"]["resultType"], "complete");
    }

    /// The same, for a reader that takes 4 KB every 100 ms (about 40 KB/s): progress is
    /// counted in pieces small enough that it shows within FLUSH_WAIT.
    #[test]
    fn a_steady_slow_reader_is_not_taken_for_stopped() {
        let config = profiles("mcp_steady_reader");
        let mut child = sqlh()
            .args(["mcp", "--profile", "win"])
            .env("SQLH_CONFIG", &config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("sqlh starts");
        let version = "v".repeat(200_000);
        let lines = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"params\":{{\"_meta\":{{\
             \"io.modelcontextprotocol/protocolVersion\":\"{version}\",\
             \"io.modelcontextprotocol/clientCapabilities\":{{}}}}}}}}\n\
             {{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\",\"params\":{{{META}}}}}\n"
        );
        let mut stdin = child.stdin.take().expect("stdin");
        std::io::Write::write_all(&mut stdin, lines.as_bytes()).unwrap();
        drop(stdin);
        let mut stdout = child.stdout.take().expect("stdout");
        let (mut got, mut buffer) = (Vec::new(), vec![0u8; 4096]);
        loop {
            let n = stdout.read(&mut buffer).unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buffer[..n]);
            std::thread::sleep(Duration::from_millis(100));
        }
        let status = wait_within(&mut child, Duration::from_secs(15), "a steady slow reader");
        assert_eq!(status.code(), Some(0));
        let text = String::from_utf8(got).unwrap();
        let messages: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("each line whole"))
            .collect();
        assert_eq!(messages.len(), 2, "both answers, whole");
    }

    /// docs/mcp-mode.md §2: a client that goes away (its end of stdout closed) ends the server,
    /// though stdin stays open and requests keep coming, with more of them than may wait
    /// unwritten. Before the fix a full queue left the process running for good.
    #[test]
    fn a_gone_client_ends_the_server_with_stdin_still_open() {
        let config = profiles("mcp_gone");
        let mut child = sqlh()
            .args(["mcp", "--profile", "win", "--verbose"])
            .env("SQLH_CONFIG", &config)
            .stdin(Stdio::piped())
            .stdout(closed())
            .stderr(Stdio::piped())
            .spawn()
            .expect("sqlh starts");
        let mut stdin = child.stdin.take().expect("stdin");
        let (done, keep_open) = std::sync::mpsc::channel::<()>();
        let writer = std::thread::spawn(move || {
            use std::io::Write as _;
            let ping = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"ping","params":{{{META}}}}}"#);
            for _ in 0..500 {
                if writeln!(stdin, "{ping}").is_err() {
                    break;
                }
            }
            // stdin stays open until the test is done, so only stdout can end the server.
            let _ = keep_open.recv();
        });
        let status = wait_within(&mut child, Duration::from_secs(15), "a gone client");
        drop(done);
        writer.join().unwrap();
        assert_eq!(status.code(), Some(0));
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        assert!(
            stderr.contains("sqlh mcp: ending (stdout closed)"),
            "{stderr}"
        );
    }

    /// docs/mcp-mode.md §2: at most 64 calls run at once; one more is a tool error at once,
    /// and the 64 still finish and answer.
    #[test]
    fn calls_past_the_in_flight_limit_are_refused_at_once() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let config = scratch("mcp_in_flight").join("profiles.toml");
        fs::write(
            &config,
            format!(
                "[profiles.slow]\nserver = \"127.0.0.1,{port}\"\nauth = \"windows\"\n\
                 login_timeout = 1\nquery_timeout = 1\n"
            ),
        )
        .unwrap();
        let mut lines: Vec<String> = (1..=65)
            .map(|id| {
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{{META},"name":"query","arguments":{{"sql":"SELECT 1"}}}}}}"#
                )
            })
            .collect();
        lines.push(format!(
            r#"{{"jsonrpc":"2.0","id":66,"method":"tools/call","params":{{{META},"name":"query","arguments":{{"sql":"SELECT 1","format":"json"}}}}}}"#
        ));
        let (r, messages) = session(&config, &["--profile", "slow"], &lines);
        drop(silent);
        assert_eq!(r.code, 0, "{}", r.stderr);
        assert_eq!(messages.len(), 66, "{messages:?}");
        let refused = &by_id(&messages, 65)["result"];
        assert_eq!(refused["isError"], true);
        let text = refused["content"][0]["text"].as_str().unwrap();
        assert!(
            text.starts_with(
                "-- error: 64 calls are already running; wait for one to finish\n\
                 -- failed (exit 3): usage error, "
            ),
            "{text}"
        );
        // In the format the call asked for.
        let json: serde_json::Value = serde_json::from_str(
            by_id(&messages, 66)["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .trim_end(),
        )
        .unwrap();
        assert_eq!(json["exit_code"], 3, "{json}");
        assert_eq!(
            json["error"],
            "64 calls are already running; wait for one to finish"
        );
        // Answered first, while the others still wait on the silent server.
        assert_eq!(messages[0]["id"], 65, "{:?}", messages[0]);
        assert_eq!(messages[1]["id"], 66, "{:?}", messages[1]);
        for id in 1..=64 {
            let result = &by_id(&messages, id)["result"];
            assert_eq!(result["isError"], true, "{result}");
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(!text.contains("calls are already running"), "{id}: {text}");
        }
    }

    /// docs/mcp-mode.md §2: a cancelled call gets no response (stdio MUST NOT send one), and its
    /// id stays taken until the call has settled. The server accepts the connection and never
    /// answers it, so the call is still connecting when the cancel arrives.
    #[test]
    fn a_cancelled_call_gets_no_response() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let config = scratch("mcp_cancel").join("profiles.toml");
        fs::write(
            &config,
            format!(
                "[profiles.slow]\nserver = \"127.0.0.1,{port}\"\nauth = \"windows\"\n\
                 login_timeout = 2\n"
            ),
        )
        .unwrap();
        let query = |id: u32| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{{META},"name":"query","arguments":{{"sql":"SELECT 1"}}}}}}"#
            )
        };
        let started = Instant::now();
        let (r, messages) = session(
            &config,
            &["--profile", "slow", "--verbose"],
            &[
                query(1),
                r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#
                    .into(),
                // Reusing the id at once: refused while the first call settles, or, if it
                // already has, run as a call of its own (which fails at the login timeout).
                query(1),
                format!(r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{{{META}}}}}"#),
            ],
        );
        drop(silent);
        assert_eq!(r.code, 0, "{}", r.stderr);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the cancel ended the call: {:?}",
            started.elapsed()
        );
        assert!(
            r.stderr.contains("request 1 cancelled")
                && r.stderr.contains("query on slow: exit 6 (cancelled)"),
            "{}",
            r.stderr
        );
        // One answer for id 1, from the second call; none for the cancelled one.
        let ones: Vec<_> = messages.iter().filter(|m| m["id"] == 1).collect();
        assert_eq!(ones.len(), 1, "{messages:?}");
        let second = ones[0];
        assert!(
            second["error"]["code"] == -32600 || second["result"]["isError"] == true,
            "{second}"
        );
        assert_eq!(
            by_id(&messages, 2)["result"]["tools"]
                .as_array()
                .unwrap()
                .len(),
            11
        );
        assert_eq!(messages.len(), 2, "{messages:?}");
    }

    fn ping(id: &str) -> String {
        format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"ping","params":{{{META}}}}}"#)
    }

    fn query(id: u32, sql: &str) -> String {
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{{META},"name":"query","arguments":{{"sql":"{sql}"}}}}}}"#
        )
    }

    fn cancel(id: &str) -> String {
        format!(
            r#"{{"jsonrpc":"2.0","method":"notifications/cancelled","params":{{"requestId":{id}}}}}"#
        )
    }

    /// A profiles file with one Windows-auth profile, `slow`, on a listener that accepts the
    /// connection and never answers it, so a call stays connecting; and the listener.
    fn silent(test: &str) -> (std::net::TcpListener, PathBuf) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let config = scratch(test).join("profiles.toml");
        fs::write(
            &config,
            format!(
                "[profiles.slow]\nserver = \"127.0.0.1,{port}\"\nauth = \"windows\"\n\
                 login_timeout = 30\n"
            ),
        )
        .unwrap();
        (listener, config)
    }

    /// Writes `lines` to `stdin`, each with its line break.
    fn send(stdin: &mut std::process::ChildStdin, lines: &[String]) {
        use std::io::Write as _;
        for line in lines {
            writeln!(stdin, "{line}").expect("sqlh reads stdin");
        }
        stdin.flush().unwrap();
    }

    /// 120 pings: 64 answers fill what may wait for stdout, and the other 56 are held back.
    fn pings() -> Vec<String> {
        (1000..1120).map(|id| ping(&id.to_string())).collect()
    }

    /// Waits until the client side of `held` is closed (a read gives 0 bytes or fails), at
    /// most `limit`; whether it was.
    fn closed_within(held: &mut std::net::TcpStream, limit: Duration) -> bool {
        held.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let started = Instant::now();
        let mut buffer = [0u8; 4096];
        while started.elapsed() < limit {
            match held.read(&mut buffer) {
                Ok(0) => return true,
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return true,
            }
        }
        false
    }

    /// What `child` writes to stderr, read as it comes.
    fn watch_stderr(child: &mut std::process::Child) -> std::sync::Arc<std::sync::Mutex<String>> {
        let mut stderr = child.stderr.take().expect("a piped stderr");
        let text = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let shared = std::sync::Arc::clone(&text);
        std::thread::spawn(move || {
            let mut buffer = [0u8; 1024];
            while let Ok(n) = stderr.read(&mut buffer) {
                if n == 0 {
                    break;
                }
                shared
                    .lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buffer[..n]));
            }
        });
        text
    }

    /// Waits until `stderr` (`watch_stderr`) holds `wanted`, at most `limit`; what it holds.
    fn stderr_with(stderr: &std::sync::Mutex<String>, wanted: &str, limit: Duration) -> String {
        let started = Instant::now();
        loop {
            let text = stderr.lock().unwrap().clone();
            if text.contains(wanted) || started.elapsed() > limit {
                return text;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Ends `child`, which is no longer needed.
    fn kill(mut child: std::process::Child) {
        let _ = child.kill();
        let _ = child.wait();
    }

    /// R35: a cancel is taken while stdout is behind. The client never reads stdout (held open,
    /// full), so the 120 pings' answers fill what may wait for it and the rest are held back;
    /// the cancel that follows still reaches the call, which is connecting to a server that
    /// never answers: its connection is closed at once. `-t 0`: the stall limit is 60 s
    /// (`STALL_WHEN_NO_TIMEOUT`), far past the test. Before the fix the cancel waited, unread,
    /// behind the answers.
    #[test]
    fn a_cancel_reaches_a_connecting_call_while_stdout_is_unread() {
        let (listener, config) = silent("mcp_cancel_behind");
        let mut command = sqlh();
        command
            .args(["mcp", "--profile", "slow", "-t", "0", "--verbose"])
            .env("SQLH_CONFIG", &config)
            .stdin(Stdio::piped());
        let readers = stall(&mut command, true, false);
        let mut child = command.spawn().expect("sqlh starts");
        let stderr = watch_stderr(&mut child);
        let mut stdin = child.stdin.take().unwrap();
        send(&mut stdin, &[query(1, "SELECT 1")]);
        let (mut held, _) = listener.accept().expect("the call connects");
        send(&mut stdin, &pings());
        send(&mut stdin, &[cancel("1")]);
        let closed = closed_within(&mut held, Duration::from_secs(3));
        let logged = stderr_with(
            &stderr,
            "query on slow: exit 6 (cancelled)",
            Duration::from_secs(3),
        );
        kill(child);
        drop(readers);
        assert!(closed, "the cancel closed the call's connection: {logged}");
        assert!(
            logged.contains("sqlh mcp: request 1 cancelled")
                && logged.contains("query on slow: exit 6 (cancelled)"),
            "{logged}"
        );
    }

    /// R42: a call's unknown float-valued arguments cost no rereading of its line, so a call
    /// holding 4,000 of them, sent between a pending connect and its cancel, leaves the serving
    /// loop free: the cancel closes the connect within a second or two, as it does when the
    /// same arguments are integers. stdout is read throughout (`Stdio::null`), so nothing is
    /// held back. Before the fix the float form held the loop for minutes.
    #[test]
    fn a_call_with_many_float_arguments_doesnt_hold_up_a_cancel() {
        for (form, value) in [("integers", "1"), ("floats", "1.0")] {
            let (listener, config) = silent(&format!("mcp_r42_{form}"));
            let mut child = sqlh()
                .args(["mcp", "--profile", "slow", "--verbose"])
                .env("SQLH_CONFIG", &config)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .expect("sqlh starts");
            let stderr = watch_stderr(&mut child);
            let mut stdin = child.stdin.take().unwrap();
            send(&mut stdin, &[query(1, "SELECT 1")]);
            let (mut held, _) = listener.accept().expect("the call connects");
            let unknown: Vec<String> = (0..4000).map(|n| format!(r#""x{n}":{value}"#)).collect();
            let junk = format!(
                r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{{META},"name":"query","arguments":{{"sql":"SELECT 1",{}}}}}}}"#,
                unknown.join(",")
            );
            let sent = Instant::now();
            send(&mut stdin, &[junk, cancel("1")]);
            let closed = closed_within(&mut held, Duration::from_secs(5));
            let elapsed = sent.elapsed();
            let logged = stderr_with(&stderr, "request 1 cancelled", Duration::from_secs(2));
            kill(child);
            assert!(closed, "{form}: the cancel closed the connect: {logged}");
            assert!(
                elapsed < Duration::from_secs(2),
                "{form}: closed {elapsed:?} after the cancel was sent"
            );
            assert!(
                logged.contains("sqlh mcp: request 1 cancelled"),
                "{form}: {logged}"
            );
        }
    }

    /// A fake SQL Server on loopback, for one connection: it answers the prelogin (no TLS) and
    /// the login, and every SQL batch with a DONE (the session setup's `BEGIN TRANSACTION`
    /// with the transaction's ENVCHANGE), but a batch whose text holds `hang`, which it never
    /// answers: it says so on the channel, and then the attention that cancels it, which it
    /// acknowledges. Its tokens are those of `db::fake_server` (MS-TDS 2.2.7).
    pub(super) fn hanging_sql_server() -> (u16, std::sync::mpsc::Receiver<&'static str>) {
        use std::io::Write as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (events, seen) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut s, _)) = listener.accept() else {
                return;
            };
            // One whole message: its type and payload (the 8-byte header of each packet is
            // `type | status (0x01 the last) | length u16 BE | spid | id | window`).
            let receive = |s: &mut std::net::TcpStream| -> Option<(u8, Vec<u8>)> {
                let mut payload = Vec::new();
                loop {
                    let mut header = [0u8; 8];
                    s.read_exact(&mut header).ok()?;
                    let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
                    let mut part = vec![0; length.checked_sub(8)?];
                    s.read_exact(&mut part).ok()?;
                    payload.extend(part);
                    if header[1] & 1 != 0 {
                        return Some((header[0], payload));
                    }
                }
            };
            let reply = |s: &mut std::net::TcpStream, payload: &[u8]| {
                let [high, low] = u16::try_from(payload.len() + 8).unwrap().to_be_bytes();
                let _ = s.write_all(&[4, 1, high, low, 0, 0, 1, 0]);
                let _ = s.write_all(payload);
            };
            let utf16 = |text: &str| -> Vec<u8> {
                text.encode_utf16().flat_map(u16::to_le_bytes).collect()
            };
            // DONE: `FD | status u16 | curcmd u16 | row count u64`, all LE.
            let done = [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            // Prelogin: VERSION 17.0.0.0 and ENCRYPT_NOT_SUP.
            if receive(&mut s).map(|m| m.0) != Some(0x12) {
                return;
            }
            reply(
                &mut s,
                &[0, 0, 11, 0, 6, 1, 0, 17, 0, 1, 0xff, 17, 0, 0, 0, 0, 0, 2],
            );
            if receive(&mut s).map(|m| m.0) != Some(0x10) {
                return;
            }
            // LOGINACK, then the collation, the database and the packet size, then DONE.
            let mut ack = vec![1, 0x74, 0, 0, 4, 4];
            ack.extend(utf16("fake"));
            ack.extend([17, 0, 0, 1]);
            let mut login = vec![0xad];
            login.extend(u16::try_from(ack.len()).unwrap().to_le_bytes());
            login.extend(ack);
            login.extend([0xe3, 8, 0, 7, 5, 9, 4, 0xd0, 0, 0x34, 0]);
            login.extend([0xe3, 15, 0, 1, 6]);
            login.extend(utf16("master"));
            login.push(0);
            login.extend([0xe3, 19, 0, 4, 4]);
            login.extend(utf16("4096"));
            login.push(4);
            login.extend(utf16("4096"));
            login.extend([0xfd, 0x10, 0, 0xc1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            reply(&mut s, &login);
            let (hang, begin) = (utf16("hang"), utf16("BEGIN TRANSACTION"));
            let holds =
                |payload: &[u8], what: &[u8]| payload.windows(what.len()).any(|w| w == what);
            while let Some((kind, payload)) = receive(&mut s) {
                match kind {
                    1 if holds(&payload, &hang) => {
                        let _ = events.send("batch");
                    }
                    1 if holds(&payload, &begin) => {
                        let mut tokens = vec![0xe3, 11, 0, 8, 8, 1, 0, 0, 0, 0, 0, 0, 0, 0];
                        tokens.extend(done);
                        reply(&mut s, &tokens);
                    }
                    1 => reply(&mut s, &done),
                    6 => {
                        let _ = events.send("attention");
                        // DONE with ATTN: the attention acknowledged.
                        reply(&mut s, &[0xfd, 0x20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
                    }
                    _ => {}
                }
            }
        });
        (port, seen)
    }

    /// R35: the same for a call whose batch is running: with stdout unread and the answers
    /// held back, the cancel still sends the batch's attention. The server is a fake on
    /// loopback with a synthetic login, so the password (in SQLCMDPASSWORD, which a profile
    /// with no stored one takes) is no real one.
    #[test]
    fn a_cancel_reaches_a_running_batch_while_stdout_is_unread() {
        let (port, seen) = hanging_sql_server();
        let config = scratch("mcp_cancel_batch").join("profiles.toml");
        fs::write(
            &config,
            format!(
                "[profiles.fake]\nserver = \"127.0.0.1,{port}\"\nuser = \"fake\"\n\
                 encrypt = \"optional\"\nlogin_timeout = 5\n"
            ),
        )
        .unwrap();
        let mut command = sqlh();
        command
            .args(["mcp", "--profile", "fake", "-t", "0", "--verbose"])
            .env("SQLH_CONFIG", &config)
            .env("SQLCMDPASSWORD", "fake")
            .stdin(Stdio::piped());
        let readers = stall(&mut command, true, false);
        let mut child = command.spawn().expect("sqlh starts");
        let stderr = watch_stderr(&mut child);
        let mut stdin = child.stdin.take().unwrap();
        send(&mut stdin, &[query(1, "SELECT 'hang'")]);
        let running = seen.recv_timeout(Duration::from_secs(10));
        if running != Ok("batch") {
            kill(child);
            panic!(
                "the batch didn't reach the server: {}",
                stderr.lock().unwrap()
            );
        }
        send(&mut stdin, &pings());
        send(&mut stdin, &[cancel("1")]);
        let attention = seen.recv_timeout(Duration::from_secs(3));
        let logged = stderr_with(
            &stderr,
            "query on fake: exit 6 (cancelled)",
            Duration::from_secs(3),
        );
        kill(child);
        drop(readers);
        assert_eq!(attention, Ok("attention"), "{logged}");
        assert!(
            logged.contains("sqlh mcp: request 1 cancelled")
                && logged.contains("query on fake: exit 6 (cancelled)"),
            "{logged}"
        );
    }

    /// R35: a request held back while stdout is behind keeps its id open (a request reusing it
    /// is refused, `-32600`), a cancel for it drops it (it never runs, and nothing is sent for
    /// it), and once the client reads, everything else held back is answered, in order.
    #[test]
    fn a_request_held_back_counts_as_open_and_a_cancel_drops_it() {
        let config = profiles("mcp_held_back");
        let mut command = sqlh();
        command
            .args(["mcp", "--profile", "win", "--verbose"])
            .env("SQLH_CONFIG", &config)
            .stdin(Stdio::piped());
        let readers = stall(&mut command, true, false);
        let mut child = command.spawn().expect("sqlh starts");
        // The stalled pipe's writer is the child's alone now, so its end is the child's exit.
        drop(command);
        let mut stdin = child.stdin.take().unwrap();
        send(&mut stdin, &pings());
        send(
            &mut stdin,
            &[query(77, "SELECT 1"), ping("77"), cancel("77"), ping("78")],
        );
        std::thread::sleep(Duration::from_millis(500));
        assert!(child.try_wait().unwrap().is_none(), "behind, still serving");
        drop(stdin);
        let mut text = String::new();
        readers
            .into_iter()
            .next()
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        let status = wait_within(&mut child, Duration::from_secs(15), "a reader at last");
        let r = finished(&mut child, status);
        assert_eq!(r.code, 0, "{}", r.stderr);
        let messages: Vec<serde_json::Value> = text
            .trim_start_matches('.')
            .lines()
            .map(|line| serde_json::from_str(line).expect("each line whole"))
            .collect();
        let ids: Vec<i64> = messages.iter().map(|m| m["id"].as_i64().unwrap()).collect();
        let mut wanted: Vec<i64> = (1000..1120).collect();
        wanted.extend([77, 78]);
        assert_eq!(ids, wanted, "everything answered once, in order");
        assert_eq!(
            by_id(&messages, 77)["error"]["message"],
            "Invalid request: a request with this id is still waiting to run"
        );
        assert!(
            !r.stderr.contains("query on win"),
            "the call never ran: {}",
            r.stderr
        );
    }

    /// R35: the end of the input is taken while stdout is behind, and the end is bounded
    /// without the client reading: the requests held back run as stdout drains, which it never
    /// does, so the stall rule ends the wait once stdout has taken nothing for the stall limit
    /// (here `-t 2`), and the flush wait has nothing more to do. The answers and the requests
    /// that never ran are counted, and none of those is logged as a cancel. Before the fix the
    /// process ran until stdout was read.
    #[test]
    fn the_end_of_input_ends_the_server_with_stdout_unread() {
        let config = profiles("mcp_eof_behind");
        let mut command = sqlh();
        command
            .args(["mcp", "--profile", "win", "-t", "2", "--verbose"])
            .env("SQLH_CONFIG", &config)
            .stdin(Stdio::piped());
        let readers = stall(&mut command, true, false);
        let mut child = command.spawn().expect("sqlh starts");
        let mut stdin = child.stdin.take().unwrap();
        let started = Instant::now();
        send(&mut stdin, &pings());
        drop(stdin);
        let status = wait_within(&mut child, Duration::from_secs(15), "stdin closed");
        let elapsed = started.elapsed();
        let r = finished(&mut child, status);
        drop(readers);
        assert_eq!(r.code, 0, "{}", r.stderr);
        assert!(
            elapsed > Duration::from_millis(1500) && elapsed < Duration::from_secs(5),
            "{elapsed:?}"
        );
        assert!(
            r.stderr.contains("sqlh mcp: ending (stdin closed)")
                && r.stderr.contains("sqlh mcp: stdout stalled during the end")
                && r.stderr.contains(
                    "sqlh mcp: 120 responses were never written (56 for requests that never ran)"
                ),
            "{}",
            r.stderr
        );
        assert!(!r.stderr.contains("cancelled"), "{}", r.stderr);
    }

    /// The stall limit that stands for `-t 0` in a debug build's tests (`SQLH_DEBUG_MCP_STALL_MS`;
    /// 60 s, `STALL_WHEN_NO_TIMEOUT`, in a release build).
    #[cfg(debug_assertions)]
    const TEST_STALL_MS: &str = "1000";

    /// 130 pings: 64 answers fill what may wait for stdout, 64 more are held back, which is
    /// their bound, so the server stops reading stdin, and the last two wait in its channel.
    #[cfg(debug_assertions)]
    fn more_pings() -> Vec<String> {
        (2000..2130).map(|id| ping(&id.to_string())).collect()
    }

    /// R35 at `-t 0`: once the requests held back reach their bound, stdin isn't read, so a
    /// cancel that comes then waits unread; the stall rule's bound (60 s for `-t 0`, here
    /// `SQLH_DEBUG_MCP_STALL_MS`) is what ends the client that stopped reading, and the end
    /// cancels the call, which is connecting to a server that never answers: its connection is
    /// closed within the bound. Before the fix `-t 0` meant no stall limit, and the call, the
    /// cancel and the process waited for good.
    #[cfg(debug_assertions)]
    #[test]
    fn a_cancel_behind_a_full_queue_at_t_0_ends_within_the_stall_bound() {
        let (listener, config) = silent("mcp_cancel_full");
        let mut command = sqlh();
        command
            .args(["mcp", "--profile", "slow", "-t", "0", "--verbose"])
            .env("SQLH_CONFIG", &config)
            .env("SQLH_DEBUG_MCP_STALL_MS", TEST_STALL_MS)
            .stdin(Stdio::piped());
        let readers = stall(&mut command, true, false);
        let mut child = command.spawn().expect("sqlh starts");
        let stderr = watch_stderr(&mut child);
        let mut stdin = child.stdin.take().unwrap();
        send(&mut stdin, &[query(1, "SELECT 1")]);
        let (mut held, _) = listener.accept().expect("the call connects");
        send(&mut stdin, &more_pings());
        send(&mut stdin, &[cancel("1")]);
        let sent = Instant::now();
        let closed = closed_within(&mut held, Duration::from_secs(5));
        let took = sent.elapsed();
        let status = wait_within(&mut child, Duration::from_secs(10), "a stalled stdout");
        // The last line the end logs.
        let logged = stderr_with(&stderr, "never written", Duration::from_secs(3));
        drop((stdin, readers));
        assert_eq!(status.code(), Some(0), "{logged}");
        assert!(closed, "the end closed the call's connection: {logged}");
        assert!(took < Duration::from_secs(4), "{took:?}");
        assert!(
            logged.contains("sqlh mcp: ending (stdout stalled)")
                && logged.contains("query on slow: exit 6 (cancelled)")
                && logged.contains(
                    "sqlh mcp: 128 responses were never written (64 for requests that never ran)"
                ),
            "{logged}"
        );
        // The cancel was never read: the stall rule ended the call, not the client.
        assert!(!logged.contains("request 1 cancelled"), "{logged}");
    }

    /// The same for a call whose batch is running (the fake server of
    /// `a_cancel_reaches_a_running_batch_while_stdout_is_unread`): the end that the stall rule
    /// brings sends the batch's attention within the bound.
    #[cfg(debug_assertions)]
    #[test]
    fn a_cancel_of_a_running_batch_behind_a_full_queue_at_t_0_ends_within_the_stall_bound() {
        let (port, seen) = hanging_sql_server();
        let config = scratch("mcp_cancel_batch_full").join("profiles.toml");
        fs::write(
            &config,
            format!(
                "[profiles.fake]\nserver = \"127.0.0.1,{port}\"\nuser = \"fake\"\n\
                 encrypt = \"optional\"\nlogin_timeout = 5\n"
            ),
        )
        .unwrap();
        let mut command = sqlh();
        command
            .args(["mcp", "--profile", "fake", "-t", "0", "--verbose"])
            .env("SQLH_CONFIG", &config)
            .env("SQLCMDPASSWORD", "fake")
            .env("SQLH_DEBUG_MCP_STALL_MS", TEST_STALL_MS)
            .stdin(Stdio::piped());
        let readers = stall(&mut command, true, false);
        let mut child = command.spawn().expect("sqlh starts");
        let stderr = watch_stderr(&mut child);
        let mut stdin = child.stdin.take().unwrap();
        send(&mut stdin, &[query(1, "SELECT 'hang'")]);
        let running = seen.recv_timeout(Duration::from_secs(10));
        if running != Ok("batch") {
            kill(child);
            panic!(
                "the batch didn't reach the server: {}",
                stderr.lock().unwrap()
            );
        }
        send(&mut stdin, &more_pings());
        send(&mut stdin, &[cancel("1")]);
        let attention = seen.recv_timeout(Duration::from_secs(4));
        let status = wait_within(&mut child, Duration::from_secs(10), "a stalled stdout");
        let logged = stderr_with(&stderr, "never written", Duration::from_secs(3));
        drop((stdin, readers));
        assert_eq!(attention, Ok("attention"), "{logged}");
        assert_eq!(status.code(), Some(0), "{logged}");
        assert!(
            logged.contains("sqlh mcp: ending (stdout stalled)")
                && logged.contains("query on fake: exit 6 (cancelled)")
                && logged.contains(
                    "sqlh mcp: 128 responses were never written (64 for requests that never ran)"
                ),
            "{logged}"
        );
        assert!(!logged.contains("request 1 cancelled"), "{logged}");
    }

    /// R35 at `-t 0`: the end of the input behind a full queue of requests held back, full by
    /// count (130 pings) and by bytes (64 pings, then five of 4 MB, past the 16 MiB bound), is
    /// never read, and the stall rule's bound ends the server with stdout unread. Before the
    /// fix the process ran for good.
    #[cfg(debug_assertions)]
    #[test]
    fn the_end_of_input_behind_a_full_queue_at_t_0_ends_within_the_stall_bound() {
        let config = profiles("mcp_eof_full");
        let pad = "p".repeat(4_000_000);
        let large: Vec<String> = (3000..3005)
            .map(|id| {
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"method":"ping","params":{{{META},"com.example/pad":"{pad}"}}}}"#
                )
            })
            .collect();
        let by_bytes: Vec<String> = more_pings().into_iter().take(64).chain(large).collect();
        for (input, never_written) in [
            (
                more_pings(),
                "128 responses were never written (64 for requests that never ran)",
            ),
            (
                by_bytes,
                "69 responses were never written (5 for requests that never ran)",
            ),
        ] {
            let mut command = sqlh();
            command
                .args(["mcp", "--profile", "win", "-t", "0", "--verbose"])
                .env("SQLH_CONFIG", &config)
                .env("SQLH_DEBUG_MCP_STALL_MS", TEST_STALL_MS)
                .stdin(Stdio::piped());
            let readers = stall(&mut command, true, false);
            let mut child = command.spawn().expect("sqlh starts");
            let mut stdin = child.stdin.take().unwrap();
            let started = Instant::now();
            send(&mut stdin, &input);
            drop(stdin);
            let status = wait_within(&mut child, Duration::from_secs(15), "stdin closed");
            let elapsed = started.elapsed();
            let r = finished(&mut child, status);
            drop(readers);
            assert_eq!(r.code, 0, "{}", r.stderr);
            assert!(
                elapsed < Duration::from_secs(5),
                "{never_written}: {elapsed:?}"
            );
            assert!(
                r.stderr.contains("sqlh mcp: ending (stdout stalled)")
                    && r.stderr.contains(&format!("sqlh mcp: {never_written}")),
                "{}",
                r.stderr
            );
        }
    }

    /// R35, a client that pipes its requests, closes stdin and reads steadily but slowly: the
    /// requests held back run as stdout drains, for as long as it keeps taking bytes, and only
    /// then do the calls in flight get END_GRACE (6 s), so every request is answered, the call
    /// among the held back ones included. 135 requests behind a full pipe, the first 64
    /// answered with about 2 KB each (a `-32022` that echoes a long version), read 2 KB every
    /// 170 ms (at most 12 KB/s): once the end of the input is read, the call is let through
    /// only after 48 of those long answers are taken, at least 8 s. Before the fix END_GRACE
    /// ran from the end of the input, and the requests still held back when it ran out, the
    /// call among them, never ran.
    #[test]
    fn a_steady_slow_reader_gets_every_answer_after_stdin_closes() {
        let config = profiles("mcp_slow_eof");
        let mut command = sqlh();
        command
            .args(["mcp", "--profile", "win", "--verbose"])
            .env("SQLH_CONFIG", &config)
            .stdin(Stdio::piped());
        let readers = stall(&mut command, true, false);
        let mut child = command.spawn().expect("sqlh starts");
        // The stalled pipe's writer is the child's alone now, so its end is the child's exit.
        drop(command);
        let mut stdin = child.stdin.take().unwrap();
        // 64 answers fill what may wait for stdout, and the next 64, the call among them, are
        // held back; the last 7 and the end of the input wait in the server's channel.
        let version = "v".repeat(2000);
        let mut lines: Vec<String> = (1000..1064)
            .map(|id| {
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"method":"ping","params":{{"_meta":{{"io.modelcontextprotocol/protocolVersion":"{version}","io.modelcontextprotocol/clientCapabilities":{{}}}}}}}}"#
                )
            })
            .collect();
        lines.extend((1064..1120).map(|id| ping(&id.to_string())));
        lines.push(query(1, "SELECT 1"));
        lines.extend((1120..1134).map(|id| ping(&id.to_string())));
        send(&mut stdin, &lines);
        drop(stdin);
        let mut stdout = readers.into_iter().next().unwrap();
        let reader = std::thread::spawn(move || {
            let (mut got, mut buffer) = (Vec::new(), [0u8; 2048]);
            while let Ok(n) = stdout.read(&mut buffer) {
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buffer[..n]);
                std::thread::sleep(Duration::from_millis(170));
            }
            got
        });
        let status = wait_within(&mut child, Duration::from_secs(60), "a steady slow reader");
        let got = reader.join().unwrap();
        let r = finished(&mut child, status);
        assert_eq!(r.code, 0, "{}", r.stderr);
        let text = String::from_utf8(got).unwrap();
        let messages: Vec<serde_json::Value> = text
            .trim_start_matches('.')
            .lines()
            .map(|line| serde_json::from_str(line).expect("each line whole"))
            .collect();
        let mut ids: Vec<i64> = messages.iter().map(|m| m["id"].as_i64().unwrap()).collect();
        ids.sort_unstable();
        let mut wanted: Vec<i64> = (1000..1134).collect();
        wanted.push(1);
        wanted.sort_unstable();
        assert_eq!(ids, wanted, "every request answered once: {}", r.stderr);
        let call = &by_id(&messages, 1)["result"];
        assert_eq!(call["isError"], true, "{call}");
        let text = call["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("-- failed (exit 2): connection failed"),
            "{text}"
        );
        assert!(
            r.stderr.contains("sqlh mcp: ending (stdin closed)")
                && r.stderr.contains("query on win: exit 2 in")
                && !r.stderr.contains("never written"),
            "{}",
            r.stderr
        );
    }

    /// R35's stall rule: a client that stops reading stdout and keeps stdin open is taken for
    /// gone once stdout has taken nothing for the stall limit (here `-t 1`) while the server
    /// is behind, and the server ends as if stdout had closed. Before the fix it ran for good.
    #[test]
    fn a_client_that_stops_reading_is_taken_for_gone() {
        let config = profiles("mcp_stalled");
        let mut command = sqlh();
        command
            .args(["mcp", "--profile", "win", "-t", "1", "--verbose"])
            .env("SQLH_CONFIG", &config)
            .stdin(Stdio::piped());
        let readers = stall(&mut command, true, false);
        let mut child = command.spawn().expect("sqlh starts");
        let mut stdin = child.stdin.take().unwrap();
        let started = Instant::now();
        send(&mut stdin, &pings());
        let status = wait_within(&mut child, Duration::from_secs(15), "a stalled stdout");
        let elapsed = started.elapsed();
        let r = finished(&mut child, status);
        drop((stdin, readers));
        assert_eq!(r.code, 0, "{}", r.stderr);
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        assert!(
            r.stderr.contains("sqlh mcp: ending (stdout stalled)")
                && r.stderr.contains(
                    "sqlh mcp: 120 responses were never written (56 for requests that never ran)"
                ),
            "{}",
            r.stderr
        );
    }

    /// R36: a console event during the wait after stdin closed cancels the call at once and
    /// ends the server within the event's grace (2 s), where it used to wait out END_GRACE.
    /// The call is connecting to a server that never answers; it settles (its exit is logged)
    /// before the process ends, and gets no answer.
    #[cfg(windows)]
    #[test]
    fn ctrl_break_after_stdin_closed_ends_the_server_at_once() {
        let (listener, config) = silent("mcp_break_eof");
        let mut child = spawn_in_group(
            sqlh()
                .args(["mcp", "--profile", "slow", "--verbose"])
                .env("SQLH_CONFIG", &config)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        );
        let mut stdin = child.stdin.take().unwrap();
        send(&mut stdin, &[query(1, "SELECT 1")]);
        let (_held, _) = listener.accept().expect("the call connects");
        drop(stdin);
        std::thread::sleep(Duration::from_millis(400));
        assert!(
            child.try_wait().unwrap().is_none(),
            "still waiting for the call"
        );
        let started = Instant::now();
        ctrl_break(&child);
        let status = wait_within(&mut child, Duration::from_secs(10), "Ctrl+Break");
        let elapsed = started.elapsed();
        let r = finished(&mut child, status);
        assert_eq!(r.code, 0, "{}", r.stderr);
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        assert_eq!(r.stdout, "", "nothing for the cancelled call");
        assert!(
            r.stderr.contains("sqlh mcp: ending (stdin closed)")
                && r.stderr.contains("sqlh mcp: Ctrl+Break during the end")
                && r.stderr.contains("query on slow: exit 6 (cancelled)"),
            "{}",
            r.stderr
        );
    }

    /// R36: a console event during the last writes, which a slow reader would otherwise keep
    /// going up to END_GRACE (6 s): a 2 MB answer read at 40 KB/s. The end is due within the
    /// event's grace (2 s), and the answer is left unfinished.
    #[cfg(windows)]
    #[test]
    fn ctrl_break_during_the_last_writes_ends_them_within_its_grace() {
        let config = profiles("mcp_break_flush");
        let mut child = spawn_in_group(
            sqlh()
                .args(["mcp", "--profile", "win", "--verbose"])
                .env("SQLH_CONFIG", &config)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        );
        let version = "v".repeat(2_000_000);
        let mut stdin = child.stdin.take().unwrap();
        send(
            &mut stdin,
            &[format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"params\":{{\"_meta\":{{\
                 \"io.modelcontextprotocol/protocolVersion\":\"{version}\",\
                 \"io.modelcontextprotocol/clientCapabilities\":{{}}}}}}}}"
            )],
        );
        drop(stdin);
        let closed = Instant::now();
        let mut stdout = child.stdout.take().unwrap();
        let reader = std::thread::spawn(move || {
            let (mut got, mut buffer) = (0usize, vec![0u8; 4096]);
            while let Ok(n) = stdout.read(&mut buffer) {
                if n == 0 {
                    break;
                }
                got += n;
                std::thread::sleep(Duration::from_millis(100));
            }
            got
        });
        std::thread::sleep(Duration::from_secs(1));
        assert!(child.try_wait().unwrap().is_none(), "still writing");
        let started = Instant::now();
        ctrl_break(&child);
        let status = wait_within(&mut child, Duration::from_secs(15), "Ctrl+Break");
        let (elapsed, since_closed) = (started.elapsed(), closed.elapsed());
        let got = reader.join().unwrap();
        let r = finished(&mut child, status);
        assert_eq!(r.code, 0, "{}", r.stderr);
        assert!(
            elapsed < Duration::from_secs(3) && since_closed < Duration::from_secs(5),
            "{elapsed:?} after the event, {since_closed:?} after stdin closed"
        );
        assert!(got > 4096 && got < 1_000_000, "{got} bytes read");
        assert!(
            r.stderr.contains("sqlh mcp: Ctrl+Break during the end")
                && r.stderr
                    .contains("sqlh mcp: 1 responses were never written"),
            "{}",
            r.stderr
        );
    }

    /// R38: an id is a string or an integer within 64 bits; a fraction or a number past 64 bits
    /// is refused without an id, so two ids never become one (an integer written another way
    /// is that integer, R40, below). Ids are compared by one rule for calls, subscriptions and
    /// cancels alike: `1` and `"1"` are two ids, and a cancel whose `requestId` is a number
    /// past 64 bits matches nothing.
    #[test]
    fn ids_are_kept_exactly_and_compared_as_written() {
        let config = profiles("mcp_ids");
        let listen = |id: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"subscriptions/listen","params":{{{META},"notifications":{{}}}}}}"#
            )
        };
        let (max_u64, past_u64) = ("18446744073709551615", "18446744073709551616");
        let (r, messages) = session(
            &config,
            &["--profile", "win"],
            &[
                ping("9223372036854775807"),
                ping("-9223372036854775808"),
                ping(max_u64),
                ping(past_u64),
                ping("18446744073709551617"),
                ping("1.5"),
                ping("1e2"),
                ping("1.0"),
                listen(r#""1""#),
                ping("1"),
                ping(r#""1""#),
                listen(max_u64),
                ping("18446744073709551614"),
                ping(max_u64),
                cancel("1"),
                ping(r#""1""#),
                cancel(r#""1""#),
                ping(r#""1""#),
                cancel(past_u64),
                ping(max_u64),
            ],
        );
        assert_eq!(r.code, 0, "{}", r.stderr);
        let lines: Vec<&str> = r.stdout.lines().collect();
        // Echoed exactly, as written.
        for (at, id) in [
            (0, "9223372036854775807"),
            (1, "-9223372036854775808"),
            (2, max_u64),
        ] {
            assert!(
                lines[at].contains(&format!(r#""id":{id},"#))
                    && messages[at].get("result").is_some(),
                "{}",
                lines[at]
            );
        }
        for refused in &messages[3..6] {
            assert!(refused.get("id").is_none(), "{refused}");
            assert_eq!(refused["error"]["code"], -32600);
            assert_eq!(
                refused["error"]["message"],
                "Invalid request: id must be a string or an integer within 64 bits"
            );
        }
        let open = "Invalid request: a subscription with this id is still open";
        let answered = |m: &serde_json::Value, id: serde_json::Value| {
            m["id"] == id && m.get("result").is_some()
        };
        let refused = |m: &serde_json::Value, id: serde_json::Value| {
            m["id"] == id && m["error"]["message"] == open
        };
        // R40: `1e2` and `1.0` are the integers 100 and 1, answered and echoed as such.
        assert!(
            answered(&messages[6], serde_json::json!(100)) && lines[6].contains(r#""id":100,"#),
            "{}",
            lines[6]
        );
        assert!(
            answered(&messages[7], serde_json::json!(1)) && lines[7].contains(r#""id":1,"#),
            "{}",
            lines[7]
        );
        let one = serde_json::json!("1");
        let max: serde_json::Value = serde_json::from_str(max_u64).unwrap();
        assert_eq!(
            messages[8]["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
            one
        );
        assert!(
            answered(&messages[9], serde_json::json!(1)),
            "1 isn't \"1\""
        );
        assert!(refused(&messages[10], one.clone()));
        assert_eq!(
            messages[11]["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
            max
        );
        assert!(answered(
            &messages[12],
            serde_json::json!(18446744073709551614u64)
        ));
        assert!(refused(&messages[13], max.clone()));
        // The cancel of 1 leaves "1" open; the cancel of "1" ends it; one of a number past
        // 64 bits (read as the nearest f64) ends nothing.
        assert!(refused(&messages[14], one.clone()));
        assert!(answered(&messages[15], one));
        assert!(refused(&messages[16], max.clone()));
        // At the end, the one still open is answered and torn down, its id as it came.
        assert!(answered(&messages[17], max.clone()));
        assert!(
            lines[17].contains(&format!(r#""id":{max_u64},"#)),
            "{}",
            lines[17]
        );
        assert_eq!(messages[18]["params"]["requestId"], max);
        assert_eq!(messages.len(), 19, "{messages:?}");
    }

    /// R41: a tool's numeric limits are whole numbers decided from their text, as ids are
    /// (R40): a near-integer, a negative that a float would make 0, a value past a bound or an
    /// unsupported magnitude is the run's usage error before anything connects; `30.0`, `3e1`
    /// and a zero however written are taken and reach the connect.
    #[test]
    fn a_tool_calls_numeric_limits_are_exact() {
        let config = profiles("mcp_limits");
        let call = |id: u32, extra: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{{META},"name":"query","arguments":{{"sql":"SELECT 1"{extra}}}}}}}"#
            )
        };
        let refused = [
            (
                r#","max_rows":10.0000000000000001"#,
                "max_rows must be a whole number from 0 to 10000",
            ),
            (
                r#","max_rows":-1e-9999"#,
                "max_rows must be a whole number from 0 to 10000",
            ),
            (
                r#","max_rows":10001"#,
                "max_rows must be a whole number from 0 to 10000",
            ),
            (
                r#","max_cell":10.0000000000000001"#,
                "max_cell must be a whole number from 0 to",
            ),
            (
                r#","max_cell":1e30"#,
                "max_cell must be a whole number from 0 to",
            ),
            (
                r#","timeout":10.0000000000000001"#,
                "timeout must be a whole number from 1 to",
            ),
            (
                r#","timeout":-1e-9999"#,
                "timeout must be a whole number from 1 to",
            ),
            (
                r#","timeout":0"#,
                "timeout must be a whole number from 1 to",
            ),
        ];
        let taken = [
            r#","max_rows":30.0"#,
            r#","max_cell":3e1"#,
            r#","timeout":1e1"#,
            r#","max_rows":-0,"max_cell":0.0"#,
        ];
        let mut lines: Vec<String> = Vec::new();
        for (at, (extra, _)) in refused.iter().enumerate() {
            lines.push(call(at as u32 + 1, extra));
        }
        for (at, extra) in taken.iter().enumerate() {
            lines.push(call(at as u32 + 101, extra));
        }
        let (r, messages) = session(&config, &["--profile", "win"], &lines);
        assert_eq!(r.code, 0, "{}", r.stderr);
        let text = |id: i64| {
            let result = &by_id(&messages, id)["result"];
            assert_eq!(result["isError"], true, "{result}");
            result["content"][0]["text"].as_str().unwrap().to_owned()
        };
        for (at, (extra, wanted)) in refused.iter().enumerate() {
            let text = text(at as i64 + 1);
            assert!(
                text.contains(wanted)
                    && text.contains("-- failed (exit 3): usage error, ")
                    && !text.contains("cannot connect"),
                "{extra}: {text}"
            );
        }
        // Taken: each reaches the connect, which the closed port refuses.
        for (at, extra) in taken.iter().enumerate() {
            let text = text(at as i64 + 101);
            assert!(
                text.contains("-- error: cannot connect to 127.0.0.1,1"),
                "{extra}: {text}"
            );
        }
        assert_eq!(messages.len(), refused.len() + taken.len(), "{messages:?}");
    }

    /// R40: an integral number is one id however it is written, decided from its text so that
    /// nothing rounds: `1`, `1.0` and `1e0` are one request, `-0` and `0` another, a cancel's
    /// `1e2` names the request 100, `"1"` stays a request of its own, and a fraction or a
    /// number past 64 bits is still refused (R38).
    #[test]
    fn an_integral_id_is_one_request_however_it_is_written() {
        let config = profiles("mcp_integral_ids");
        let listen = |id: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"subscriptions/listen","params":{{{META},"notifications":{{}}}}}}"#
            )
        };
        let (r, messages) = session(
            &config,
            &["--profile", "win"],
            &[
                listen("1.0"),
                ping("1"),
                ping("1e0"),
                ping(r#""1""#),
                listen("-0"),
                ping("0"),
                listen("100"),
                cancel("1e2"),
                ping("100"),
                ping("1.0000000000000001"),
                ping("1e20"),
            ],
        );
        assert_eq!(r.code, 0, "{}", r.stderr);
        let subscription = |m: &serde_json::Value| {
            m["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"].clone()
        };
        let open = |m: &serde_json::Value, id: serde_json::Value| {
            m["id"] == id
                && m["error"]["message"]
                    == "Invalid request: a subscription with this id is still open"
        };
        let answered = |m: &serde_json::Value, id: serde_json::Value| {
            m["id"] == id && m.get("result").is_some()
        };
        // Held open as the integer 1: 1 and 1e0 are the same request; "1" is another.
        assert_eq!(subscription(&messages[0]), serde_json::json!(1));
        assert!(open(&messages[1], serde_json::json!(1)), "{}", messages[1]);
        assert!(open(&messages[2], serde_json::json!(1)), "{}", messages[2]);
        assert!(
            answered(&messages[3], serde_json::json!("1")),
            "{}",
            messages[3]
        );
        // -0 is 0.
        assert_eq!(subscription(&messages[4]), serde_json::json!(0));
        assert!(open(&messages[5], serde_json::json!(0)), "{}", messages[5]);
        // The cancel's 1e2 ends subscription 100, so 100 is free again.
        assert_eq!(subscription(&messages[6]), serde_json::json!(100));
        assert!(
            answered(&messages[7], serde_json::json!(100)),
            "{}",
            messages[7]
        );
        // A fraction a float would round to 1, and a number past 64 bits: refused, no id.
        for refused in &messages[8..10] {
            assert!(refused.get("id").is_none(), "{refused}");
            assert_eq!(
                refused["error"]["message"],
                "Invalid request: id must be a string or an integer within 64 bits"
            );
        }
        // At the end, 1 and 0 are answered and torn down; 100, cancelled, is not.
        assert!(
            answered(&messages[10], serde_json::json!(1)),
            "{}",
            messages[10]
        );
        assert_eq!(messages[11]["params"]["requestId"], 1);
        assert!(
            answered(&messages[12], serde_json::json!(0)),
            "{}",
            messages[12]
        );
        assert_eq!(messages[13]["params"]["requestId"], 0);
        assert_eq!(messages.len(), 14, "{messages:?}");
    }

    /// R39: the members a method's params declare are checked before anything runs, a
    /// malformed one `-32602` with no call started (none logged) and no subscription opened
    /// (only the well-formed one is answered at the end); members the schema doesn't declare
    /// pass; and a wrong property inside a valid `arguments` object is still a tool error. A
    /// request's `params` that is there, `null` included, must be an object, and `_meta`'s
    /// declared log level a `LoggingLevel`.
    #[test]
    fn method_envelopes_are_checked_before_anything_runs() {
        let config = profiles("mcp_envelopes");
        let call = |id: u32, rest: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{{META},"name":"query"{rest}}}}}"#
            )
        };
        let listen = |id: u32, rest: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"subscriptions/listen","params":{{{META}{rest}}}}}"#
            )
        };
        let list = |id: u32, rest: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/list","params":{{{META}{rest}}}}}"#
            )
        };
        let ping_with = |id: u32, meta: &str| {
            format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"ping","params":{{"_meta":{meta}}}}}"#)
        };
        let modern_meta = |extra: &str| {
            format!(
                r#"{{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{{}}{extra}}}"#
            )
        };
        let initialize = |id: u32, params: &str| {
            format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"initialize","params":{params}}}"#)
        };
        let info = r#""clientInfo":{"name":"t","version":"1"}"#;
        let (r, messages) = session(
            &config,
            &["--profile", "win", "--verbose"],
            &[
                call(1, ""),
                call(2, r#","arguments":{"sql":"SELECT 1"}"#),
                call(3, r#","arguments":null"#),
                call(4, r#","arguments":[]"#),
                call(5, r#","arguments":"SELECT 1""#),
                call(6, r#","arguments":{"sql":1}"#),
                call(7, r#","arguments":{"sql":"SELECT 1"},"requestState":5"#),
                call(8, r#","arguments":{"sql":"SELECT 1"},"inputResponses":[]"#),
                listen(10, ""),
                listen(11, r#","notifications":3"#),
                listen(12, r#","notifications":{"toolsListChanged":"yes"}"#),
                listen(13, r#","notifications":{"resourceSubscriptions":[1]}"#),
                listen(
                    14,
                    r#","notifications":{"promptsListChanged":false,"resourceSubscriptions":["a"],"com.example/x":1}"#,
                ),
                listen(15, r#","notifications":{"resourcesListChanged":null}"#),
                list(20, r#","cursor":5"#),
                list(21, r#","cursor":"x""#),
                format!(
                    r#"{{"jsonrpc":"2.0","id":22,"method":"tools/list","params":{{"_meta":{},"com.example/x":1}}}}"#,
                    modern_meta(r#","com.example/y":2"#)
                ),
                ping_with(23, "5"),
                ping_with(24, &modern_meta(r#","progressToken":{}"#)),
                ping_with(
                    25,
                    &modern_meta(r#","io.modelcontextprotocol/clientInfo":{"name":"x"}"#),
                ),
                ping_with(
                    26,
                    &modern_meta(
                        r#","progressToken":"t","io.modelcontextprotocol/clientInfo":{"name":"x","version":"1"}"#,
                    ),
                ),
                ping_with(27, &modern_meta(r#","io.modelcontextprotocol/logLevel":5"#)),
                ping_with(
                    28,
                    &modern_meta(r#","io.modelcontextprotocol/logLevel":null"#),
                ),
                ping_with(
                    29,
                    &modern_meta(r#","io.modelcontextprotocol/logLevel":"verbose""#),
                ),
                ping_with(
                    40,
                    &modern_meta(r#","io.modelcontextprotocol/logLevel":"info""#),
                ),
                // Only params left out is none: a request's null is refused with its id, and a
                // notification's goes without, unanswered.
                r#"{"jsonrpc":"2.0","id":41,"method":"ping","params":null}"#.into(),
                r#"{"jsonrpc":"2.0","id":42,"method":"tools/call","params":null}"#.into(),
                r#"{"jsonrpc":"2.0","id":43,"method":"tools/list","params":null}"#.into(),
                r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":null}"#.into(),
                initialize(30, &format!(r#"{{"capabilities":{{}},{info}}}"#)),
                initialize(
                    31,
                    &format!(r#"{{"protocolVersion":5,"capabilities":{{}},{info}}}"#),
                ),
                initialize(
                    32,
                    &format!(r#"{{"protocolVersion":"2025-11-25","capabilities":[],{info}}}"#),
                ),
                initialize(
                    33,
                    r#"{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t"}}"#,
                ),
                initialize(
                    34,
                    &format!(
                        r#"{{"_meta":5,"protocolVersion":"2025-11-25","capabilities":{{}},{info}}}"#
                    ),
                ),
                r#"{"jsonrpc":"2.0","id":35,"method":"tools/list"}"#.into(),
                initialize(
                    36,
                    r#"{"protocolVersion":"2025-11-25","capabilities":{"x":1},"clientInfo":{"name":"t","version":"1","title":"T"},"com.example/x":1}"#,
                ),
                r#"{"jsonrpc":"2.0","id":37,"method":"tools/list"}"#.into(),
            ],
        );
        assert_eq!(r.code, 0, "{}", r.stderr);
        let tool_error = |id: i64, wanted: &str| {
            let result = &by_id(&messages, id)["result"];
            assert_eq!(result["isError"], true, "{id}: {result}");
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(text.contains(wanted), "{id}: {text}");
        };
        let invalid = |id: i64, wanted: &str| {
            let error = &by_id(&messages, id)["error"];
            assert_eq!(error["code"], -32602, "{id}: {error}");
            assert_eq!(error["message"], wanted, "{id}");
        };
        tool_error(1, "missing required property sql");
        tool_error(2, "-- failed (exit 2): connection failed");
        let not_object = "Invalid params: the arguments of tool query must be an object";
        for id in [3, 4, 5] {
            invalid(id, not_object);
        }
        tool_error(6, "sql must be a string");
        invalid(7, "Invalid params: requestState must be a string");
        invalid(8, "Invalid params: inputResponses must be an object");
        invalid(10, "Invalid params: notifications must be an object");
        invalid(11, "Invalid params: notifications must be an object");
        invalid(
            12,
            "Invalid params: notifications.toolsListChanged must be true or false",
        );
        invalid(
            13,
            "Invalid params: notifications.resourceSubscriptions must be an array of strings",
        );
        invalid(
            15,
            "Invalid params: notifications.resourcesListChanged must be true or false",
        );
        invalid(20, "Invalid params: cursor must be a string");
        invalid(21, "Invalid params: no such cursor");
        assert_eq!(
            by_id(&messages, 22)["result"]["tools"]
                .as_array()
                .unwrap()
                .len(),
            11
        );
        invalid(23, "Invalid params: _meta must be an object");
        invalid(
            24,
            "Invalid params: _meta progressToken must be a string or a number",
        );
        invalid(
            25,
            "Invalid params: _meta io.modelcontextprotocol/clientInfo must be an object with \
             name and version strings",
        );
        assert_eq!(by_id(&messages, 26)["result"]["resultType"], "complete");
        for id in [27, 28, 29] {
            invalid(
                id,
                "Invalid params: _meta io.modelcontextprotocol/logLevel must be one of debug, \
                 info, notice, warning, error, critical, alert, emergency",
            );
        }
        assert_eq!(by_id(&messages, 40)["result"]["resultType"], "complete");
        for id in [41, 42, 43] {
            invalid(id, "Invalid params: params must be an object");
        }
        invalid(30, "Invalid params: protocolVersion must be a string");
        invalid(31, "Invalid params: protocolVersion must be a string");
        invalid(32, "Invalid params: capabilities must be an object");
        invalid(
            33,
            "Invalid params: clientInfo must be an object with name and version strings",
        );
        invalid(34, "Invalid params: _meta must be an object");
        // None of those initializes agreed a version.
        assert_eq!(by_id(&messages, 35)["error"]["code"], -32602);
        assert_eq!(
            by_id(&messages, 36)["result"]["protocolVersion"],
            "2025-11-25"
        );
        assert_eq!(
            by_id(&messages, 37)["result"]["tools"]
                .as_array()
                .unwrap()
                .len(),
            11
        );
        // Only 14 was acknowledged, and only 14 is answered and torn down at the end.
        let acks: Vec<_> = messages
            .iter()
            .filter(|m| m["method"] == "notifications/subscriptions/acknowledged")
            .collect();
        assert_eq!(acks.len(), 1, "{messages:?}");
        assert_eq!(
            acks[0]["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
            14
        );
        assert_eq!(by_id(&messages, 14)["result"]["resultType"], "complete");
        // Only call 2 started.
        assert_eq!(
            r.stderr.matches("query on win: exit").count(),
            1,
            "{}",
            r.stderr
        );
        // 8 calls, 5 refused subscriptions and one acknowledged, 7 lists and pings, 4 pings
        // with a log level, 3 requests with null params (the notification with them gets
        // nothing), 8 initializes and lists, and the open subscription's answer and teardown.
        assert_eq!(messages.len(), 8 + 6 + 7 + 4 + 3 + 8 + 2, "{messages:?}");
    }
}

mod live {
    //! Against the owner's dev/test server, through a local profile. They are ignored by a
    //! plain `cargo test`, which reports them as ignored, and fail if asked for without a
    //! profile:
    //!
    //!     $env:SQLH_TEST_PROFILE='test'; cargo test --test cli -- --ignored live
    //!
    //! They use the scratch database SQLH_TEST_DATABASE (default `sqlh_test`), created by
    //! `tests/fixtures/sqlh_test.sql`. Before writing, a test checks the database's
    //! `dbo.sqlh_scratch` marker; it writes only to a table of its own, which it drops. One
    //! test also changes `sqlh_test`'s compatibility level (owner decision 21), and runs alone
    //! while it does (`target_alone`); a level a killed run left changed is put back before
    //! any live test of the next test process starts (`hold_scratch`). A run killed while
    //! another process's live tests are already past their start is repaired only at the next
    //! process's start, so those tests can meanwhile run at the changed level.

    use super::*;
    use std::cell::RefCell;
    use std::io::Write as _;
    use std::rc::Rc;
    use std::sync::OnceLock;

    /// The live tests' hold on the scratch database: a lock on a file in the temp directory,
    /// so it holds across processes too (the debug and release runs, another worktree's).
    /// Every live test shares it, from its first `target()` until its thread ends; the one that
    /// changes the database's compatibility level, which changes how every other test's SQL
    /// compiles there, holds it alone (`target_alone`).
    fn scratch_lock() -> fs::File {
        let path = std::env::temp_dir().join("sqlh-live-scratch.lock");
        fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .unwrap_or_else(|e| panic!("the live tests' lock file {}: {e}", path.display()))
    }

    /// The moves on the scratch lock, so the fixtures' own tests can watch their order.
    trait ScratchLock {
        fn exclusive(&self) -> std::io::Result<()>;
        fn shared(&self) -> std::io::Result<()>;
        fn release(&self) -> std::io::Result<()>;
    }

    impl ScratchLock for fs::File {
        fn exclusive(&self) -> std::io::Result<()> {
            self.lock()
        }
        fn shared(&self) -> std::io::Result<()> {
            self.lock_shared()
        }
        fn release(&self) -> std::io::Result<()> {
            self.unlock()
        }
    }

    /// How a live test holds the scratch lock: with the others (`target`), or alone
    /// (`target_alone`).
    #[derive(Clone, Copy)]
    enum Hold {
        Shared,
        Alone,
    }

    /// How this process's start-of-run step ended (`hold_scratch`): once for all its live
    /// tests.
    static START: OnceLock<Result<(), String>> = OnceLock::new();

    /// Takes `lock` as `hold` asks. First, once per test process (`start`), before any of its
    /// live tests holds the lock: alone (exclusive, so no test here or in another process
    /// shares the database meanwhile), it puts back a compatibility level a killed run left
    /// changed (`put_back_left_level`, owner decision 21), then lets the lock go. If that
    /// step fails, no live test in the process takes the lock: each fails with its reason,
    /// and it isn't tried again. It covers a run killed before this process's first hold; one
    /// killed later, in another process, is repaired at the next process's start.
    fn hold_scratch(
        start: &OnceLock<Result<(), String>>,
        lock: &dyn ScratchLock,
        server: &dyn Server,
        hold: Hold,
    ) -> Result<(), String> {
        start
            .get_or_init(|| {
                lock.exclusive()
                    .map_err(|e| format!("the live tests' exclusive lock: {e}"))?;
                let put_back = put_back_left_level(server);
                let released = lock
                    .release()
                    .map_err(|e| format!("releasing the live tests' exclusive lock: {e}"));
                put_back.and(released)
            })
            .clone()?;
        match hold {
            Hold::Shared => lock
                .shared()
                .map_err(|e| format!("the live tests' shared lock: {e}")),
            Hold::Alone => lock
                .exclusive()
                .map_err(|e| format!("the live tests' exclusive lock: {e}")),
        }
    }

    thread_local! {
        /// This test's share of the scratch lock. libtest runs each test on a thread of its
        /// own, so the share ends with the test, failed or not.
        static SHARE: RefCell<Option<fs::File>> = const { RefCell::new(None) };
    }

    fn target() -> (String, String) {
        let (profile, database) = settings();
        SHARE.with(|share| {
            let mut share = share.borrow_mut();
            if share.is_none() {
                let lock = scratch_lock();
                let server = Live::server(&profile, &database);
                hold_scratch(&START, &lock, &*server, Hold::Shared)
                    .unwrap_or_else(|e| panic!("{e}"));
                *share = Some(lock);
            }
        });
        (profile, database)
    }

    /// `target()` for a test that can't share the scratch database: one that changes its
    /// compatibility level, or reads its whole catalog while others make and drop objects. It
    /// waits until no other live test holds the scratch lock, here or in another process, and
    /// none starts until the lock it returns is dropped.
    fn target_alone() -> (fs::File, String, String) {
        let (profile, database) = settings();
        // Never wait for this thread's own share.
        SHARE.with(|share| share.borrow_mut().take());
        let lock = scratch_lock();
        let server = Live::server(&profile, &database);
        hold_scratch(&START, &lock, &*server, Hold::Alone).unwrap_or_else(|e| panic!("{e}"));
        (lock, profile, database)
    }

    fn settings() -> (String, String) {
        let profile = std::env::var("SQLH_TEST_PROFILE")
            .ok()
            .filter(|p| !p.is_empty())
            .expect("live tests need SQLH_TEST_PROFILE, the name of a dev/test server profile");
        let database = std::env::var("SQLH_TEST_DATABASE").unwrap_or_else(|_| "sqlh_test".into());
        (profile, database)
    }

    /// A fresh directory of this test process's own for one live test's files
    /// (`{test}_{pid}` under target/tmp/cli), removed with them when dropped, whether the test
    /// passed or not. The debug and release test binaries share target/tmp, and the scratch
    /// lock is shared, so their live tests run at once: under a fixed name one process would
    /// remove or rewrite the files the other's sqlh is about to read.
    struct OwnScratch(PathBuf);

    impl OwnScratch {
        fn new(test: &str) -> Self {
            Self(scratch(&format!("{test}_{}", std::process::id())))
        }
    }

    impl Drop for OwnScratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Like `sqlh()`, but with the real profiles file so the test profile resolves.
    fn live(profile: &str, database: &str, args: &[&str]) -> Run {
        let mut command = Command::new(exe());
        command
            .stdin(Stdio::null())
            .args(["--profile", profile, "-d", database])
            .args(args);
        run(&mut command)
    }

    /// Where the fixtures below run their SQL: the test profile (`Live`), or, in the
    /// fixtures' own tests, a fake that records what it is asked and fails where told (R24).
    trait Server {
        fn profile(&self) -> &str;
        fn database(&self) -> &str;
        /// A query that writes nothing (`-Q`).
        fn query(&self, sql: &str) -> Run;
        /// SQL with writes allowed, given on stdin, so nothing in it reaches a command line.
        /// Never panics: a cleanup calls it while a failed test unwinds.
        fn write(&self, sql: &str) -> Run;
        /// Reports what a cleanup left behind. Never panics.
        fn report(&self, line: &str);
    }

    struct Live {
        profile: String,
        database: String,
    }

    impl Live {
        fn server(profile: &str, database: &str) -> Rc<dyn Server> {
            Rc::new(Live {
                profile: profile.into(),
                database: database.into(),
            })
        }
    }

    impl Server for Live {
        fn profile(&self) -> &str {
            &self.profile
        }
        fn database(&self) -> &str {
            &self.database
        }
        fn query(&self, sql: &str) -> Run {
            live(&self.profile, &self.database, &["-Q", sql])
        }
        fn write(&self, sql: &str) -> Run {
            let mut command = Command::new(exe());
            command
                .args(["--profile", &self.profile, "-d", &self.database])
                .args(["--allow-write", "-i", "-"]);
            write_never_panicking(&mut command, sql, HANG, Faults::NONE)
        }
        fn report(&self, line: &str) {
            let _ = writeln!(std::io::stderr(), "{line}");
        }
    }

    /// What a fixture made, undone when this is dropped, whether the test passed or not
    /// (R24). Each step is armed before the SQL that makes its object runs, so a setup that
    /// fails partway (or whose success can't be confirmed) is undone too; so every step must
    /// be idempotent (`IF EXISTS`). Steps run in reverse order; one that fails is reported
    /// with the SQL that finishes the job, and never panics, since a second panic while a
    /// failed test unwinds would abort the whole run. Nothing is armed until the scratch
    /// marker has been checked.
    struct Cleanup {
        server: Rc<dyn Server>,
        steps: Vec<String>,
    }

    impl Cleanup {
        fn new(server: Rc<dyn Server>) -> Cleanup {
            Cleanup {
                server,
                steps: Vec::new(),
            }
        }

        fn arm(&mut self, sql: String) {
            self.steps.push(sql);
        }
    }

    impl Drop for Cleanup {
        fn drop(&mut self) {
            while let Some(sql) = self.steps.pop() {
                let r = self.server.write(&sql);
                if r.code != 0 {
                    self.server.report(&format!(
                        "live test cleanup failed in {} (exit {}); to finish it, run: {sql}",
                        self.server.database(),
                        r.code
                    ));
                }
            }
        }
    }

    /// Asserts that the database is marked as scratch (`dbo.sqlh_scratch`): the check before
    /// any fixture writes.
    fn check_scratch(server: &dyn Server) {
        let marker = server.query(
            "SELECT CASE WHEN OBJECT_ID(N'dbo.sqlh_scratch', N'U') IS NULL \
             THEN 0 ELSE 1 END AS scratch",
        );
        assert!(
            marker.stdout.contains("scratch:int\n1\n"),
            "{} has no dbo.sqlh_scratch marker, so the live tests won't write to it; \
             create the scratch database with tests/fixtures/sqlh_test.sql\n{}",
            server.database(),
            marker.stdout
        );
    }

    /// A table for one test, in a database marked as scratch; dropped when it goes out of
    /// scope, whether the test passed or not, and even when its creation failed partway.
    /// Fields drop in order, so `cleanup` (which also undoes `Objects`' and `Reader`'s steps)
    /// runs before `server` goes.
    struct Probe {
        name: String,
        cleanup: Cleanup,
        server: Rc<dyn Server>,
    }

    impl Probe {
        fn create(profile: &str, database: &str) -> Probe {
            Probe::on(Live::server(profile, database))
        }

        fn on(server: Rc<dyn Server>) -> Probe {
            check_scratch(&*server);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            // The clock alone isn't enough: two tests released together by `target_alone`'s
            // lock read the same tick and made the same table (2026-11-01).
            static PROBES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = PROBES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let name = format!("dbo.probe_{}_{nanos}_{n}", std::process::id());
            let mut cleanup = Cleanup::new(server.clone());
            cleanup.arm(format!("DROP TABLE IF EXISTS {name}"));
            let r = server.write(&format!("CREATE TABLE {name} (id int NOT NULL)"));
            assert_eq!(r.code, 0, "{}", r.stdout);
            Probe {
                name,
                cleanup,
                server,
            }
        }

        fn profile(&self) -> &str {
            self.server.profile()
        }

        fn database(&self) -> &str {
            self.server.database()
        }
    }

    // F04, end to end: whatever the input says, --check executes nothing.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn check_never_executes() {
        let (p, db) = target();
        let probe = Probe::create(&p, &db);
        let t = &probe.name;
        let insert = format!("INSERT {t} VALUES (1)");
        let checked = live(&p, &db, &["--check", "--allow-write", "-Q", &insert]);
        assert_eq!(checked.code, 0, "{}", checked.stdout);
        let escape = format!("SET NOEXEC OFF\nGO\nINSERT {t} VALUES (2)");
        let escaped = live(&p, &db, &["--check", "--allow-write", "-Q", &escape]);
        assert_eq!(escaped.code, 5, "{}", escaped.stdout);
        let count = live(&p, &db, &["-Q", &format!("SELECT COUNT(*) AS n FROM {t}")]);
        assert!(count.stdout.contains("n:int\n0\n"), "{}", count.stdout);
    }

    // F11, end to end.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn hostile_column_names_are_escaped() {
        let (p, db) = target();
        let r = live(&p, &db, &["-Q", "SELECT 1 AS [-- forged], 2 AS [a\tb]"]);
        assert!(
            r.stdout.contains("\n\\-- forged:int\ta\\tb:int\n"),
            "{}",
            r.stdout
        );
    }

    // F10, end to end: a variable can't split a batch, and multi-line values keep error
    // lines pointing at the source.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn substitution_keeps_batches_and_lines() {
        let (p, db) = target();
        let r = live(
            &p,
            &db,
            &["-v", "sep=GO", "-Q", "SELECT 1 AS a\n$(sep)\nSELECT 2 AS b"],
        );
        assert!(
            r.stdout.contains("Incorrect syntax near 'GO'"),
            "{}",
            r.stdout
        );
        let r = live(
            &p,
            &db,
            &[
                "-v",
                "cols=1 AS a,\n2 AS b",
                "-Q",
                "SELECT\n$(cols),\nno_such_column\nFROM sys.objects",
            ],
        );
        assert!(
            r.stdout
                .contains("error 207 (severity 16, state 1, line 3)"),
            "{}",
            r.stdout
        );
    }

    // F06 / plan-history.md 2.2: a loop's row counts are one line, not 300.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_loop_of_inserts_prints_one_row_count_line() {
        let (p, db) = target();
        let sql = "CREATE TABLE #t (i int);\nDECLARE @i int = 0;\n\
                   WHILE @i < 300 BEGIN INSERT #t VALUES (@i); SET @i += 1; END";
        let r = live(&p, &db, &["-Q", sql]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        let counts: Vec<&str> = r
            .stdout
            .lines()
            .filter(|l| l.contains("affected"))
            .collect();
        assert_eq!(
            counts,
            ["-- 300 statements, 300 rows affected"],
            "{}",
            r.stdout
        );
    }

    // F06 / plan-history.md 2.2: a run over the output budget ends with a valid status and a note,
    // in text and in json, and stays within the budget.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_run_over_the_output_budget_ends_cleanly() {
        let (p, db) = target();
        let sql = "SELECT TOP (500) o.name, o.object_id, o.type_desc FROM sys.all_objects AS o \
                   ORDER BY o.object_id; PRINT 'after';";
        let r = live(&p, &db, &["--max-output", "4096", "-Q", sql]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        assert!(r.stdout.len() <= 4096, "{} bytes", r.stdout.len());
        assert!(
            r.stdout.contains(" of 500 rows shown (--max-output)"),
            "{}",
            r.stdout
        );
        assert!(
            r.stdout.contains("weren't shown: 1 message"),
            "{}",
            r.stdout
        );
        assert!(last_line(&r.stdout).starts_with("-- ok: "), "{}", r.stdout);

        let r = live(
            &p,
            &db,
            &["--max-output", "4096", "--format", "json", "-Q", sql],
        );
        assert_eq!(r.code, 0, "{}", r.stdout);
        assert!(r.stdout.len() <= 4096, "{} bytes", r.stdout.len());
        let doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("valid JSON");
        let result = &doc["batches"][0]["events"][0];
        assert_eq!(result["row_count"], 500, "{doc}");
        assert_eq!(result["truncated"], true);
        assert!(
            doc["notes"][0]
                .as_str()
                .unwrap()
                .contains("--max-output limit"),
            "{doc}"
        );
        assert_eq!(doc["ok"], true);
    }

    // F07 / plan-history.md 2.3: a reader that holds stdout open and never reads can't make sqlh
    // hang. With much output, the batch stops waiting after -t seconds. With output that
    // fits sqlh's queue (256 KiB) but not the pipe (64 KiB), the run finishes and the last
    // wait for delivery gives up instead. Either way: exit 7.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_stalled_reader_cannot_hang_the_run() {
        let (p, db) = target();
        // Rows made in memory: the output has to fill the queue and the pipe within -t, and a
        // cross join of sys.all_objects on a server just started didn't (exit 4, 2026-11-07).
        let sql = "WITH d AS (SELECT n FROM (VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9),(10),\
                   (11),(12),(13),(14),(15)) AS v (n)) SELECT TOP (200000) a.n + 16 * b.n + 256 * \
                   c.n + 4096 * e.n + 65536 * f.n AS object_id, REPLICATE('x', 40) AS name FROM d \
                   AS a, d AS b, d AS c, d AS e, d AS f";
        for limits in [
            &["--max-rows", "0", "--max-output", "0"][..],
            &["--max-rows", "0", "--max-output", "200000"],
        ] {
            let mut child = Command::new(exe())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .args(["--profile", &p, "-d", &db, "-t", "2"])
                .args(limits)
                .args(["-Q", sql])
                .spawn()
                .expect("sqlh starts");
            let _held_open = child.stdout.take();
            let started = Instant::now();
            let status = wait_within(&mut child, Duration::from_secs(30), &format!("{limits:?}"));
            let elapsed = started.elapsed();
            let mut stderr = String::new();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut stderr)
                .unwrap();
            assert_eq!(status.code(), Some(7), "{limits:?}: {stderr}");
            assert!(
                stderr.contains("the reader stopped reading for 2 s (-t)"),
                "{limits:?}: {stderr}"
            );
            assert!(elapsed < Duration::from_secs(15), "{limits:?}: {elapsed:?}");
        }
    }

    // plan-history.md 2.7: a large value shown with --max-cell is cut as it arrives, so memory
    // stays flat. The values are built on the server, 60 MB each; before the change a run held two
    // copies of one (about 120 MB at the peak, and 2 GB for a value of 1 GB), and now it holds
    // the 500 characters it shows, plus the few buffers it reads through. The count of what was
    // cut stays exact: the text has a surrogate pair that chunk boundaries fall in, and a
    // double-byte code page.
    #[cfg(windows)]
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_large_value_is_cut_as_it_arrives() {
        let (p, db) = target();
        let cases = [
            // varchar(max): 60,000,000 characters, one byte each.
            (
                "SELECT REPLICATE(CAST('x' AS varchar(max)), 60000000) AS big",
                format!("{}…[+59999500]", "x".repeat(500)),
            ),
            // nvarchar(max): 20,000,000 characters, 60,000,000 bytes, half of them in pairs.
            (
                "SELECT REPLICATE(CAST(N'é😀' AS nvarchar(max)), 10000000) AS big",
                format!("{}…[+19999500]", "é😀".repeat(250)),
            ),
            // varchar(max) in Japanese code page 932: 20,000,000 characters of two bytes.
            // Built from code points, so that nothing on the way to the server can turn the
            // text into question marks.
            (
                "SELECT REPLICATE(CAST((NCHAR(26085) + NCHAR(26412)) COLLATE Japanese_CI_AS \
                 AS varchar(max)), 10000000) AS big",
                format!("{}…[+19999500]", "日本".repeat(250)),
            ),
            // varbinary(max): 60,000,000 bytes; 500 hex digits are 250 bytes. (REPLICATE
            // turns binary into varchar, so the bytes are made from text.)
            (
                "SELECT CAST(REPLICATE(CAST('ab' AS varchar(max)), 30000000) AS varbinary(max)) \
                 AS big",
                format!("0x{}…[+59999750 bytes]", "6162".repeat(125)),
            ),
        ];
        for (sql, shown) in cases {
            let mut command = Command::new(exe());
            command.stdin(Stdio::null()).args([
                "--profile",
                &p,
                "-d",
                &db,
                "--max-cell",
                "500",
                "-Q",
                sql,
            ]);
            let (r, peak) = run_measured(&mut command);
            assert_eq!(r.code, 0, "{sql}: {}{}", r.stdout, r.stderr);
            let lines: Vec<&str> = r.stdout.lines().collect();
            assert_eq!(lines[2], shown, "{sql}");
            assert_eq!(lines[3], "-- 1 row; 1 value cut (--max-cell 500)", "{sql}");
            assert!(
                peak < 40 << 20,
                "{sql}: peak working set {} MB for a value of 60 MB",
                peak >> 20
            );
        }
        // With no --max-cell, the output budget is the limit: a value of 40,000,000 characters
        // can't fit in 1,000,000 bytes, so the row is withheld as it was before, and what the
        // run held is still a few megabytes, not 80 MB of text and the same again to write it.
        let mut command = Command::new(exe());
        command.stdin(Stdio::null()).args([
            "--profile",
            &p,
            "-d",
            &db,
            "--max-cell",
            "0",
            "-Q",
            "SELECT REPLICATE(CAST(N'x' AS nvarchar(max)), 40000000) AS big",
        ]);
        let (r, peak) = run_measured(&mut command);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(
            r.stdout.contains("\n-- 0 of 1 rows shown (--max-output)\n"),
            "{}",
            r.stdout
        );
        assert!(peak < 40 << 20, "peak working set {} MB", peak >> 20);
        // The same in json, which builds its rows in a buffer of its own.
        let sql = "SELECT REPLICATE(CAST('x' AS varchar(max)), 60000000) AS big";
        let mut command = Command::new(exe());
        command.stdin(Stdio::null()).args([
            "--profile",
            &p,
            "-d",
            &db,
            "--max-cell",
            "500",
            "--format",
            "json",
            "-Q",
            sql,
        ]);
        let (r, peak) = run_measured(&mut command);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        let doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("valid JSON");
        let result = &doc["batches"][0]["events"][0];
        assert_eq!(
            result["rows"][0][0],
            format!("{}…[+59999500]", "x".repeat(500))
        );
        assert_eq!(result["cells_cut"], 1);
        assert!(peak < 40 << 20, "peak working set {} MB", peak >> 20);
    }

    // plan-history.md 2.7: rows past --max-rows are counted without decoding their values. The
    // first row is small and shown; the five after it hold 40 MB each, and are skipped chunk by
    // chunk. Reading each into memory first took 40 MB or more at the peak.
    #[cfg(windows)]
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn hidden_rows_are_not_materialized() {
        let (p, db) = target();
        let sql = "SELECT n, REPLICATE(CAST('x' AS varchar(max)), CASE WHEN n = 1 THEN 10 \
                   ELSE 40000000 END) AS v FROM (VALUES (1), (2), (3), (4), (5), (6)) AS t(n)";
        let mut command = Command::new(exe());
        command.stdin(Stdio::null()).args([
            "--profile",
            &p,
            "-d",
            &db,
            "--max-rows",
            "1",
            // Skipping 200 MB takes more than the 250 ms a bounded count would give it.
            "--exact-count",
            "-Q",
            sql,
        ]);
        let (r, peak) = run_measured(&mut command);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(
            r.stdout
                .contains("\n1\txxxxxxxxxx\n-- 1 of 6 rows shown (--max-rows 1)\n"),
            "{}",
            r.stdout
        );
        assert!(peak < 25 << 20, "peak working set {} MB", peak >> 20);
    }

    // plan-history.md 2.5 (docs/notes/harness-kill.md): a harness that kills sqlh outright, here
    // with TerminateProcess, leaves no work running on the server. The session is gone within
    // seconds, for a waiting query and for a CPU-bound one that sends nothing. The note measured
    // 46 runs of this kind, the slowest 0.14 s; the bound here is wide because the observer is
    // a fresh connection that takes a few hundred ms to log in. Sessions are matched on id and
    // login time, since the server hands the freed id to the next login.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_killed_run_leaves_no_work_on_the_server() {
        use std::io::{BufRead, BufReader};
        use std::sync::mpsc;

        /// Kills the run if the test fails before it does.
        struct Victim(std::process::Child);
        impl Drop for Victim {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let (p, db) = target();
        // The sessions with that id and login time, and the requests of that id, on the server.
        let watch = |spid: &str, login: &str| -> (u32, u32) {
            let sql = format!(
                "SELECT (SELECT COUNT(*) FROM sys.dm_exec_sessions WHERE session_id = {spid} \
                 AND login_time = CONVERT(datetime, '{login}', 126)) AS sessions, \
                 (SELECT COUNT(*) FROM sys.dm_exec_requests WHERE session_id = {spid}) AS requests"
            );
            let r = live(&p, &db, &["-Q", &sql]);
            assert_eq!(r.code, 0, "{}", r.stdout);
            r.stdout
                .lines()
                .find_map(|line| {
                    let (a, b) = line.split_once('\t')?;
                    Some((a.parse().ok()?, b.parse().ok()?))
                })
                .unwrap_or_else(|| panic!("no counts in {}", r.stdout))
        };
        let ident = "SELECT @@SPID AS spid, CONVERT(varchar(27), (SELECT login_time FROM \
                     sys.dm_exec_sessions WHERE session_id = @@SPID), 126) AS lt";
        // About 28 s on one scheduler, with no waits and no output until it ends.
        let cpu = "SELECT COUNT_BIG(*) AS n, SUM(CONVERT(bigint, a.object_id) * (b.object_id % 7) \
                   + c.column_id) AS s FROM sys.all_objects AS a CROSS JOIN sys.all_objects AS b \
                   CROSS JOIN (SELECT TOP (20) column_id FROM sys.all_columns ORDER BY object_id, \
                   column_id) AS c OPTION (MAXDOP 1)";
        // WAITFOR needs --allow-write; the CPU-bound query runs read-only, in the wrapper.
        for (what, work, write) in [
            ("waiting", "WAITFOR DELAY '00:01:00'", true),
            ("CPU-bound", cpu, false),
        ] {
            let script = format!("{ident}\nGO\n{work}");
            let mut command = Command::new(exe());
            command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .args(["--profile", &p, "-d", &db, "-t", "0"]);
            if write {
                command.arg("--allow-write");
            }
            let mut victim = Victim(command.args(["-Q", &script]).spawn().expect("sqlh starts"));
            // The first batch's row says which session to watch; it is written when that batch
            // ends, long before the second one does.
            let stdout = victim.0.stdout.take().unwrap();
            let (lines, rows) = mpsc::channel();
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if lines.send(line).is_err() {
                        break;
                    }
                }
            });
            let (spid, login) = loop {
                let line = rows
                    .recv_timeout(Duration::from_secs(30))
                    .unwrap_or_else(|_| panic!("{what}: sqlh didn't report its session"));
                if let Some((spid, login)) = line.split_once('\t')
                    && spid.parse::<u32>().is_ok()
                    && login.contains('T')
                {
                    break (spid.to_string(), login.to_string());
                }
            };
            // The server is doing the work before the kill.
            let waiting = Instant::now();
            while watch(&spid, &login) != (1, 1) {
                assert!(
                    waiting.elapsed() < Duration::from_secs(20),
                    "{what}: the work never showed on the server"
                );
            }
            std::thread::sleep(Duration::from_millis(500));
            victim.0.kill().expect("TerminateProcess");
            let killed = Instant::now();
            let _ = victim.0.wait();
            while watch(&spid, &login).0 != 0 {
                assert!(
                    killed.elapsed() < Duration::from_secs(10),
                    "{what}: session {spid} was still on the server {:?} after the kill",
                    killed.elapsed()
                );
            }
            let gone = killed.elapsed();
            assert!(gone < Duration::from_secs(5), "{what}: {gone:?}");
        }
    }

    // plan-history.md 2.4: Ctrl+Break cancels a running statement. The run says what sqlh saw, that
    // the connection stayed usable, and not that the server confirmed the cancel: the driver gives
    // no receipt for its attention (see `Session::failure`).
    #[cfg(windows)]
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn ctrl_break_cancels_a_running_query() {
        use std::io::BufRead;
        let (p, db) = target();
        let mut child = spawn_in_group(
            Command::new(exe())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .args(["--profile", &p, "-d", &db, "--verbose", "--allow-write"])
                .args(["-Q", "WAITFOR DELAY '00:00:30'"]),
        );
        // --verbose reports the connection just before the batch is sent.
        let mut stderr = std::io::BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        while !line.starts_with("sqlh: profile ") {
            line.clear();
            let read = stderr.read_line(&mut line).unwrap();
            assert_ne!(read, 0, "sqlh ended before it connected");
        }
        // Quiet for longer than the 1 s the closing lines get after a cancel: time with
        // nothing to write must not count as a stalled reader (that was exit 7).
        std::thread::sleep(Duration::from_millis(1500));
        let started = Instant::now();
        ctrl_break(&child);
        let status = wait_within(&mut child, Duration::from_secs(10), "Ctrl+Break");
        let elapsed = started.elapsed();
        let mut stdout = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut stdout)
            .unwrap();
        let mut rest = String::new();
        stderr.read_to_string(&mut rest).unwrap();
        assert_eq!(status.code(), Some(6), "{stdout}{rest}");
        assert!(
            stdout.contains(
                "-- error: cancelled by Ctrl+Break: the statement was cancelled; the connection \
                 stayed usable\n"
            ),
            "{stdout}"
        );
        assert!(!stdout.contains("confirmed"), "{stdout}");
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    }

    // plan-history.md 2.4: Ctrl+Break also ends a run that waits for a stalled reader, without
    // waiting out -t. What was written can't be delivered, so the exit is 7, and stderr says that
    // the run itself was cancelled.
    #[cfg(windows)]
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn ctrl_break_cancels_a_run_waiting_for_its_reader() {
        let (p, db) = target();
        // Made-up rows, 20 MB of them: a read of the catalog waits behind any other test's open
        // DDL, and the cancel then finds the run waiting for the server instead (2027-01-01).
        let sql = "WITH d AS (SELECT n FROM (VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)) AS v(n)) \
                   SELECT REPLICATE('x', 200) AS c FROM d AS a CROSS JOIN d AS b CROSS JOIN d AS e \
                   CROSS JOIN d AS f CROSS JOIN d AS g";
        let mut child = spawn_in_group(
            Command::new(exe())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .args(["--profile", &p, "-d", &db, "-t", "60"])
                .args(["--max-rows", "0", "--max-output", "0", "-Q", sql]),
        );
        let _held_open = child.stdout.take();
        // Time to connect and fill both the pipe and sqlh's queue; -t is far off.
        std::thread::sleep(Duration::from_secs(4));
        let started = Instant::now();
        ctrl_break(&child);
        let status = wait_within(&mut child, Duration::from_secs(10), "Ctrl+Break");
        let elapsed = started.elapsed();
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        assert_eq!(status.code(), Some(7), "{stderr}");
        assert!(
            stderr.contains("the run itself ended with exit 6: failed (exit 6): cancelled, ")
                && stderr.contains(
                    "(cancelled by Ctrl+Break: cancelled while waiting for the reader; the \
                     connection was closed)"
                ),
            "{stderr}"
        );
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    }

    // R12: in text and json, --verbose lines go to stderr on a thread of their own, so an open
    // stderr that nobody reads can't hold up the response, even with -t 0. The run keeps its
    // outcome and ends within the diagnostics' own short wait.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn an_unread_stderr_cannot_hold_up_a_verbose_run() {
        let (p, db) = target();
        for format in ["text", "json"] {
            let mut command = Command::new(exe());
            command.stdin(Stdio::null()).args([
                "--profile",
                &p,
                "-d",
                &db,
                "--verbose",
                "-t",
                "0",
                "--format",
                format,
                "-Q",
                "SELECT 1 AS x",
            ]);
            let readers = stall(&mut command, false, true);
            let started = Instant::now();
            let mut child = command.spawn().expect("sqlh starts");
            let status = wait_within(&mut child, Duration::from_secs(20), format);
            let elapsed = started.elapsed();
            let r = finished(&mut child, status);
            drop(readers);
            assert_eq!(r.code, 0, "{format}: {}", r.stdout);
            if format == "json" {
                let doc: serde_json::Value =
                    serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("{e}: {}", r.stdout));
                assert_eq!(doc["exit_code"], 0, "{}", r.stdout);
            } else {
                assert!(
                    last_line(&r.stdout).starts_with("-- ok: 1 batch"),
                    "{}",
                    r.stdout
                );
            }
            assert!(elapsed < Duration::from_secs(10), "{format}: {elapsed:?}");
        }
    }

    /// `(what comes before the tail, server, database, connect_ms)` of a status line that ends
    /// `; server/database, connect N ms`. The status of the runs below holds no other `; `.
    fn split_tail(status: &str) -> (String, String, String, u64) {
        let (head, tail) = status
            .rsplit_once("; ")
            .unwrap_or_else(|| panic!("no tail on the status line: {status}"));
        let (names, ms) = tail
            .strip_suffix(" ms")
            .and_then(|tail| tail.rsplit_once(", connect "))
            .unwrap_or_else(|| panic!("not a tail: {tail}"));
        let (server, database) = names
            .split_once('/')
            .unwrap_or_else(|| panic!("no server/database in {names}"));
        let ms = ms.parse().unwrap_or_else(|_| panic!("not a time: {ms}"));
        (head.to_owned(), server.into(), database.into(), ms)
    }

    // plan-history.md 2.11, owner decision 10, DESIGN.md §5.1 and §5.3: in text and csv the status
    // line ends with the server, the database the run started in and the connect time, so the first
    // response shows where it ran (agent trial 1 spent a call finding out it was in master).
    // The database is the profile's own, not the one a later USE moved the session to; csv has
    // the same tail on stderr and nothing of it on stdout; json agrees on the server and the
    // database and doesn't repeat the tail in its `summary`; a run that fails after connecting
    // has it too.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_status_line_names_the_profiles_database() {
        let (p, db) = target();
        let sql = "SELECT 1 AS a\nGO\nUSE master\nGO\nSELECT DB_NAME() AS db";

        let r = live(&p, &db, &["-Q", sql]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        // The session ended in master, and the status line still says where the run began.
        assert!(r.stdout.contains("\nmaster\n"), "{}", r.stdout);
        let (head, server, database, connect_ms) = split_tail(last_line(&r.stdout));
        assert!(head.starts_with("-- ok: 3 batches, "), "{head}");
        assert_eq!(database, db);
        assert!(!server.is_empty() && server != "?", "{server}");
        // The run's own time is the one before the tail, and it includes the connect.
        let elapsed: u64 = head
            .strip_suffix(" ms")
            .and_then(|head| head.rsplit(", ").next())
            .and_then(|ms| ms.parse().ok())
            .unwrap_or_else(|| panic!("no elapsed time in {head}"));
        assert!(connect_ms <= elapsed, "{connect_ms} > {elapsed}");

        // csv: the metadata stream, and only it.
        let csv = live(&p, &db, &["--format", "csv", "-Q", sql]);
        assert_eq!(csv.code, 0, "{}", csv.stderr);
        let (csv_head, csv_server, csv_database, _) = split_tail(last_line(&csv.stderr));
        assert!(csv_head.starts_with("-- ok: 3 batches, "), "{csv_head}");
        assert_eq!(
            (csv_server.as_str(), csv_database.as_str()),
            (server.as_str(), db.as_str())
        );
        assert!(!csv.stdout.contains("connect "), "{}", csv.stdout);

        // json: the same server and database in `connection`; the summary is the status
        // without the tail.
        let json = live(&p, &db, &["--format", "json", "-Q", sql]);
        assert_eq!(json.code, 0, "{}", json.stdout);
        let doc: serde_json::Value = serde_json::from_str(&json.stdout).expect("valid JSON");
        let json_server = doc["connection"]["server"].as_str().expect("a server");
        assert_eq!(text_escaped(json_server), server);
        assert_eq!(doc["connection"]["database"], db);
        let summary = doc["summary"].as_str().expect("a summary");
        assert!(summary.starts_with("ok: 3 batches, ") && !summary.contains("connect "));

        // A failure after connecting is told where it happened too.
        let r = live(&p, &db, &["-Q", "SELECT * FROM dbo.sqlh_no_such_table"]);
        assert_eq!(r.code, 1, "{}", r.stdout);
        let (head, _, database, _) = split_tail(last_line(&r.stdout));
        assert!(head.starts_with("-- failed (exit 1): 1 error"), "{head}");
        assert_eq!(database, db);

        // With no -d the run starts in the profile's database, whatever that is: the one the
        // same session reports for itself.
        let r = run(Command::new(exe()).stdin(Stdio::null()).args([
            "--profile",
            &p,
            "-Q",
            "SELECT DB_NAME() AS db",
        ]));
        assert_eq!(r.code, 0, "{}", r.stdout);
        let (_, _, database, _) = split_tail(last_line(&r.stdout));
        assert!(
            r.stdout.contains(&format!("\n{database}\n")),
            "the status line says {database}\n{}",
            r.stdout
        );
    }

    // R10: Ctrl+Break during the last wait of a run that completed. `SELECT 1` has run and
    // its few bytes wait for a reader that stopped reading; -t 0 puts no limit on that. The
    // signal ends the wait: exit 7 (not Windows' 0xC000013A), promptly, and stderr says the
    // run itself ended with exit 0.
    #[cfg(windows)]
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn ctrl_break_cancels_the_final_delivery_of_a_completed_run() {
        let (p, db) = target();
        let mut command = Command::new(exe());
        command.stdin(Stdio::null()).args([
            "--profile",
            &p,
            "-d",
            &db,
            "-t",
            "0",
            "-Q",
            "SELECT 1 AS x",
        ]);
        let readers = stall(&mut command, true, false);
        let mut child = spawn_in_group(&mut command);
        // Time to connect, run, and block on delivering the result.
        std::thread::sleep(Duration::from_secs(4));
        assert!(
            child.try_wait().unwrap().is_none(),
            "sqlh should be waiting for its reader"
        );
        let started = Instant::now();
        ctrl_break(&child);
        let status = wait_within(&mut child, Duration::from_secs(10), "Ctrl+Break");
        let elapsed = started.elapsed();
        let r = finished(&mut child, status);
        drop(readers);
        assert_eq!(r.code, 7, "exit {:#x}\n{}", r.code, r.stderr);
        assert!(
            r.stderr
                .contains("; cancelled by Ctrl+Break while delivering); ")
                && r.stderr
                    .contains("the run itself ended with exit 0: ok: 1 batch, "),
            "{}",
            r.stderr
        );
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    }

    // plan-history.md 2.1: --verbose says where the time to the first batch went; a build with
    // `--features timing` also names the connect steps.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn verbose_reports_connect_timing() {
        let (p, db) = target();
        let r = live(&p, &db, &["--verbose", "-Q", "SELECT 1 AS x"]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        let line = r
            .stderr
            .lines()
            .find(|l| l.starts_with("sqlh: profile "))
            .unwrap_or_else(|| panic!("no --verbose line: {}", r.stderr));
        assert!(
            line.contains("; connected in ") && line.contains(", session setup "),
            "{line}"
        );
        if cfg!(feature = "timing") {
            for step in [" (tcp ", ", tls ", ", login "] {
                assert!(line.contains(step), "{step}: {line}");
            }
        } else {
            assert!(!line.contains("(tcp "), "{line}");
        }
    }

    // plan-history.md 2.8, owner decision 7: what a connection looks like to the server. The lock
    // timeout and the deadlock priority are in every session, writes allowed or not;
    // READ UNCOMMITTED (isolation level 1, against the default READ COMMITTED, 2) only when
    // asked for, with its note once; SNAPSHOT (5) only with --snapshot (decision 24).
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn every_session_gets_the_agent_defaults() {
        let (p, db) = target();
        let sql = "SELECT @@LOCK_TIMEOUT AS lock_timeout, s.deadlock_priority, \
                   s.transaction_isolation_level AS isolation \
                   FROM sys.dm_exec_sessions AS s WHERE s.session_id = @@SPID";
        let note = "-- note: reads were uncommitted (--read-uncommitted): rows may include \
                    uncommitted, duplicated or missing data\n";
        // (flags, @@LOCK_TIMEOUT in ms, isolation level, whether the note is said)
        let cases: [(&[&str], &str, &str, bool); 13] = [
            (&[], "10000", "2", false),
            (&["--lock-timeout", "3"], "3000", "2", false),
            (&["--lock-timeout", "0"], "-1", "2", false),
            (&["--allow-write"], "10000", "2", false),
            (
                &["--allow-write", "--lock-timeout", "4"],
                "4000",
                "2",
                false,
            ),
            (&["--read-uncommitted"], "10000", "1", true),
            (
                &["--read-uncommitted", "--lock-timeout", "0"],
                "-1",
                "1",
                true,
            ),
            (&["--read-uncommitted=false"], "10000", "2", false),
            (&["--snapshot"], "10000", "5", false),
            (&["--snapshot", "--lock-timeout", "3"], "3000", "5", false),
            (&["--snapshot=false"], "10000", "2", false),
            (&["--check", "--snapshot"], "", "", false),
            // Nothing is read, so there is nothing to make uncommitted or to report.
            (&["--check", "--read-uncommitted"], "", "", false),
        ];
        for (flags, lock_ms, isolation, noted) in cases {
            let mut args = flags.to_vec();
            args.extend(["-Q", sql]);
            let r = live(&p, &db, &args);
            assert_eq!(r.code, 0, "{flags:?}: {}", r.stdout);
            // -5 is DEADLOCK_PRIORITY LOW.
            if !lock_ms.is_empty() {
                assert!(
                    r.stdout
                        .contains(&format!("\n{lock_ms}\t-5\t{isolation}\n-- 1 row\n")),
                    "{flags:?}: {}",
                    r.stdout
                );
            }
            assert_eq!(r.stdout.contains(note), noted, "{flags:?}: {}", r.stdout);
            assert_eq!(
                r.stdout.matches("reads were uncommitted").count(),
                usize::from(noted),
                "{flags:?}: {}",
                r.stdout
            );
        }

        // json carries the note with the other notes, once.
        let r = live(
            &p,
            &db,
            &["--format", "json", "--read-uncommitted", "-Q", sql],
        );
        assert_eq!(r.code, 0, "{}", r.stdout);
        let doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("a json document");
        assert_eq!(
            doc["notes"],
            serde_json::json!([
                "reads were uncommitted (--read-uncommitted): rows may include uncommitted, \
                 duplicated or missing data"
            ])
        );
        assert_eq!(
            doc["batches"][0]["events"][0]["rows"][0],
            serde_json::json!([10000, -5, 1])
        );
        // csv carries it on stderr, the metadata stream.
        let r = live(
            &p,
            &db,
            &["--format", "csv", "--read-uncommitted", "-Q", sql],
        );
        assert_eq!(r.code, 0, "{}", r.stderr);
        assert_eq!(r.stderr.matches(note).count(), 1, "{}", r.stderr);
        assert!(!r.stdout.contains("uncommitted"), "{}", r.stdout);
    }

    /// A sqlh run started in the background.
    fn spawn_live(profile: &str, database: &str, args: &[&str]) -> std::process::Child {
        Command::new(exe())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .args(["--profile", profile, "-d", database])
            .args(args)
            .spawn()
            .expect("sqlh starts")
    }

    /// Waits for a run started with `spawn_live`, under the `HANG` watchdog (`finish`).
    fn collect(child: std::process::Child) -> Run {
        finish(child)
    }

    /// A background run that is killed when it goes out of scope, so a failed assertion
    /// doesn't leave a transaction open on the server. Killing the process drops its
    /// connection, and the server rolls the transaction back.
    struct Reaped(Option<std::process::Child>);

    impl Reaped {
        fn child(&mut self) -> &mut std::process::Child {
            self.0.as_mut().expect("not yet collected")
        }
    }

    impl Drop for Reaped {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    /// Starts a run that inserts into `table` and keeps its transaction open for a minute,
    /// and waits until a read of the table shows that the write is there: it blocks, and
    /// fails with error 1222 after the 1 s timeout it is given.
    fn hold_a_write(profile: &str, database: &str, table: &str) -> Reaped {
        let hold =
            format!("BEGIN TRAN; INSERT {table} VALUES (1); WAITFOR DELAY '00:01:00'; ROLLBACK");
        let mut blocker = Reaped(Some(spawn_live(
            profile,
            database,
            &["--allow-write", "-Q", &hold],
        )));
        let read = format!("SELECT COUNT(*) AS n FROM {table}");
        let give_up = Instant::now() + Duration::from_secs(40);
        loop {
            let r = live(profile, database, &["--lock-timeout", "1", "-Q", &read]);
            if r.code == 1 && r.stdout.contains("-- error 1222 ") {
                return blocker;
            }
            if let Some(status) = blocker.child().try_wait().expect("child status") {
                panic!(
                    "the blocking run ended early ({status}); the last read: {}",
                    r.stdout
                );
            }
            assert!(
                Instant::now() < give_up,
                "the write never blocked the read; the last read: {}",
                r.stdout
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    // plan-history.md 2.8: a read that waits behind another session's open write gives up after
    // --lock-timeout (default 10 s, here 2) with error 1222: an ordinary SQL error, exit 1,
    // on the line of the statement that waited. The same read with --read-uncommitted takes no
    // shared lock, so it doesn't wait: it returns at once, with the uncommitted row, and says
    // so. (READ_COMMITTED_SNAPSHOT is off in sqlh_test, so READ COMMITTED reads take
    // locks; that it allows snapshots changes only runs that ask for one.)
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_blocked_read_fails_after_the_lock_timeout_unless_it_reads_uncommitted() {
        let (p, db) = target();
        let probe = Probe::create(&p, &db);
        let t = &probe.name;
        let _blocker = hold_a_write(&p, &db, t);

        let read = format!("SELECT COUNT(*) AS n FROM {t}");
        let started = Instant::now();
        let r = live(&p, &db, &["--lock-timeout", "2", "-Q", &read]);
        let waited = started.elapsed();
        assert_eq!(r.code, 1, "{}", r.stdout);
        assert!(
            r.stdout.contains("\n-- error 1222 (severity 16, state ")
                && r.stdout
                    .contains(", line 1): Lock request time out period exceeded.\n"),
            "{}",
            r.stdout
        );
        assert!(
            last_line(&r.stdout).starts_with("-- failed (exit 1): 1 error, first in batch 1"),
            "{}",
            r.stdout
        );
        assert!(
            waited >= Duration::from_millis(1900) && waited < Duration::from_secs(8),
            "the read waited {waited:?} for a 2 s lock timeout"
        );

        // In a file, the error is on the line of the statement, in the right batch.
        let dir = OwnScratch::new("lock_timeout_lines");
        let input = dir.0.join("blocked.sql");
        fs::write(
            &input,
            format!("SELECT 1 AS a\nGO\n-- waits here\nSELECT COUNT(*) AS n\nFROM {t}\nGO\nSELECT 2 AS b\n"),
        )
        .unwrap();
        let r = live(
            &p,
            &db,
            &[
                "--lock-timeout",
                "1",
                "--continue-on-error",
                "-i",
                input.to_str().unwrap(),
            ],
        );
        assert_eq!(r.code, 1, "{}", r.stdout);
        assert!(
            r.stdout.contains(
                "-- batch 2 (line 3)\n-- result 2\nn:int\n-- 0 rows so far (interrupted)\n-- error 1222 (severity 16, state "
            ) && r.stdout.contains(", line 4): Lock request time out period exceeded.\n"),
            "{}",
            r.stdout
        );
        // Later batches still run, with the session intact: an error 1222 doesn't roll the
        // wrapper transaction back.
        assert!(
            r.stdout
                .contains("-- batch 3 (line 7)\n-- result 3\nb:int\n2\n"),
            "{}",
            r.stdout
        );

        // The same read, dirty, with the default lock timeout: nothing to wait for.
        let started = Instant::now();
        let r = live(&p, &db, &["--read-uncommitted", "-Q", &read]);
        let elapsed = started.elapsed();
        assert_eq!(r.code, 0, "{}", r.stdout);
        assert!(
            r.stdout.starts_with(
                "-- note: reads were uncommitted (--read-uncommitted): rows may include \
                 uncommitted, duplicated or missing data\n-- result 1\nn:int\n1\n-- 1 row\n-- ok: "
            ),
            "{}",
            r.stdout
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "the dirty read took {elapsed:?}"
        );
    }

    // Decision 24: a --snapshot run reads the last committed rows past another session's open
    // write, with nothing to wait for and no note, since nothing it returns is uncommitted. What
    // a snapshot can't do fails with a note that names the setting. (tests/fixtures/sqlh_test.sql
    // lets sqlh_test take snapshots.)
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_snapshot_run_reads_the_last_committed_rows_past_a_write() {
        let (p, db) = target();
        let probe = Probe::create(&p, &db);
        let t = &probe.name;
        let _blocker = hold_a_write(&p, &db, t);
        let count = format!("SELECT COUNT(*) AS n FROM {t}");
        for sql in [
            count.clone(),
            format!("SET TRANSACTION ISOLATION LEVEL SNAPSHOT; {count}"),
        ] {
            let r = live(&p, &db, &["--snapshot", "--lock-timeout", "1", "-Q", &sql]);
            assert_eq!(r.code, 0, "{}", r.stdout);
            assert_eq!(
                before_status(&r.stdout),
                "-- result 1\nn:int\n0\n-- 1 row\n"
            );
        }
        // #temp work goes on as in any read-only run, but for DDL on a table that exists.
        let temp = format!("SELECT COUNT(*) AS n INTO #c FROM {t};\nSELECT n FROM #c");
        let r = live(&p, &db, &["--snapshot", "-Q", &temp]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        let indexed = "CREATE TABLE #c (n int);\nCREATE INDEX i ON #c (n)";
        let r = live(&p, &db, &["--snapshot", "-Q", indexed]);
        assert_eq!(r.code, 1, "{}", r.stdout);
        assert!(
            r.stdout.contains("-- error 3964 (severity 16, ")
                && r.stdout.contains(
                    "\n-- note: the run read under snapshot isolation (--snapshot, or the \
                     profile's snapshot = true); rerun with --snapshot=false, and without any \
                     SET TRANSACTION ISOLATION LEVEL SNAPSHOT in the SQL\n"
                ),
            "{}",
            r.stdout
        );
        let r = live(&p, &db, &["--snapshot=false", "-Q", indexed]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        // Another level in the SQL doesn't help: the transaction began as a snapshot, which is why
        // sqlh mcp's note sends 3964 to another profile. (3952 it does help, which no live test can
        // show: it takes a table in a database without snapshots, and these write only here.)
        let sql = format!("SET TRANSACTION ISOLATION LEVEL READ COMMITTED; {indexed}");
        let r = live(&p, &db, &["--snapshot", "-Q", &sql]);
        assert_eq!(r.code, 1, "{}", r.stdout);
        assert!(r.stdout.contains("-- error 3964 "), "{}", r.stdout);
    }

    // R117, R121: why the guard reads a SET list whole, a value in braces included.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_set_list_sets_each_of_its_options() {
        let (p, db) = target();
        for first in [
            "QUERY_GOVERNOR_COST_LIMIT .5",
            "CONTEXT_INFO {guid '6F9619FF-8B86-D011-B42D-00C04FC964FF'}",
        ] {
            let list = format!("SET {first}, LOCK_TIMEOUT 99999, DEADLOCK_PRIORITY HIGH");
            let r = live(&p, &db, &["-Q", &list]);
            assert_eq!(r.code, 5, "{}", r.stdout);
            let sql = format!(
                "{list}; SELECT lock_timeout, deadlock_priority FROM sys.dm_exec_sessions WHERE \
                 session_id = @@SPID"
            );
            let r = live(&p, &db, &["--allow-write", "-Q", &sql]);
            assert_eq!(r.code, 0, "{}", r.stdout);
            assert!(r.stdout.contains("\n99999\t5\n"), "{}", r.stdout);
        }
    }

    // Decision 24: what makes the guard refuse a quoted lock hint after any name (DESIGN.md §7).
    // Each shape holds an exclusive lock past its statement on the servers, and is refused in a
    // read-only run.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn quoted_lock_hints_hold_their_locks_wherever_the_guard_refuses_them() {
        let (p, db) = target();
        let probe = Probe::create(&p, &db);
        let t = &probe.name;
        for read in [
            format!("SELECT * FROM {t} ([XLOCK])"),
            format!("SELECT * FROM {t} (([XLOCK]))"),
            format!("SELECT * FROM {t} ([\u{200D}XLOCK])"),
            format!("SELECT * FROM {t} ([\u{218}XLOCK])"),
            format!("SELECT * FROM (SELECT 1 AS x) AS d, {t} ([XLOCK])"),
            format!("SELECT * FROM (VALUES (1)) AS v(x), {t} ([XLOCK])"),
            format!(
                "SELECT * FROM (SELECT 1 AS x) AS d JOIN (SELECT 1 AS x) AS e ON d.x = e.x, {t} \
                 ([XLOCK])"
            ),
            format!("SELECT * FROM (SELECT 1 AS x) AS d CROSS APPLY {t} ([XLOCK])"),
        ] {
            let r = live(&p, &db, &["-Q", &read]);
            assert_eq!(r.code, 5, "{read}: {}", r.stdout);
            assert!(
                r.stdout.starts_with("-- blocked: line 1: XLOCK holds "),
                "{read}: {}",
                r.stdout
            );
            let held = format!(
                "BEGIN TRAN;\n{read};\nSELECT COUNT(*) AS held FROM sys.dm_tran_locks WHERE \
                 request_session_id = @@SPID AND resource_database_id = DB_ID() AND request_mode \
                 IN ('X', 'IX') AND resource_associated_entity_id = OBJECT_ID(N'{t}');\nROLLBACK"
            );
            let r = live(&p, &db, &["--allow-write", "-Q", &held]);
            assert_eq!(r.code, 0, "{read}: {}", r.stdout);
            assert!(r.stdout.contains("\nheld:int\n1\n"), "{read}: {}", r.stdout);
        }
    }

    // sqlh's own SQL runs under the setting too: every command answers as it does without it.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_schema_commands_work_under_snapshot() {
        let (p, db) = target();
        let probe = Probe::create(&p, &db);
        let t = &probe.name;
        for command in [
            &["info"][..],
            &["dbs"],
            &["tables", "probe_%"],
            &["describe", t],
            &["find", "probe_%"],
            &["def", "sys.sp_help"],
            &["deps", t],
            &["activity"],
            &["errorlog", "--max-rows", "1"],
        ] {
            let mut args = vec!["--snapshot"];
            args.extend(command);
            let r = live(&p, &db, &args);
            assert_eq!(r.code, 0, "{command:?}: {}", r.stdout);
            assert!(!r.stdout.contains("-- error"), "{command:?}: {}", r.stdout);
        }
    }

    // The note counts against --max-output like any note: the same rows, the same cap, fewer
    // rows fit when the run read uncommitted, and the cap still holds. `--exact-count` keeps the
    // two runs' closing lines alike: the 250 ms count promises no number of rows, and a run whose
    // count stopped (at 300 of 1,000 on a server just started, 2026-11-07, and now and then under
    // a full parallel run before) has a line more, and room for fewer rows.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_read_uncommitted_note_counts_against_the_output_cap() {
        let (p, db) = target();
        // 51 bytes a row.
        let sql = "SELECT TOP 1000 REPLICATE('x', 50) AS c FROM sys.all_objects";
        let shown = |r: &Run| r.stdout.lines().filter(|l| l.starts_with("xxxx")).count();
        let clean = live(
            &p,
            &db,
            &[
                "--max-output",
                "4096",
                "--max-rows",
                "0",
                "--exact-count",
                "-Q",
                sql,
            ],
        );
        let dirty = live(
            &p,
            &db,
            &[
                "--max-output",
                "4096",
                "--max-rows",
                "0",
                "--exact-count",
                "--read-uncommitted",
                "-Q",
                sql,
            ],
        );
        for r in [&clean, &dirty] {
            assert_eq!(r.code, 0, "{}", r.stdout);
            assert!(response_bytes(r) <= 4096, "{} bytes", response_bytes(r));
            assert!(
                r.stdout.contains("rows shown (--max-output)"),
                "{}",
                r.stdout
            );
        }
        assert!(
            dirty.stdout.starts_with("-- note: reads were uncommitted"),
            "{}",
            dirty.stdout
        );
        let note_bytes = dirty.stdout.lines().next().unwrap().len() + 1;
        let (clean_rows, dirty_rows) = (shown(&clean), shown(&dirty));
        assert!(
            dirty_rows < clean_rows && (clean_rows - dirty_rows) * 51 >= note_bytes - 51,
            "{clean_rows} rows fit without the note and {dirty_rows} with it ({note_bytes} bytes)"
        );
    }

    // Decision 30(a), on real reads: each form the note names reads past another session's open
    // insert (the row it returns is uncommitted), which is what makes the note true. An alias
    // named nolock looks the same and reads committed: it waits, fails, and gets no note.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn sql_that_reads_uncommitted_reads_past_a_write_and_says_so() {
        let (p, db) = target();
        let probe = Probe::create(&p, &db);
        let t = &probe.name;
        let _blocker = hold_a_write(&p, &db, t);
        let count = format!("SELECT COUNT(*) AS n FROM {t}");
        let set = "SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED";
        let note = |sources: &str| {
            format!(
                "-- note: some reads were uncommitted ({sources} in the SQL): rows may include \
                 uncommitted, duplicated or missing data\n"
            )
        };
        let row = "-- result 1\nn:int\n1\n-- 1 row\n";
        for (sql, source, flags) in [
            (format!("{count} WITH (NOLOCK)"), "NOLOCK", &[][..]),
            (format!("{count} (NOLOCK)"), "NOLOCK", &[]),
            (format!("{count} ([NOLOCK])"), "NOLOCK", &[]),
            (format!("{count} AS a (NOLOCK)"), "NOLOCK", &[]),
            (format!("{count} a (nolock)"), "NOLOCK", &[]),
            (
                format!("{count} WITH (READUNCOMMITTED)"),
                "READUNCOMMITTED",
                &[],
            ),
            (format!("{count} (READUNCOMMITTED)"), "READUNCOMMITTED", &[]),
            (format!("{set}; {count}"), set, &[]),
            (
                format!("SET TRAN ISOLATION LEVEL READ UNCOMMITTED; {count}"),
                set,
                &[],
            ),
            (
                format!("{count} WITH (NOLOCK)"),
                "NOLOCK",
                &["--allow-write"],
            ),
        ] {
            let mut args = vec!["--lock-timeout", "2"];
            args.extend(flags);
            args.extend(["-Q", &sql]);
            let r = live(&p, &db, &args);
            assert_eq!(r.code, 0, "{sql}: {}", r.stdout);
            assert_eq!(
                r.stdout
                    .strip_suffix(&format!("{}\n", last_line(&r.stdout))),
                Some(format!("{}{row}", note(source)).as_str()),
                "{sql}"
            );
        }

        for sql in [format!("{count} nolock"), format!("{count} AS nolock")] {
            let r = live(&p, &db, &["--lock-timeout", "1", "-Q", &sql]);
            assert_eq!(r.code, 1, "{sql}: {}", r.stdout);
            assert!(r.stdout.contains("\n-- error 1222 "), "{sql}: {}", r.stdout);
            assert!(!r.stdout.contains("uncommitted"), "{sql}: {}", r.stdout);
        }

        let sql = format!("{count} WITH (NOLOCK)");
        let r = live(&p, &db, &["--format", "json", "-Q", &sql]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        let doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("a json document");
        assert_eq!(
            doc["notes"],
            serde_json::json!([note("NOLOCK").trim_start_matches("-- note: ").trim_end()])
        );
        assert_eq!(
            doc["batches"][0]["events"][0]["rows"][0],
            serde_json::json!([1])
        );
        let r = live(&p, &db, &["--format", "csv", "-Q", &sql]);
        assert_eq!(r.code, 0, "{}", r.stderr);
        assert!(r.stderr.starts_with(&note("NOLOCK")), "{}", r.stderr);
        assert!(!r.stdout.contains("uncommitted"), "{}", r.stdout);

        // The setting's note alone, and --check's alone.
        let r = live(&p, &db, &["--read-uncommitted", "-Q", &sql]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        assert!(
            r.stdout.starts_with(
                "-- note: reads were uncommitted (--read-uncommitted): rows may include \
                 uncommitted, duplicated or missing data\n-- result 1\n"
            ),
            "{}",
            r.stdout
        );
        assert_eq!(r.stdout.matches("uncommitted (").count(), 1, "{}", r.stdout);
        let r = live(&p, &db, &["--check", "-Q", &sql]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        assert!(!r.stdout.contains("uncommitted"), "{}", r.stdout);
    }

    // The hints the servers take that the note used to miss, and a FROM that isn't a table list's.
    // `TRIM` is SQL Server 2017's: on 2016 the second case is the server's error, with no note.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_note_goes_by_what_the_servers_take_as_a_hint() {
        let (p, db) = target();
        const NOTE: &str = "-- note: some reads were uncommitted";
        for sql in [
            "SELECT 1 AS x FROM sys.objects ([NOLOCK ]) WHERE 1 = 0",
            "CREATE TABLE #t (a int); SELECT a FROM tempdb..#t (NOLOCK)",
            "CREATE TABLE #t (a int); SELECT a FROM tempdb.dbo.#t x (NOLOCK)",
            "CREATE TABLE #t (a int); SELECT a FROM #t (NOLOCK\u{A0})",
            "SELECT 1FROM sys.objects (NOLOCK) WHERE 1 = 0",
        ] {
            let r = live(&p, &db, &["-Q", sql]);
            assert_eq!(r.code, 0, "{sql}\n{}{}", r.stdout, r.stderr);
            assert!(r.stdout.starts_with(NOTE), "{sql}\n{}", r.stdout);
        }
        for sql in [
            "CREATE TABLE #t (a int, nolock int); SELECT a FROM #t",
            "CREATE TABLE #t (a int, nolock int); SELECT TRIM(CHAR(32) FROM UPPER(nolock)) FROM #t",
        ] {
            let r = live(&p, &db, &["-Q", sql]);
            assert!(!r.stdout.contains(NOTE), "{sql}\n{}", r.stdout);
        }
    }

    // The guard's lexer against the servers, the same check that gave its tables (DESIGN.md §7,
    // `guard::is_space`, `guard::is_currency`), on the characters in the tables and their
    // neighbours. Only `sys.dm_exec_describe_first_result_set` parses these, so nothing runs.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_servers_read_the_guards_characters_as_it_does() {
        let (p, db) = target();
        let spaces: Vec<u32> = (0..=0x20)
            .chain([0x85, 0xA0, 0x1680])
            .chain(0x2000..=0x200B)
            .chain([0x2028, 0x2029, 0x202F, 0x205F, 0x3000])
            .collect();
        let currency: Vec<u32> = [0x5C, 0xA2, 0xA3, 0xA4, 0xA5, 0x9F2, 0x9F3, 0xE3F, 0x17DB]
            .into_iter()
            .chain(0x20A0..=0x20B1)
            .chain([0xFDFC, 0xFE69, 0xFF04, 0xFFE0, 0xFFE1, 0xFFE5, 0xFFE6])
            .collect();
        let others = [
            0x7F, 0x80, 0x84, 0x86, 0x9F, 0xA1, 0xA6, 0xAD, 0x167F, 0x1681, 0x17DA, 0x17DC, 0x180E,
            0x1FFF, 0x200C, 0x200D, 0x200E, 0x2027, 0x202A, 0x202E, 0x2030, 0x205E, 0x2060, 0x209F,
            0x20B2, 0x20BF, 0x2FFF, 0x3001, 0xFDFB, 0xFE68, 0xFEFF, 0xFF03, 0xFF05, 0xFFE2, 0xFFE4,
        ];
        let probed: Vec<String> = spaces
            .iter()
            .chain(&currency)
            .chain(&others)
            .map(u32::to_string)
            .collect();
        let hits = |shape: &str, wanted: &str| -> Vec<u32> {
            let sql = format!(
                "SELECT i FROM (VALUES ({})) AS p (i) CROSS APPLY (SELECT TOP (1) \
                 system_type_name AS t FROM sys.dm_exec_describe_first_result_set({shape}, NULL, \
                 0)) AS d WHERE d.t = '{wanted}' ORDER BY i",
                probed.join("),(")
            );
            let r = live(&p, &db, &["--format", "csv", "--max-rows", "0", "-Q", &sql]);
            assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
            r.stdout
                .lines()
                .skip(1)
                .map(|line| line.parse().expect("a number"))
                .collect()
        };
        assert_eq!(hits("N'SELECT 1' + NCHAR(i) + N'AS x'", "int"), spaces);
        assert_eq!(hits("N'SELECT ' + NCHAR(i) + N'1 AS x'", "money"), currency);

        // What makes a statement of the keyword after a number (no error from the parse), and what
        // the number takes for itself: an `E` for its exponent, a `.`, what is hex.
        for (shape, parses) in [
            // Garbage after the character tells a comment that ended from one that went on: a
            // statement after it would parse either way.
            ("SELECT 1 --c\r)))", false),
            ("SELECT 1 --c\n)))", false),
            ("SELECT 1 --c\u{2028})))", true),
            ("SELECT 1 --c\u{2029})))", true),
            ("SELECT 1 --c\u{85})))", true),
            // A sign after an exponent or a currency sign is the literal's, digit or none, so
            // `--` right after it is no comment, and a `--` after that one is.
            ("SELECT 1e-- )))", false),
            ("SELECT 1.e-- )))", false),
            ("SELECT .5e-- )))", false),
            ("SELECT 1e+-- )))", true),
            ("SELECT 1e--- )))", true),
            ("SELECT 1e -- )))", true),
            ("SELECT 0x-- )))", true),
            ("SELECT $-- )))", false),
            ("SELECT $ -- )))", false),
            ("SELECT $   -- )))", false),
            ("SELECT \\-- )))", false),
            ("SELECT \u{A3}-- )))", false),
            ("SELECT $+-- )))", true),
            ("SELECT $--- )))", true),
            ("SELECT $ --- )))", true),
            ("SELECT $ /*c*/ -- )))", true),
            ("SELECT 1DELETE #t", true),
            ("SELECT 1.DELETE #t", true),
            ("SELECT 1eDELETE #t", true),
            ("SELECT 1e5DELETE #t", true),
            ("SELECT 1E+5DELETE #t", true),
            ("SELECT .5DELETE #t", true),
            ("SELECT 0xINSERT #t VALUES (1)", true),
            ("SELECT $1DELETE #t", true),
            ("SELECT $.5DELETE #t", true),
            ("SELECT $-1.5DELETE #t", true),
            ("SELECT $ 1DELETE #t", true),
            ("SELECT $  +1DELETE #t", true),
            ("SELECT $ DELETE #t", true),
            ("SELECT \\1DELETE #t", true),
            ("SELECT $1EXEC sp_who", true),
            ("SELECT 1EXEC sp_who", false),
            ("SELECT 0x1EXEC sp_who", false),
            ("SELECT $+\t1EXEC sp_who", false),
            ("SELECT $\t1EXEC sp_who", false),
        ] {
            let sql = format!(
                "SELECT COUNT(*) AS syntax_errors FROM \
                 sys.dm_exec_describe_first_result_set(N'{shape}', NULL, 0) WHERE error_number \
                 IN (102, 156)"
            );
            let r = live(&p, &db, &["--format", "csv", "-Q", &sql]);
            assert_eq!(r.code, 0, "{shape:?}: {}{}", r.stdout, r.stderr);
            let expected = if parses { "0" } else { "1" };
            assert_eq!(r.stdout.lines().nth(1), Some(expected), "{shape:?}");
        }
    }

    include!("../src/guard_ignored.rs");

    // `IGNORED_IN_A_WORD` against the servers, which is what makes `SET NOEXEC` so spelled a
    // refusal and not a real run under --check, and every word they compare by collation with it.
    // The letters they read as others', and what stays exact, go with it (DESIGN.md §7).
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_servers_ignore_what_the_guard_ignores() {
        let (p, db) = target();
        let sql = "WITH d AS (SELECT n FROM (VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9),(10),\
                   (11),(12),(13),(14),(15)) AS v (n)), nums AS (SELECT a.n + 16 * b.n + 256 * c.n \
                   + 4096 * e.n AS i FROM d AS a, d AS b, d AS c, d AS e) SELECT i FROM nums WHERE \
                   i NOT BETWEEN 55296 AND 57343 AND NOT EXISTS (SELECT 1 FROM \
                   sys.dm_exec_describe_first_result_set(N'SET NOEXE' + NCHAR(i) + N'C OFF; SELECT \
                   1 AS x', NULL, 0) AS r WHERE r.error_number IS NOT NULL) ORDER BY i";
        let r = live(&p, &db, &["--format", "csv", "--max-rows", "0", "-Q", sql]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        let parsed: Vec<u32> = r
            .stdout
            .lines()
            .skip(1)
            .map(|line| line.parse().expect("a number"))
            .collect();
        let table: Vec<u32> = IGNORED_IN_A_WORD
            .iter()
            .flat_map(|&(from, to)| u32::from(from)..=u32::from(to))
            .collect();
        assert_eq!(parsed, table);

        // A row's statement follows a `SELECT`, so that it can't be read as a procedure call.
        for (statement, parses) in [
            ("SET \u{274}OEXEC OFF", true),
            ("SET N\u{153}XEC OFF", true),
            ("SET XACT_A\u{299}ORT ON", true),
            ("SET S\u{29C}OWPLAN_XML ON", true),
            ("SET AUTOP\u{26A}LOT ON", true),
            ("SET \u{FF2E}OEXEC OFF", false),
            ("SET \u{207F}OEXEC OFF", false),
            ("SET NOEXEC\u{301} OFF", false),
            ("DISABLE\u{218} TRIGGER t ON DATABASE", true),
            ("D\u{26A}SABLE TRIGGER t ON DATABASE", true),
            ("ENABLE\u{218} TRIGGER t ON DATABASE", true),
            ("RECEIVE\u{218} * FROM q", true),
            ("\u{280}ECEIVE * FROM q", true),
            (
                "MERGE\u{218} t USING s ON 1=1 WHEN MATCHED THEN DELETE;",
                true,
            ),
            ("SELECT NEXT\u{218} VALUE FOR s", true),
            ("SELECT \u{274}EXT VALUE FOR s", true),
            ("SELECT NEXT VA\u{29F}UE FOR s", true),
            (
                "OPEN SYMMETRIC\u{218} KEY k DECRYPTION BY PASSWORD=''x''",
                true,
            ),
            ("OPEN MASTER\u{218} KEY DECRYPTION BY PASSWORD=''x''", true),
            ("OPEN MA\u{FB06}ER KEY DECRYPTION BY PASSWORD=''x''", true),
            ("ADD SIGNATURE\u{218} TO p BY CERTIFICATE c", true),
            ("ADD COUNTER\u{218} SIGNATURE TO p BY CERTIFICATE c", true),
            // Reserved words, and the rest of what the guard reads exactly.
            ("COMMIT\u{218}", false),
            ("COMMIT\u{200D}", false),
            ("DELETE\u{218} t", false),
            ("DELETE\u{200D} t", false),
            ("DROP\u{218} TABLE t", false),
            ("EXEC\u{218} sp_who", false),
            ("KILL\u{218} 1", false),
            ("BEGIN TRAN\u{218}", false),
            ("SET\u{218} NOCOUNT ON", false),
            (
                "OPEN SYMMETRIC KEY\u{218} k DECRYPTION BY PASSWORD=''x''",
                false,
            ),
            ("OPEN MASTER KEY\u{218} DECRYPTION BY PASSWORD=''x''", false),
            ("SET IDENTITY_INSERT\u{218} t ON", false),
            ("SET STATISTICS\u{218} IO ON", false),
            (
                "SET TRANSACTION ISOLATION LEVEL READ\u{218} UNCOMMITTED",
                false,
            ),
            ("ADD\u{218} SIGNATURE TO p BY CERTIFICATE c", false),
            ("SELECT DISTINCT\u{218} 1 AS a", false),
        ] {
            let sql = format!(
                "SELECT COUNT(*) AS syntax_errors FROM \
                 sys.dm_exec_describe_first_result_set(N'SELECT 1 AS a; {statement}', NULL, 0) \
                 WHERE error_number IN (102, 156, 195)"
            );
            let r = live(&p, &db, &["--format", "csv", "-Q", &sql]);
            assert_eq!(r.code, 0, "{statement:?}: {}{}", r.stdout, r.stderr);
            let expected = if parses { "0" } else { "1" };
            assert_eq!(r.stdout.lines().nth(1), Some(expected), "{statement:?}");
        }

        // A name longer than an identifier can be stops its batch whatever it would have read
        // as, which is why the comparison need not read one (`guard::NAME_MAX_BYTES`).
        for (word, too_long) in [("122", false), ("123", true)] {
            let sql = format!(
                "SELECT COUNT(*) AS too_long FROM sys.dm_exec_describe_first_result_set(N'SET \
                 NOEXEC' + REPLICATE(NCHAR(536), {word}) + N' OFF; SELECT 1 AS x', NULL, 0) WHERE \
                 error_number = 103"
            );
            let r = live(&p, &db, &["--format", "csv", "-Q", &sql]);
            assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
            let expected = if too_long { "1" } else { "0" };
            assert_eq!(r.stdout.lines().nth(1), Some(expected), "{word}");
        }
    }

    // What the servers read a repeat mark as (`guard::is_repeat_mark`, DESIGN.md §7): the whole BMP
    // in the second of two letters, where the marks are all that isn't the letter or its small
    // capital, and what they do on either side of what is ignored. Only
    // `sys.dm_exec_describe_first_result_set` parses these, so nothing runs.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_servers_read_a_repeat_mark_as_the_letter_before_it() {
        let (p, db) = target();
        const MARKS: [u32; 8] = [
            0x651, 0x3031, 0x309D, 0x30FC, 0x30FD, 0xFE7C, 0xFE7D, 0xFF70,
        ];
        const SYNTAX: &str = "102, 103, 105, 156, 195, 319, 321, 1018";
        for (before, after, letters, a_pair) in [
            ("SET SHOWPLAN_AL", " ON", &[0x4C, 0x6C, 0x29F][..], true),
            (
                "OPEN SYM",
                "ETRIC KEY k DECRYPTION BY PASSWORD=''x''",
                &[0x4D, 0x6D][..],
                true,
            ),
            (
                "SET TRANSACTION ISOLATION LEVEL READ UNCOM",
                "ITTED",
                &[0x4D, 0x6D][..],
                true,
            ),
            (
                "SET TRANSACTION ISOLATION LEVEL READ UNCOMMIT",
                "ED",
                &[0x54, 0x74][..],
                true,
            ),
            ("SET NOEXE", " OFF", &[0x43, 0x63][..], false),
        ] {
            let sql = format!(
                "WITH d AS (SELECT n FROM (VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9),(10),\
                 (11),(12),(13),(14),(15)) AS v (n)), nums AS (SELECT a.n + 16 * b.n + 256 * c.n \
                 + 4096 * e.n AS i FROM d AS a, d AS b, d AS c, d AS e) SELECT i FROM nums WHERE \
                 i NOT BETWEEN 55296 AND 57343 AND NOT EXISTS (SELECT 1 FROM \
                 sys.dm_exec_describe_first_result_set(N'{before}' + NCHAR(i) + N'{after}', NULL, \
                 0) AS r WHERE r.error_number IN ({SYNTAX})) ORDER BY i"
            );
            let r = live(&p, &db, &["--format", "csv", "--max-rows", "0", "-Q", &sql]);
            assert_eq!(r.code, 0, "{before}: {}{}", r.stdout, r.stderr);
            let parsed: Vec<u32> = r
                .stdout
                .lines()
                .skip(1)
                .map(|line| line.parse().expect("a number"))
                .collect();
            let mut expected = letters.to_vec();
            if a_pair {
                expected.extend(MARKS);
            }
            expected.sort_unstable();
            assert_eq!(parsed, expected, "{before}");
        }

        // How many of the marks give a syntax error, one row for each statement in order; `~` is
        // where the mark goes.
        let rows: &[(&str, bool)] = &[
            ("SET SHOWPLAN_AL\u{200D}~ ON", true),
            ("SET SHOWPLAN_AL\u{218}~ ON", true),
            ("SET SHOWPLAN_AL~\u{200D} ON", true),
            ("SET SHOWPLAN_A\u{29F}~ ON", true),
            ("SET S\u{29C}OWPLAN_AL~ ON", true),
            ("SET SHOWPLAN_AL~~ ON", false),
            ("SET SHOWPLAN_ALL~ ON", false),
            ("SET SHOWPLAN_AL~L ON", false),
            (
                "OPEN SYM\u{200D}~ETRIC KEY k DECRYPTION BY PASSWORD=''x''",
                true,
            ),
            (
                "OPEN SYM~\u{218}ETRIC KEY k DECRYPTION BY PASSWORD=''x''",
                true,
            ),
            ("OPEN SY~METRIC KEY k DECRYPTION BY PASSWORD=''x''", false),
            ("OPEN MA\u{FB06}~ER KEY DECRYPTION BY PASSWORD=''x''", false),
            ("SET ~NOEXEC OFF", false),
            ("SET \u{200D}~NOEXEC OFF", false),
            ("SET NOEXEC~ OFF", false),
            (
                "SELECT 1 AS a FROM sys.objects WITH (READUNCOM~ITTED)",
                true,
            ),
            ("SELECT 1 AS a FROM sys.objects (READUNCOMMIT~ED)", true),
            ("SELECT 1 AS a FROM sys.objects ([READUNCOM~ITTED])", true),
            // Reserved words stay exact, which is what lets the guard read them so.
            ("SELECT 1 AS a; COM~IT", false),
            ("SELECT 1 AS a; ROL~BACK", false),
            ("SELECT 1 AS a; KIL~ 1", false),
            ("SELECT 1 AS a; DBC~ TRACESTATUS", false),
            ("SELECT 1 AS a; AD~ SIGNATURE TO p BY CERTIFICATE c", false),
            // Hints after NOLOCK aren't reserved.
            (
                "SELECT 1 AS a FROM sys.objects WITH (NOLOCK FORCESE~K)",
                true,
            ),
            (
                "SELECT 1 AS a FROM sys.objects WITH (NOLOCK KE~PIDENTITY)",
                true,
            ),
        ];
        // SQL Server 2019's statement: a mark reads as the word wherever the word reads.
        let classification = [
            "SELECT 1 AS a; ADD SENSITIVITY CLASSIFICATION TO t.c WITH (LABEL=''a'')",
            "SELECT 1 AS a; ADD SENSITIVITY CLAS~IFICATION TO t.c WITH (LABEL=''a'')",
        ];
        let statements: Vec<&str> = rows.iter().map(|row| row.0).chain(classification).collect();
        let values: Vec<String> = (1..)
            .zip(&statements)
            .map(|(id, statement)| format!("({id}, N'{statement}')"))
            .collect();
        let marks: Vec<String> = MARKS.iter().map(u32::to_string).collect();
        let sql = format!(
            "SELECT s.id, COUNT(x.err) AS errors FROM (VALUES {}) AS s (id, shape) CROSS JOIN \
             (VALUES ({})) AS m (i) OUTER APPLY (SELECT TOP (1) r.error_number AS err FROM \
             sys.dm_exec_describe_first_result_set(REPLACE(s.shape, N'~', NCHAR(m.i)), NULL, 0) \
             AS r WHERE r.error_number IN ({SYNTAX})) AS x GROUP BY s.id ORDER BY s.id",
            values.join(", "),
            marks.join("), (")
        );
        let r = live(&p, &db, &["--format", "csv", "--max-rows", "0", "-Q", &sql]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        let errors: Vec<&str> = r
            .stdout
            .lines()
            .filter(|line| line.contains(',') && !line.starts_with("id,"))
            .filter_map(|line| line.split(',').nth(1))
            .collect();
        assert_eq!(errors.len(), statements.len(), "{}", r.stdout);
        for ((statement, expected), errors) in rows.iter().zip(&errors) {
            let wanted = if *expected { "0" } else { "8" };
            assert_eq!(*errors, wanted, "{statement:?}");
        }
        let (plain, marked) = (errors[rows.len()], errors[rows.len() + 1]);
        assert_eq!(plain, marked, "{classification:?}");
    }

    // What the guard's refusal of `AI_GENERATE_EMBEDDINGS` goes by (decision 55, DESIGN.md §7).
    // U6 (upstream-issues.md): SQL Server stores bytes that aren't UTF-8 in a UTF-8 collation's
    // `varchar` as given, and mssql-tds 0.4.0 panicked decoding a short one (exit 10, an
    // internal error, reproduced 2026-12-02); `varchar(max)` went through sqlh's own cutter,
    // which replaced them. Both now read U+FFFD. UTF-8 collations came with SQL Server 2019 (15),
    // so 2016 answers error 448, an invalid collation.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn malformed_utf8_in_a_utf8_collation_reads_as_a_replacement_character() {
        let (p, db) = target();
        let server = Live::server(&p, &db);
        let sql = "CREATE TABLE #t (a varchar(10) COLLATE Latin1_General_100_CI_AS_SC_UTF8, \
                   m varchar(max) COLLATE Latin1_General_100_CI_AS_SC_UTF8);\n\
                   INSERT #t VALUES (0x41FF42, 0x41FF42);\n\
                   SELECT a, m FROM #t;";
        let r = live(&p, &db, &["-Q", sql]);
        if server_major(&*server) >= 15 {
            assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
            assert!(
                r.stdout
                    .contains("a:varchar(10)\tm:varchar(max)\nA\u{fffd}B\tA\u{fffd}B\n"),
                "{}",
                r.stdout
            );
        } else {
            assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
            assert!(r.stdout.contains("-- error 448 "), "{}", r.stdout);
        }
    }

    // mssql-tds 0.4.0 decoded a collation whose LCID was missing from its table as Windows-1252,
    // so 0.2.1 showed Hungarian_Technical's `ő` (0xF5 in code page 1250) as `õ` and
    // Japanese_Unicode's text as mojibake, short values and `varchar(max)` alike, on 2025 and
    // 2016 (2026-12-05). 0.5.0 resolves the code page from the sort ID and LCID first
    // (driver-0.5.0.md, Collations).
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn collations_beyond_the_old_lcid_table_read_in_their_own_code_page() {
        let (p, db) = target();
        let sql = "SELECT CAST(N'ő' COLLATE Hungarian_Technical_CI_AS AS varchar(10)) AS hu, \
                   CAST(REPLICATE(CAST(N'ő' COLLATE Hungarian_Technical_CI_AS AS varchar(max)), \
                   3) AS varchar(max)) AS hu_max, \
                   CAST(N'日本' COLLATE Japanese_Unicode_CI_AS AS varchar(10)) AS ja, \
                   CAST(N'日本' COLLATE Japanese_Unicode_CI_AS AS varchar(max)) AS ja_max";
        let r = live(&p, &db, &["-Q", sql]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(
            r.stdout.contains(
                "hu:varchar(10)\thu_max:varchar(max)\tja:varchar(10)\tja_max:varchar(max)\n\
                 ő\tőőő\t日本\t日本\n"
            ),
            "{}",
            r.stdout
        );
    }

    // These are only compiled, and no model of this name exists, so nothing can leave the server:
    // error 15151 is the function, as far as can be seen without a model. Older servers have no
    // such function, and each row states what they answer.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_servers_read_ai_generate_embeddings_as_the_guard_does() {
        let (p, db) = target();
        const CALL: &str = "(N''x'' USE MODEL no_such_model_sqlh)";
        const NAME: &str = "AI_GENERATE_EMBEDDINGS";
        let server = Live::server(&p, &db);
        let has_it = server_major(&*server) >= 17;
        let call = |name: &str| format!("SELECT {name}{CALL}");
        // The statement; its first error where the function exists, and on an older server.
        let mut rows: Vec<(String, &str, &str)> = [
            // What the guard refuses, and the only spellings that reach the function.
            call(NAME),
            call("ai_generate_embeddings"),
            call("Ai_GeNeRaTe_EmBeDdInGs"),
            call("AI_GENERATE_EMBEDDINGS /*c*/ "),
            call("AI_GENERATE_EMBEDDINGS --c\n"),
            call("AI_GENERATE_EMBEDDINGS\r\n\t"),
            call("AI_GENERATE_EMBEDDINGS\u{A0}"),
            call("AI_GENERATE_EMBEDDINGS\u{3000}"),
            call("-AI_GENERATE_EMBEDDINGS"),
            call("~AI_GENERATE_EMBEDDINGS"),
            format!("IF 1=0 {}", call(NAME)),
        ]
        .into_iter()
        .map(|shape| (shape, "15151", "156"))
        .collect();
        rows.push((
            "SELECT AI_GENERATE_EMBEDDINGS(N''x'', no_such_model_sqlh)".to_owned(),
            "15151",
            "195",
        ));
        // What the guard reads as another name. A quoted name isn't a function's without a schema,
        // and a schema makes it a user's.
        for name in [
            "[AI_GENERATE_EMBEDDINGS]",
            "\"AI_GENERATE_EMBEDDINGS\"",
            "\u{200D}AI_GENERATE_EMBEDDINGS",
        ] {
            rows.push((call(name), "102", "102"));
        }
        for name in [
            "sys.AI_GENERATE_EMBEDDINGS",
            "dbo.AI_GENERATE_EMBEDDINGS",
            "[sys].[AI_GENERATE_EMBEDDINGS]",
        ] {
            rows.push((call(name), "156", "156"));
        }
        rows.push((
            "SELECT sys.AI_GENERATE_EMBEDDINGS(N''x'', no_such_model_sqlh)".to_owned(),
            "4121",
            "4121",
        ));
        // The servers don't read this word by a collation, though they do read `SEND` by one.
        for name in [
            "AI_GENERATE_EMBEDDINGS\u{218}",
            "AI_GENERATE\u{218}_EMBEDDINGS",
            "AI_GENE\u{200D}RATE_EMBEDDINGS",
            "AI_GENERATE_EMBED\u{FEFF}DINGS",
            "\u{218}AI_GENERATE_EMBEDDINGS",
            "A\u{26A}_GENERATE_EMBEDDINGS",
            "AI_\u{262}ENERATE_EMBEDDINGS",
            "AI_GE\u{274}ERATE_EMBEDDINGS",
            "AI_GENE\u{280}ATE_EMBEDDINGS",
            "AI_GENERATE_EM\u{299}EDDINGS",
            "AI_GENERATE_EMBED\u{3031}INGS",
            "AI_GENERATE_EMBED\u{30FC}INGS",
            "AI_GENERATE_EMBED\u{651}INGS",
            "\u{FF21}I_GENERATE_EMBEDDINGS",
            "AI_GENERATE\u{301}_EMBEDDINGS",
            "AI_G\u{C9}NERATE_EMBEDDINGS",
        ] {
            rows.push((call(name), "195", "156"));
        }
        // A name like any other, which is what the refusal costs (and `[...]` gets back).
        for shape in [
            "SELECT 1 AS AI_GENERATE_EMBEDDINGS",
            "SELECT 1 AI_GENERATE_EMBEDDINGS",
            "SELECT AI_GENERATE_EMBEDDINGS = 1",
            "SELECT AI_GENERATE_EMBEDDINGS.name FROM sys.objects AS AI_GENERATE_EMBEDDINGS",
            "WITH AI_GENERATE_EMBEDDINGS AS (SELECT 1 AS a) SELECT a FROM AI_GENERATE_EMBEDDINGS",
            "SELECT a FROM (SELECT 1 AS a) AS AI_GENERATE_EMBEDDINGS",
        ] {
            rows.push((shape.to_owned(), "", ""));
        }
        for (shape, here, older) in &rows {
            let sql = format!(
                "SELECT error_number FROM sys.dm_exec_describe_first_result_set(N'{shape}', NULL, \
                 0) AS r WHERE r.error_number <> 11501"
            );
            let r = live(&p, &db, &["--format", "csv", "-Q", &sql]);
            assert_eq!(r.code, 0, "{shape:?}: {}{}", r.stdout, r.stderr);
            let expected = if has_it { here } else { older };
            assert_eq!(
                r.stdout.lines().nth(1).unwrap_or(""),
                *expected,
                "{shape:?}: {}",
                r.stdout
            );
        }

        // `--allow-write` lifts it, and the server answers for itself.
        let r = server.write("SELECT AI_GENERATE_EMBEDDINGS(N'x' USE MODEL no_such_model_sqlh)");
        assert_eq!(r.code, 1, "{}", r.stdout);
        let error = if has_it { "error 15151" } else { "error 156" };
        assert!(r.stdout.contains(error), "{}", r.stdout);

        // The refusal's advice runs, and sqlh's own SQL shows the word.
        let r = live(
            &p,
            &db,
            &[
                "--format",
                "csv",
                "-Q",
                "CREATE TABLE #t ([AI_GENERATE_EMBEDDINGS] int); INSERT #t VALUES (7); \
                 SELECT [AI_GENERATE_EMBEDDINGS] AS a FROM #t",
            ],
        );
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert_eq!(r.stdout.lines().nth(1), Some("7"), "{}", r.stdout);
        let mut objects = Objects::new(&p, &db);
        let table = objects.name("embeddings");
        objects.make(
            &format!("CREATE TABLE {table} ([AI_GENERATE_EMBEDDINGS] int)"),
            format!("DROP TABLE IF EXISTS {table}"),
        );
        let view = objects.name("embeddings_v");
        objects.make(
            &format!(
                "CREATE VIEW {view} AS SELECT [AI_GENERATE_EMBEDDINGS] AS a \
                 /* AI_GENERATE_EMBEDDINGS(N'x' USE MODEL m) */ FROM {table}"
            ),
            format!("DROP VIEW IF EXISTS {view}"),
        );
        for command in [
            &["describe", table.as_str()][..],
            &["def", view.as_str()],
            &["find", NAME],
        ] {
            let r = live(&p, &db, command);
            assert_eq!(r.code, 0, "{command:?}: {}{}", r.stdout, r.stderr);
            assert!(r.stdout.contains(NAME), "{command:?}: {}", r.stdout);
        }
        let r = live(&p, &db, &["deps", view.as_str()]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    }

    // The names decision 56's refusal goes by (DESIGN.md §7), resolved with `OBJECT_ID` alone, so
    // the function is never called. SQL Server 2016 has no such function.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_servers_resolve_the_function_that_reads_a_url_by_the_names_the_guard_goes_by() {
        let (p, db) = target();
        let server = Live::server(&p, &db);
        let has_it = server_major(&*server) >= 16;
        let full_width: String = "fn_ledger_retrieve_digests_from_url"
            .chars()
            .filter_map(|c| char::from_u32(c as u32 + 0xFEE0))
            .collect();
        for (name, resolves) in [
            ("sys.fn_ledger_retrieve_digests_from_url".to_owned(), true),
            ("fn_ledger_retrieve_digests_from_url".into(), true),
            ("master..fn_ledger_retrieve_digests_from_url".into(), true),
            ("SYS.FN_LEDGER_RETRIEVE_DIGESTS_FROM_URL".into(), true),
            (
                "sys.fn_ledger\u{200D}_retrieve_digests_from_url".into(),
                true,
            ),
            ("sys.fn_ledger_retr\u{26A}eve_digests_from_url".into(), true),
            ("sys.fn_ledger_retrieve_dige\u{FB06}s_from_url".into(), true),
            (format!("sys.{full_width}"), true),
            ("dbo.fn_ledger_retrieve_digests_from_url".into(), false),
        ] {
            let sql = format!(
                "SELECT CASE WHEN OBJECT_ID(N'{name}') IS NULL THEN 0 ELSE 1 END AS resolves"
            );
            let expected = if has_it && resolves { "1" } else { "0" };
            assert_eq!(value(&*server, &sql), expected, "{name}");
        }
        // A column of that name is no call, and is read.
        let r = live(
            &p,
            &db,
            &[
                "-Q",
                "SELECT fn_ledger_retrieve_digests_from_url FROM (SELECT 1 AS \
                 fn_ledger_retrieve_digests_from_url) AS t",
            ],
        );
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    }

    // What decision 57's refusal reads as `USE MODEL`, inside `AI_GENERATE_EMBEDDINGS`, the one
    // documented call that takes it, with a model that doesn't exist (error 15151), so each is
    // only compiled. Never `VECTOR_DISTANCE`'s, which ended its session on 2025 RTM. Older
    // servers have no such function, and stop at `USE` (156). And `USE model`, the statement, runs.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_servers_read_use_model_as_the_guard_does() {
        let (p, db) = target();
        let server = Live::server(&p, &db);
        let has_it = server_major(&*server) >= 17;
        for (model, here) in [
            ("USE MODEL", "15151"),
            ("use model", "15151"),
            ("USE /*c*/ MODEL", "15151"),
            ("USE\r\nMODEL", "15151"),
            ("USE MO\u{200D}DEL", "15151"),
            ("USE [MODEL]", "102"),
            ("USE \"MODEL\"", "102"),
        ] {
            let sql = format!(
                "SELECT error_number FROM sys.dm_exec_describe_first_result_set(N'SELECT \
                 AI_GENERATE_EMBEDDINGS(N''x'' {model} no_such_model_sqlh)', NULL, 0) AS r \
                 WHERE r.error_number IS NOT NULL"
            );
            let expected = if has_it { here } else { "156" };
            assert_eq!(value(&*server, &sql), expected, "{model:?}");
        }
        let r = live(&p, &db, &["-Q", "USE model; SELECT DB_NAME() AS d"]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.contains("\nmodel\n"), "{}", r.stdout);
    }

    // Decision 59's premise and its advice: event-logged messages any login can raise exist, and
    // the quoted form raises what the variable form does. Nothing event-logged is raised.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_quoted_raiserror_the_refusal_advises_raises_what_the_variable_form_does() {
        let (p, db) = target();
        let server = Live::server(&p, &db);
        let logged = value(
            &*server,
            "SELECT COUNT(*) AS n FROM sys.messages WHERE language_id = 1033 AND \
             is_event_logged = 1 AND message_id >= 13000 AND severity <= 18",
        );
        assert!(logged.parse::<u32>().is_ok_and(|n| n > 0), "{logged}");
        const DECLARE: &str = "DECLARE @msg nvarchar(100) = N'sqlh decision 59';";
        let variable = live(
            &p,
            &db,
            &[
                "--allow-write",
                "-Q",
                &format!("{DECLARE} RAISERROR(@msg, 16, 1)"),
            ],
        );
        let quoted = live(
            &p,
            &db,
            &["-Q", &format!("{DECLARE} RAISERROR('%s', 16, 1, @msg)")],
        );
        const RAISED: &str = "-- error 50000 (severity 16, state 1, line 1): sqlh decision 59";
        for r in [&variable, &quoted] {
            assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
            assert_eq!(r.stdout.lines().next(), Some(RAISED), "{}", r.stdout);
        }
    }

    // What decision 61's reading of a temp-like name rests on, compiled only: a bare `#o` binds to
    // an alias or a CTE so named, bare or quoted, padded, after a character the comparison ignores,
    // or with a full-width `#`, and not to one with a leading space (4104). By the collation, `#` and
    // `＃` are what equal `#`, and no ASCII character vanishes before a name.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_servers_bind_a_temp_name_to_the_aliases_the_guard_refuses() {
        let (p, db) = target();
        let server = Live::server(&p, &db);
        for (alias, error) in [
            ("#o", "NULL"),
            ("[#o]", "NULL"),
            ("[#O]", "NULL"),
            ("[#o ]", "NULL"),
            ("[\u{200D}#o]", "NULL"),
            ("[\u{3400}#o]", "NULL"),
            ("[\u{FF03}o]", "NULL"),
            ("[#o\u{218}]", "NULL"),
            ("[ #o]", "4104"),
        ] {
            for shape in [
                format!("SELECT #o.name FROM sys.objects AS {alias}"),
                format!("SELECT #o.name FROM sys.objects {alias}"),
                format!("SELECT #o.name FROM (SELECT name FROM sys.objects) AS {alias}"),
                format!("WITH {alias} AS (SELECT name FROM sys.objects) SELECT name FROM #o"),
            ] {
                let sql = format!(
                    "SELECT CONVERT(varchar(11), MIN(error_number)) AS e FROM \
                     sys.dm_exec_describe_first_result_set(N'{}', NULL, 0)",
                    shape.replace('\'', "''")
                );
                let got = value(&*server, &sql);
                // A CTE that doesn't bind is a missing table (208), where an alias is 4104.
                let expected = match (error, shape.starts_with("WITH")) {
                    ("4104", true) => "208",
                    (e, _) => e,
                };
                assert_eq!(got, expected, "{shape:?}");
            }
        }
        let sweep = value(
            &*server,
            "WITH d AS (SELECT n FROM (VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9),(10),(11),\
             (12),(13),(14),(15)) AS v (n)), c AS (SELECT a.n * 4096 + b.n * 256 + e.n * 16 + f.n \
             AS n FROM d AS a CROSS JOIN d AS b CROSS JOIN d AS e CROSS JOIN d AS f WHERE a.n * \
             4096 + b.n * 256 + e.n * 16 + f.n NOT BETWEEN 55296 AND 57343) SELECT CONCAT(\
             (SELECT COUNT(*) FROM c WHERE n BETWEEN 1 AND 127 AND NCHAR(n) + N'#o' = N'#o'), ' ', \
             (SELECT COUNT(*) FROM c WHERE n > 0 AND NCHAR(n) + N'o' = N'#o'), ' ', \
             (SELECT COUNT(*) FROM c WHERE n IN (35, 65283) AND NCHAR(n) + N'o' = N'#o')) AS s",
        );
        assert_eq!(sweep, "0 2 2");
    }

    // What the guard's readings of these rest on, each parsed and none run.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_servers_parse_what_the_target_rules_go_by() {
        let (p, db) = target();
        const SYNTAX: &str = "102, 103, 105, 156, 195, 319, 321, 1018";
        const MERGE_TAIL: &str = "USING (SELECT 1 AS a) AS s ON 1 = 0 WHEN MATCHED THEN DELETE;";
        let parses: Vec<String> = [
            "IF 1=0 RAISERROR(''x'', 1, 1) WITH LOG",
            "IF 1=0 RAISERROR(''x'', 1, 1) WITH LOG\u{218}",
            "IF 1=0 RAISERROR(''x'', 1, 1) WITH LO\u{200D}G",
            "IF 1=0 RAISERROR(''x'', 1, 1) WITH \u{29F}OG",
            "IF 1=0 RAISERROR(''x'', 1, 1) WITH NOWAIT\u{218}, LOG",
            "IF 1=0 RAISERROR(''x'', 1, 1) WITH SETERROR\u{218}, LOG",
            "IF 1=0 RAISERROR(''x'', 1, 1) WITH NOWAIT, NOWAIT, LOG",
            "IF 1=0 RAISERROR(''x'', 1, 1) WITH LOG (SELECT 1 AS a)",
            "WITH log AS (SELECT 1 AS a) SELECT a FROM log",
            "WITH nowait AS (SELECT 1 AS a), log AS (SELECT 2 AS b) SELECT a FROM nowait",
            "WITH log (a) AS (SELECT 1) SELECT a FROM log",
            "ALTER TABLE #sw SW\u{218}ITCH TO dbo.sqlh_nope",
            "ALTER TABLE #sw SWITCH PARTITION 1 TO dbo.sqlh_nope",
            "SELECT 1 AS a FROM sys.objects AS o INNER MERGE\u{218} JOIN sys.schemas AS s ON 1 = 0",
            "SELECT 1 AS a UNION SELECT 2 OPTION (MERGE\u{218} UNION)",
            "LINENO 5",
            "LINENO 5 SELECT 1 AS a",
            "DELETE TOP (10) PERCENT FROM #t",
            "UPDATE TOP (1) PERCENT #t SET a = 1",
            "INSERT TOP (1) PERCENT INTO #t SELECT 1",
        ]
        .into_iter()
        .map(str::to_owned)
        .chain(
            ["JOIN\u{218}", "UNION\u{218}", "[JOIN]", "[UNION]"]
                .map(|name| format!("IF 1=0 MERGE {name} {MERGE_TAIL}")),
        )
        .collect();
        let errors: Vec<String> = [
            "IF 1=0 RAISERROR(''x'', 1, 1) WITH [LOG]",
            "IF 1=0 RAISERROR(''x'', 1, 1) WITH L\u{FF2F}G",
            "IF 1=0 RAISERROR(''x'', 1, 1) WITH NOWAIT LOG",
            "IF 1=0 RAISERROR(''x'', 1, 1) WITH OTHER, LOG",
            "ALTER TABLE #sw SWITCH TO\u{218} dbo.sqlh_nope",
            "SELECT 1 AS a FROM sys.objects AS o INNER MERGE JOIN\u{218} sys.schemas AS s ON 1 = 0",
            "LINENO 5 sys.sp_who",
            "SELECT 1 AS a; LINENO 5 sys.sp_who",
            "LINENO 5; sys.sp_who",
            "DROP TABLE #a.5a, dbo.sqlh_nope",
            "SELECT 1 AS percent",
        ]
        .into_iter()
        .map(str::to_owned)
        .chain(
            ["JOIN", "UNION", "INTO JOIN"].map(|name| format!("IF 1=0 MERGE {name} {MERGE_TAIL}")),
        )
        .collect();
        for (rows, parse) in [(&parses, true), (&errors, false)] {
            for row in rows {
                let sql = format!(
                    "SELECT COUNT(*) AS syntax FROM sys.dm_exec_describe_first_result_set(N'{row}', \
                     NULL, 0) AS r WHERE r.error_number IN ({SYNTAX})"
                );
                let r = live(&p, &db, &["--format", "csv", "-Q", &sql]);
                assert_eq!(r.code, 0, "{row}: {}{}", r.stdout, r.stderr);
                let count = r.stdout.lines().nth(1).unwrap_or("");
                assert_eq!(count == "0", parse, "{row}: {}", r.stdout);
            }
        }
    }

    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_hint_or_a_scratch_write_the_guard_refused_now_runs() {
        let (p, db) = target();
        for (sql, expected) in [
            (
                "SELECT COUNT(*) AS n FROM sys.objects AS o JOIN sys.schemas AS s ON o.schema_id = \
                 s.schema_id WHERE 1 = 0 OPTION (MERGE JOIN)",
                "0",
            ),
            (
                "SELECT COUNT(*) AS n FROM sys.objects AS o INNER MERGE JOIN sys.schemas AS s ON \
                 o.schema_id = s.schema_id WHERE 1 = 0",
                "0",
            ),
            ("SELECT 1 AS n UNION SELECT 1 OPTION (MERGE UNION)", "1"),
            ("LINENO 5 SELECT 7 AS n", "7"),
            (
                "CREATE TABLE #t (a int); INSERT #t VALUES (1), (2), (3), (4); \
                 DELETE TOP (50) PERCENT FROM #t; SELECT COUNT(*) AS n FROM #t",
                "2",
            ),
            (
                "CREATE TABLE #t (a int); CREATE TABLE #u (a int); INSERT #t VALUES (1); \
                 ALTER TABLE #t SWITCH TO #u; SELECT COUNT(*) AS n FROM #u",
                "1",
            ),
            ("CREATE TABLE #t (a int); DROP TABLE #t; SELECT 1 AS n", "1"),
        ] {
            let r = live(&p, &db, &["--format", "csv", "-Q", sql]);
            assert_eq!(r.code, 0, "{sql}: {}{}", r.stdout, r.stderr);
            assert_eq!(
                r.stdout.lines().last(),
                Some(expected),
                "{sql}: {}",
                r.stdout
            );
        }
    }

    // DESIGN.md §7: not only a deadlock or severity 20 ends the wrapper. An ordinary error of
    // severity 16 can, and the invariant stops the run so that nothing runs outside it, whatever
    // --continue-on-error says.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn an_ordinary_error_that_ends_the_wrapper_stops_the_run() {
        let (p, db) = target();
        let dir = OwnScratch::new("wrapper_ended");
        let file = dir.0.join("input.sql");
        for (first, number) in [
            ("USE sqlh_nope", "error 911 "),
            ("IF 1=0 USE sqlh_nope", "error 911 "),
            ("SELECT CAST('x' AS int) AS a", "error 245 "),
        ] {
            fs::write(&file, format!("{first}\nGO\nSELECT 2 AS later\n")).unwrap();
            let r = live(
                &p,
                &db,
                &["--continue-on-error", "-i", file.to_str().unwrap()],
            );
            assert_eq!(r.code, 1, "{first}: {}{}", r.stdout, r.stderr);
            assert!(r.stdout.contains(number), "{first}: {}", r.stdout);
            assert!(
                r.stdout.contains(
                    "read-only guard: an error rolled back the wrapper transaction; stopping so \
                     nothing runs outside it"
                ),
                "{first}: {}",
                r.stdout
            );
            assert!(!r.stdout.contains("later"), "{first}: {}", r.stdout);
        }
    }

    // What the marks do in a run, beyond the parse: the level really changes, and the plan does
    // come in place of a statement's results. The note and the count of outputs go by them too.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_repeat_mark_takes_effect_and_is_reported() {
        let (p, db) = target();
        let sql = "SET TRANSACTION ISOLATION LEVEL READ UNCOM\u{30FC}ITTED; SELECT \
                   transaction_isolation_level AS level FROM sys.dm_exec_sessions WHERE session_id \
                   = @@SPID";
        let r = live(&p, &db, &["-Q", sql]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.lines().any(|line| line == "1"), "{}", r.stdout);
        assert!(
            r.stdout.starts_with("-- note: some reads were uncommitted"),
            "{}",
            r.stdout
        );

        let dir = OwnScratch::new("repeat_mark_showplan");
        let file = dir.0.join("input.sql");
        fs::write(
            &file,
            "SET S\u{29C}OWPLAN_AL\u{30FC} ON\nGO\nSELECT 1 AS a\nGO\nSET SHOWPLAN_ALL OFF\n",
        )
        .unwrap();
        let r = live(&p, &db, &["--format", "csv", "-i", file.to_str().unwrap()]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.contains("StmtText"), "{}", r.stdout);

        // Refused in a read-only run on any version, before the server has a say.
        let sql = "SELECT 1 AS a; ADD SENSITIVITY CLAS\u{FF70}IFICATION TO dbo.sqlh_nope.c WITH \
                   (LABEL = 'a')";
        let r = live(&p, &db, &["-Q", sql]);
        assert_eq!(r.code, 5, "{}{}", r.stdout, r.stderr);
    }

    // A `GO` in a quoted name after a literal whose sign looks like a comment stays in the name, as
    // the guard and the servers read it (`script::split`, DESIGN.md §7).
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_go_after_a_literals_sign_stays_in_the_batch() {
        let (p, db) = target();
        let dir = OwnScratch::new("go_after_a_sign");
        let file = dir.0.join("input.sql");
        for literal in ["1e", "$", "$ ", "\\", "\u{A3}"] {
            fs::write(&file, format!("SELECT {literal}-- 1 AS [a\nGO\nb]")).unwrap();
            let r = live(&p, &db, &["-i", file.to_str().unwrap()]);
            assert_eq!(r.code, 0, "{literal:?}: {}{}", r.stdout, r.stderr);
            assert!(
                r.stdout.contains("ok: 1 batch"),
                "{literal:?}: {}",
                r.stdout
            );
        }
    }

    // The spellings of the mode that decision 30(d)'s refusal goes by, on a call scoped to a table
    // of the run's own so that nothing is scanned but that: a `record_count` is only there when
    // the mode scanned. The servers take each as the mode that scans.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_servers_take_the_spellings_the_scan_refusal_goes_by() {
        let (p, _) = target();
        let scoped = |mode: &str| {
            format!(
                "CREATE TABLE #t (a int); INSERT #t VALUES (1); SELECT record_count FROM \
                 sys.dm_db_index_physical_stats(DB_ID('tempdb'), OBJECT_ID('tempdb..#t'), NULL, \
                 NULL, {mode})"
            )
        };
        let joined = |joiners: usize| format!("N'DE{}TAILED'", "\u{200D}".repeat(joiners));
        for mode in [
            "'DETAILED'".to_string(),
            "'DETAILED            zz'".to_string(),
            "N'DETAILED            zz'".to_string(),
            "'SAMPLED             zz'".to_string(),
            "N'DETA\u{26A}LED'".to_string(),
            "N'DE\u{218}TAILED'".to_string(),
            "'D\u{112}TAILED'".to_string(),
            "'DETA\u{131}LED'".to_string(),
            "'\u{FF24}ETAILED'".to_string(),
            // nvarchar(20) in UTF-16 units: 14, 20, and 22 of which the servers cut the last two.
            joined(6),
            joined(12),
            format!("N'DETAILED{}zz'", "\u{1F600}".repeat(6)),
            // Binary literals, UTF-16 LE: `N'DETAILED'` and `N'SAMPLED'`, in any case, with a lone
            // last byte as a unit (a `D`, a space, a NUL), cut at a NUL and at 20 units, with odd
            // digits padded on the left (U+200D, then the mode), split at a line's end, and past
            // a joiner or a lone surrogate.
            "0x440045005400410049004C0045004400".to_string(),
            "0x440045005400410049004C0045004400\\\r".to_string(),
            "0x530041004D0050004C0045004400".to_string(),
            "0x640065007400610069006C00650064".to_string(),
            "0x440045005400410049004C00450044".to_string(),
            "0x440045005400410049004C004500440020".to_string(),
            "0x440045005400410049004C004500440000".to_string(),
            "0x440045005400410049004C004500440000007A00".to_string(),
            format!(
                "0x440045005400410049004C0045004400{}7A00",
                "2000".repeat(12)
            ),
            format!("0x440045005400410049004C0045004400{}41", "2000".repeat(12)),
            "0xD20440045005400410049004C0045004400".to_string(),
            "0x44004500\\\n5400410049004C0045004400".to_string(),
            "0x44004\\\r\n500\\\n\\\n5400410049004C0045004400".to_string(),
            "0x440045000D205400410049004C0045004400".to_string(),
            "0x4400450000D85400410049004C0045004400".to_string(),
        ] {
            let sql = scoped(&mode);
            let r = live(&p, "tempdb", &["--format", "csv", "-Q", &sql]);
            assert_eq!(r.code, 0, "{mode}: {}{}", r.stdout, r.stderr);
            assert!(
                r.stdout.lines().any(|line| line == "1"),
                "{mode}: {}",
                r.stdout
            );
        }
        // 21 units cut the `D` off, so the servers have no such mode; nor have they what a binary
        // literal reads as otherwise: single bytes, a last byte that is a letter, a space first,
        // a NUL inside.
        for mode in [
            joined(13),
            "0x44455441494C4544".to_string(),
            "0x440045005400410049004C004500440041".to_string(),
            "0x2000440045005400410049004C0045004400".to_string(),
            "0x4400450054000000410049004C0045004400".to_string(),
        ] {
            let sql = scoped(&mode);
            let r = live(&p, "tempdb", &["--format", "csv", "-Q", &sql]);
            assert_eq!(r.code, 1, "{mode}: {}{}", r.stdout, r.stderr);
            assert!(r.stderr.contains("error 2561"), "{mode}: {}", r.stderr);
        }
        // A backslash has to be at the line's end, and only LF or CRLF ends one here.
        for mode in [
            "0x44004500\\\r5400410049004C0045004400",
            "0x44004500\\ \n5400410049004C0045004400",
        ] {
            let sql = scoped(mode);
            let r = live(&p, "tempdb", &["--format", "csv", "-Q", &sql]);
            assert_eq!(r.code, 1, "{mode}: {}{}", r.stdout, r.stderr);
            assert!(r.stderr.contains("error 102"), "{mode}: {}", r.stderr);
        }
        // `N'LIMITED'` as a binary literal, and empty ones, don't scan, so the rows above are the
        // mode's doing.
        for mode in ["0x4C0049004D0049005400450044", "0x", "0x00"] {
            let sql = scoped(mode);
            let r = live(&p, "tempdb", &["--format", "csv", "-Q", &sql]);
            assert_eq!(r.code, 0, "{mode}: {}{}", r.stdout, r.stderr);
            assert!(!r.stdout.lines().any(|line| line == "1"), "{}", r.stdout);
        }
    }

    // Decision 30(d): which first arguments the servers take as no database, by the mode that
    // doesn't scan and an object id. With no database the object id is their error 2561 before
    // anything is read, and with a database it is at most that one object, so nothing here reads
    // every database. A first argument is never tried here with a mode that scans.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_servers_take_as_no_database_what_the_scan_refusal_goes_by() {
        let (p, db) = target();
        let run = |first: &str| {
            let sql = format!(
                "SELECT TOP (1) database_id FROM sys.dm_db_index_physical_stats({first}, 5, NULL, \
                 NULL, 'LIMITED')"
            );
            live(&p, &db, &["--format", "csv", "-Q", &sql])
        };
        for first in [
            "NULL",
            "DEFAULT",
            "((NULL))",
            "0",
            "'0'",
            "''",
            "N''",
            "(0)",
            "('')",
            "(N'')",
            "/*c*/ 0",
            "00",
            "0.",
            "0.0",
            ".0",
            "0e0",
            "0e",
            "-0",
            "+0",
            "- 0",
            "-+-0",
            "0.5",
            ".9",
            "-0.9",
            "1e-5",
            "10e-2",
            "$",
            "$0",
            "$.",
            "$0.4",
            "$.49994",
            "-$0.4",
            "$ -0",
            "\\0",
            "\u{20AC}0",
            "0x",
            "0x00",
            "0x0000",
            "0x010000",
            "0xFFFF0000",
            "0x\\\n00",
            "0x\\\r",
            "0x00\\\r",
            "0x010000\\\r",
            "N'0'",
            "'00'",
            "' '",
            "N' '",
            "' 0'",
            "'0 '",
            "'+'",
            "'-'",
            "N'-0'",
            "' + 0 '",
            "'\u{3000}'",
            "'\u{FF10}'",
            "'\\\n'",
        ] {
            let r = run(first);
            assert_eq!(r.code, 1, "{first}: {}{}", r.stdout, r.stderr);
            assert!(r.stderr.contains("error 2561"), "{first}: {}", r.stderr);
        }
        // A database, by any of these: a row or none, and no error.
        for first in [
            "1",
            "1.0",
            "1.5",
            "1e0",
            "10e-1",
            "0.1e1",
            "$1",
            "$0.5",
            "$.49995",
            "0x01",
            "0x0001",
            "0x\\\n01",
            "0x0001\\\r",
            "'1'",
            "' 1'",
            "'+1'",
            "N'1'",
        ] {
            let r = run(first);
            assert_eq!(r.code, 0, "{first}: {}{}", r.stdout, r.stderr);
        }
        // Neither a database nor none.
        for (first, error) in [
            ("-1", "error 2521"),
            ("0x0100", "error 2521"),
            ("99999", "error 220"),
            ("'0 0'", "error 245"),
            ("'++0'", "error 245"),
            ("'0+'", "error 245"),
            ("'0.0'", "error 245"),
            ("'\t'", "error 245"),
            ("N'\u{3000}'", "error 245"),
            ("N'\u{FF10}'", "error 245"),
        ] {
            let r = run(first);
            assert_eq!(r.code, 1, "{first}: {}{}", r.stdout, r.stderr);
            assert!(r.stderr.contains(error), "{first}: {}", r.stderr);
        }
    }

    // On both servers `0xAA\<LF>A` is one literal, and what follows it a token of its own, which
    // the guard used to read as part of a word.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_servers_read_a_binary_literal_past_a_backslash_at_a_lines_end() {
        let (p, db) = target();
        let sql = "SELECT 0xAA\\\nA AS a, 0x\\\n01\\\r\n02 AS b";
        let r = live(&p, &db, &["--format", "csv", "-Q", sql]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.starts_with("a,b\n0x0AAA,0x0102\n"), "{}", r.stdout);

        // A lone CR after the backslash ends the literal: the digits after it are an alias.
        let sql = "SELECT 0xAB\\\r AS a, 0x\\\r AS b, 0xAB\\\rCD";
        let r = live(&p, &db, &["--format", "csv", "-Q", sql]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.starts_with("a,b,CD\n0xAB,0x,"), "{}", r.stdout);
    }

    // Nothing is lost on a line that starts with the terminator: past a lone CR the text is a
    // statement, and the server reports the `GO` left in front of it.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_statement_after_a_lone_cr_on_a_go_line_is_not_lost() {
        let (p, db) = target();
        let dir = OwnScratch::new("go_lone_cr");
        let file = dir.0.join("input.sql");
        fs::write(
            &file,
            "SELECT 1 AS a\nGO --c\rSELECT 2 AS b\nSELECT 3 AS c\n",
        )
        .unwrap();
        let r = live(&p, &db, &["-i", file.to_str().unwrap()]);
        assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
        let output = format!("{}{}", r.stdout, r.stderr);
        assert!(output.contains("error 102"), "{output}");
    }

    // The note counts against --max-output like any note; how many rows it costs is held
    // exactly against the fake server (`the_note_about_the_sql_counts_against_the_output_cap`).
    // `--exact-count`, since the 250 ms count of the hidden rows promises no number of them: on
    // servers just started it stopped at 600 and 300 of the 1,000 (2026-11-07).
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_note_about_the_sql_stays_within_the_output_cap() {
        let (p, db) = target();
        let sql = "SELECT TOP 1000 REPLICATE('x', 50) AS c FROM sys.all_objects WITH (NOLOCK)";
        let r = live(
            &p,
            &db,
            &[
                "--max-output",
                "4096",
                "--max-rows",
                "0",
                "--exact-count",
                "-Q",
                sql,
            ],
        );
        assert_eq!(r.code, 0, "{}", r.stdout);
        assert!(response_bytes(&r) <= 4096, "{} bytes", response_bytes(&r));
        assert!(
            r.stdout
                .starts_with("-- note: some reads were uncommitted (NOLOCK in the SQL): "),
            "{}",
            r.stdout
        );
        assert!(
            r.stdout.contains("rows shown (--max-output)"),
            "{}",
            r.stdout
        );
    }

    // plan-history.md 2.8: DEADLOCK_PRIORITY LOW makes the agent's session the victim when it
    // deadlocks with ordinary work. The two sessions update the same two tables in opposite
    // order; the other one (NORMAL, the server's default) wins, and sqlh's run ends with
    // error 1205, an ordinary SQL error (exit 1) on the line of the statement that was chosen.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_agent_session_loses_a_deadlock() {
        let (p, db) = target();
        let one = Probe::create(&p, &db);
        let two = Probe::create(&p, &db);
        let (a, b) = (&one.name, &two.name);
        let seed = format!("INSERT {a} VALUES (1); INSERT {b} VALUES (1)");
        assert_eq!(live(&p, &db, &["--allow-write", "-Q", &seed]).code, 0);

        let agent = format!(
            "BEGIN TRAN;\nUPDATE {a} SET id = id;\nWAITFOR DELAY '00:00:02';\nUPDATE {b} SET id = id;\nROLLBACK;"
        );
        let production = format!(
            "SET DEADLOCK_PRIORITY NORMAL;\nBEGIN TRAN;\nUPDATE {b} SET id = id;\nWAITFOR DELAY '00:00:02';\nUPDATE {a} SET id = id;\nROLLBACK;"
        );
        let started = Instant::now();
        let agent = spawn_live(&p, &db, &["--allow-write", "-Q", &agent]);
        let production = spawn_live(&p, &db, &["--allow-write", "-Q", &production]);
        let (agent, production) = (collect(agent), collect(production));
        assert!(
            started.elapsed() < Duration::from_secs(40),
            "{:?}",
            started.elapsed()
        );

        assert_eq!(agent.code, 1, "{}", agent.stdout);
        assert!(
            agent
                .stdout
                .contains("\n-- error 1205 (severity 13, state ")
                && agent.stdout.contains(", line 4): Transaction (Process ID ")
                && agent
                    .stdout
                    .contains("has been chosen as the deadlock victim. Rerun the transaction.\n"),
            "{}",
            agent.stdout
        );
        assert_eq!(production.code, 0, "{}", production.stdout);
    }

    // plan-history.md 2.12 / DESIGN.md §5.1 and §5.2: where a message lands. No query was found
    // that makes SQL Server send a message between two rows of a result: warnings raised per row
    // (an aggregate that drops a NULL, an arithmetic warning) are held until the end of the
    // statement, even in results of 50,000 and of 1.2 million rows (a parallel plan), and
    // PRINT and RAISERROR can't run inside a query. The nearest cases are what this pins: a
    // warning the server sends after the last row but before the statement is over, and an
    // error that ends the rows. Each lands after the result, never among its rows, in every
    // format.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_message_sent_during_a_result_lands_after_it() {
        use serde_json::Value;
        let (p, db) = target();
        // Dropping a NULL in an aggregate warns once. Rows 4 to 6 have one.
        let warning = "SELECT x.n, (SELECT SUM(t.v) FROM (SELECT CASE WHEN x.n >= 4 THEN NULL \
                       ELSE 1 END AS v UNION ALL SELECT 1) AS t) AS s \
                       FROM (VALUES (1), (2), (3), (4), (5), (6)) AS x(n)";
        // The division fails on the third row, ending the statement and its rows.
        let failing = "SELECT n, 10 / (n - 3) AS q FROM (VALUES (1), (2), (3), (4), (5)) AS x(n)";
        for (what, sql, code, then) in [
            ("a warning", warning, 0, "-- msg: "),
            ("an error", failing, 1, "-- error 8134 "),
        ] {
            for format in ["text", "csv"] {
                let r = live(&p, &db, &["--format", format, "-Q", sql]);
                assert_eq!(r.code, code, "{what}, {format}: {}{}", r.stdout, r.stderr);
                // text keeps everything on stdout; csv has the rows there and the rest on stderr.
                let lines: Vec<&str> = if format == "csv" {
                    &r.stderr
                } else {
                    &r.stdout
                }
                .lines()
                .collect();
                let footer = lines
                    .iter()
                    .position(|l| {
                        l.starts_with("-- ")
                            && (l.ends_with(" rows") || l.ends_with("(interrupted)"))
                    })
                    .unwrap_or_else(|| panic!("{what}, {format}: no footer: {lines:?}"));
                // R17: the rows an error cut short are not the result, and the footer says so.
                assert_eq!(
                    lines[footer].ends_with("rows so far (interrupted)"),
                    code == 1,
                    "{what}, {format}: {lines:?}"
                );
                assert!(
                    lines[footer + 1].starts_with(then),
                    "{what}, {format}: {lines:?}"
                );
                assert!(
                    !lines[..footer]
                        .iter()
                        .any(|l| l.starts_with("-- msg:") || l.starts_with("-- error")),
                    "{what}, {format}: {lines:?}"
                );
            }
            let r = live(&p, &db, &["--format", "json", "-Q", sql]);
            assert_eq!(r.code, code, "{what}, json: {}", r.stdout);
            let doc: Value = serde_json::from_str(&r.stdout).expect("valid JSON");
            let events = doc["batches"][0]["events"].as_array().expect("events");
            assert_eq!(events.len(), 2, "{what}, json: {doc}");
            assert_eq!(events[0]["type"], "result", "{what}, json: {doc}");
            // R17: the warning's result is complete and exact; the one an error cut short is
            // marked interrupted and its count is not the total.
            assert_eq!(
                events[0].get("interrupted").and_then(Value::as_bool),
                (code == 1).then_some(true),
                "{what}, json: {doc}"
            );
            assert_eq!(
                events[0]["row_count_exact"],
                code == 0,
                "{what}, json: {doc}"
            );
            assert_eq!(
                events[0]["rows"].as_array().map(Vec::len),
                events[0]["row_count"].as_u64().map(|n| n as usize),
                "{what}, json: {doc}"
            );
            let kind = if code == 0 { "msg" } else { "error" };
            assert_eq!(events[1]["type"], kind, "{what}, json: {doc}");
        }
    }

    // R17: the incomplete state is the failed result's own. A statement-terminating error
    // (the divide by zero) leaves the batch running, so a later result in the same batch is
    // exact, and so is a result in a later batch under --continue-on-error. The sink unit
    // tests cover the closure itself in each format.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn an_incomplete_result_does_not_make_the_later_results_incomplete() {
        use serde_json::Value;
        let (p, db) = target();
        let sql = "SELECT 1 AS first_ok\n\
                   SELECT n, 10 / (n - 3) AS q FROM (VALUES (1), (2), (3), (4), (5)) AS x(n)\n\
                   SELECT 7 AS later\n\
                   GO\n\
                   SELECT 8 AS next";
        let r = live(
            &p,
            &db,
            &["--format", "json", "--continue-on-error", "-Q", sql],
        );
        assert_eq!(r.code, 1, "{}", r.stdout);
        let doc: Value = serde_json::from_str(&r.stdout).expect("valid JSON");
        let batches = doc["batches"].as_array().expect("batches");
        assert_eq!(batches.len(), 2, "{doc}");
        let events = batches[0]["events"].as_array().expect("events");
        let kinds: Vec<&str> = events
            .iter()
            .map(|e| e["type"].as_str().expect("a type"))
            .collect();
        assert_eq!(kinds, ["result", "result", "error", "result"], "{doc}");
        let exact: Vec<bool> = [0, 1, 3]
            .iter()
            .map(|&i| events[i]["row_count_exact"].as_bool().expect("a bool"))
            .collect();
        assert_eq!(exact, [true, false, true], "{doc}");
        assert_eq!(events[1]["interrupted"], true, "{doc}");
        for i in [0, 3] {
            assert!(events[i].get("interrupted").is_none(), "{doc}");
        }
        assert_eq!(events[3]["rows"], serde_json::json!([[7]]), "{doc}");
        let next = &batches[1]["events"][0];
        assert_eq!(next["rows"], serde_json::json!([[8]]), "{doc}");
        assert_eq!(next["row_count_exact"], true, "{doc}");
        assert!(next.get("interrupted").is_none(), "{doc}");

        // The same input in text: the footers, in order, around the error.
        let r = live(&p, &db, &["--continue-on-error", "-Q", sql]);
        assert_eq!(r.code, 1, "{}", r.stdout);
        let footers: Vec<&str> = r
            .stdout
            .lines()
            .filter(|l| l.starts_with("-- ") && (l.contains(" row")))
            .filter(|l| !l.contains("affected"))
            .collect();
        assert_eq!(footers.len(), 4, "{}", r.stdout);
        assert_eq!(footers[0], "-- 1 row", "{}", r.stdout);
        assert!(
            footers[1].ends_with(" rows so far (interrupted)")
                || footers[1].ends_with(" row so far (interrupted)"),
            "{}",
            r.stdout
        );
        assert_eq!(&footers[2..], ["-- 1 row", "-- 1 row"], "{}", r.stdout);
    }

    // plan-history.md 2.11: a JSON document starts with the contract version and says where the run
    // went: the connection, taken from the login so the first response shows the database;
    // how long connecting took; and how long each batch took. The database is the one the run
    // started in, not the one a later USE moved the session to.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn json_says_where_the_run_went_and_how_long_it_took() {
        let (p, db) = target();
        let contract = contract_version();
        let sql = "SELECT 1 AS a\nGO\nUSE master\nGO\nSELECT DB_NAME() AS db";
        let r = live(&p, &db, &["--format", "json", "-Q", sql]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        assert!(
            r.stdout.starts_with(&format!(
                "{{\"contract_version\":\"{contract}\",\"connection\":{{\"server\":"
            )),
            "{}",
            r.stdout
        );
        let doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("valid JSON");
        let connection = doc["connection"].as_object().expect("a connection");
        let mut keys: Vec<&str> = connection.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["auth", "database", "encrypted", "server", "server_version"]
        );
        assert_eq!(connection["database"], db);
        assert!(connection["server"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(connection["auth"], server_auth(&p, &db), "{connection:?}");
        assert!(connection["encrypted"].is_boolean());
        let version = connection["server_version"].as_str().expect("a version");
        assert!(
            version.split('.').count() == 3 && version.split('.').all(|n| n.parse::<u16>().is_ok()),
            "{version}"
        );
        // The session ended in master, and the connection still says where it started.
        assert_eq!(
            doc["batches"][2]["events"][0]["rows"],
            serde_json::json!([["master"]])
        );
        // Connecting, then three batches, all inside the run.
        let connect_ms = doc["connect_ms"].as_u64().expect("connect_ms");
        let batches = doc["batches"].as_array().unwrap();
        assert_eq!(batches.len(), 3);
        let in_batches: u64 = batches
            .iter()
            .map(|b| b["elapsed_ms"].as_u64().expect("elapsed_ms per batch"))
            .sum();
        let run = doc["elapsed_ms"].as_u64().unwrap();
        assert!(
            connect_ms + in_batches <= run,
            "{connect_ms} + {in_batches} > {run}"
        );
    }

    // plan-history.md 2.11: a run cut short by --max-output still has its connection, its times and
    // its outcome, and is valid JSON no longer than the cap.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_cut_json_run_keeps_its_connection_and_times() {
        let (p, db) = target();
        let sql = "SELECT TOP (500) o.name, o.object_id, o.type_desc FROM sys.all_objects AS o \
                   ORDER BY o.object_id; PRINT 'after';";
        let r = live(
            &p,
            &db,
            &["--max-output", "4096", "--format", "json", "-Q", sql],
        );
        assert_eq!(r.code, 0, "{}", r.stdout);
        assert!(r.stdout.len() <= 4096, "{} bytes", r.stdout.len());
        let doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("valid JSON");
        assert_eq!(doc["contract_version"], contract_version());
        assert_eq!(doc["connection"]["database"], db);
        assert!(doc["connect_ms"].is_u64());
        assert_eq!(doc["batches"][0]["events"][0]["truncated"], true);
        assert!(doc["batches"][0]["elapsed_ms"].is_u64(), "{doc}");
        assert_eq!(doc["ok"], true);
    }

    // plan-history.md 2.15 (decision 6, docs/notes/drain-experiment.md). The tests below need a
    // result of millions of narrow rows, far more than a 250 ms count can read, whose full count
    // takes seconds. They used to read StackOverflow2010's `dbo.Votes`; since plan-history.md 3.4
    // the server makes the rows up: a cross join of the catalog view `sys.all_columns` (thousands
    // of rows on any server, so millions of pairs), which streams as fast as a table scan, stores
    // nothing, and needs no database beyond the scratch one.

    const SO: &str = "sqlh_test";

    /// `n` narrow rows (`Id:int`), made up by the server. The values are 7 digits wide, like the
    /// ids of the table this replaced, so the 1 MB output budget holds about as many rows
    /// (about 125,000; a one-digit column filled it with half a million, which a debug build
    /// can't format within `-t 1` under load).
    fn votes(n: u32) -> String {
        format!(
            "SELECT TOP ({n}) 1000000 + a.column_id * 1000 + b.column_id AS Id \
             FROM sys.all_columns AS a \
             CROSS JOIN sys.all_columns AS b"
        )
    }

    /// The lower bound in a stopped count's footer: `-- 100 of ≥800000 rows shown (...)`.
    fn bound(text: &str) -> u64 {
        let footer = text
            .lines()
            .find(|l| l.contains("rows shown") && l.contains("counting stopped"))
            .unwrap_or_else(|| panic!("no stopped footer in {text}"));
        let digits: String = footer
            .split('≥')
            .nth(1)
            .unwrap_or_else(|| panic!("no bound in {footer}"))
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse().expect("a number")
    }

    // A large result is cut after about 250 ms of counting, in a second or so rather than
    // the seconds the whole count takes. The footer, the note and the status line say so, the
    // bound has the shape sqlh gives one (`is_stopped_bound`: more than the 100 shown, one
    // significant digit or 101, never how many rows arrived in time), and the batch after it
    // runs on the same session (the read-only wrapper transaction survived the cancel). The
    // batch has one statement, so the stop cancels nothing and the run is `ok` (decision 45).
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_large_result_is_cut_within_about_a_second() {
        let (p, _) = target();
        let sql = format!("{}\nGO\nSELECT @@TRANCOUNT AS open_trans", votes(5_000_000));
        let started = Instant::now();
        let r = live(&p, SO, &["-Q", &sql]);
        let elapsed = started.elapsed();
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(
            elapsed < Duration::from_secs(6),
            "{elapsed:?}\n{}",
            r.stdout
        );
        let n = bound(&r.stdout);
        assert!(is_stopped_bound(n, 100, 5_000_000), "{n}\n{}", r.stdout);
        assert!(
            r.stdout.contains(&format!(
                "-- 100 of ≥{n} rows shown (--max-rows 100; counting stopped)\n"
            )),
            "{}",
            r.stdout
        );
        assert!(
            r.stdout.contains(
                "-- note: counting stopped in batch 1, so its total is a lower bound; \
                 --exact-count counts every row\n"
            ),
            "{}",
            r.stdout
        );
        // The next batch ran, in the transaction the wrapper opened.
        assert!(r.stdout.contains("open_trans:int\n1\n"), "{}", r.stdout);
        let status = last_line(&r.stdout);
        assert!(
            status.starts_with("-- ok: 2 batches, counting stopped in 1, "),
            "{status}"
        );

        let r = live(&p, SO, &["--format", "json", "-Q", &votes(5_000_000)]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        let doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("valid JSON");
        let result = &doc["batches"][0]["events"][0];
        assert_eq!(result["row_count_exact"], false, "{doc}");
        let n = result["row_count"].as_u64().expect("a row count");
        assert!(is_stopped_bound(n, 100, 5_000_000), "{doc}");
        assert_eq!(result["truncated"], true);
        assert_eq!(doc["batches"][0]["counting_stopped"], true, "{doc}");
        assert!(
            doc["notes"][0]
                .as_str()
                .unwrap()
                .starts_with("counting stopped in batch 1, so its total is a lower bound"),
            "{doc}"
        );
        assert!(
            doc["summary"]
                .as_str()
                .unwrap()
                .starts_with("ok: 1 batch, counting stopped in 1, "),
            "{doc}"
        );

        let r = live(&p, SO, &["--format", "csv", "-Q", &votes(5_000_000)]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(bound(&r.stderr) >= 100, "{}", r.stderr);
        assert!(
            r.stderr.contains("; counting stopped)\n")
                && r.stderr.contains("-- note: counting stopped"),
            "{}",
            r.stderr
        );
        assert!(
            last_line(&r.stderr).starts_with("-- ok: 1 batch, counting stopped in 1, "),
            "{}",
            r.stderr
        );
    }

    // A result that ends inside the budget stays exact, with the statements after it run, and
    // says nothing about counting. The same query gives the same output.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_result_inside_the_budget_stays_exact() {
        let (p, _) = target();
        let sql = format!("{}; PRINT 'after'", votes(5_000));
        let first = live(&p, SO, &["-Q", &sql]);
        assert_eq!(first.code, 0, "{}{}", first.stdout, first.stderr);
        assert!(
            first
                .stdout
                .contains("-- 100 of 5000 rows shown (--max-rows 100)\n-- msg: after\n"),
            "{}",
            first.stdout
        );
        assert!(
            !first.stdout.contains("counting stopped"),
            "{}",
            first.stdout
        );
        let doc = live(&p, SO, &["--format", "json", "-Q", &sql]);
        let doc: serde_json::Value = serde_json::from_str(&doc.stdout).expect("valid JSON");
        assert_eq!(doc["batches"][0]["events"][0]["row_count"], 5000, "{doc}");
        assert_eq!(doc["batches"][0]["events"][0]["row_count_exact"], true);
        assert_eq!(doc["batches"][0]["counting_stopped"], false);
    }

    // --exact-count, and input that says XACT_ABORT, count every row. Three million rows are
    // more than 250 ms reads, so a bounded run would stop.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn exact_counting_on_request_and_for_xact_abort() {
        let (p, _) = target();
        let exact = "-- 100 of 3000000 rows shown (--max-rows 100)\n-- msg: after\n";
        let sql = format!("{}; PRINT 'after'", votes(3_000_000));
        let r = live(&p, SO, &["--exact-count", "-Q", &sql]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.contains(exact), "{}", r.stdout);
        assert!(!r.stdout.contains("counting stopped"), "{}", r.stdout);

        let sql = format!("SET XACT_ABORT ON\nGO\n{}; PRINT 'after'", votes(3_000_000));
        let r = live(&p, SO, &["-Q", &sql]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.contains(exact), "{}", r.stdout);
        assert!(!r.stdout.contains("counting stopped"), "{}", r.stdout);
    }

    // With writes allowed, counting is exact: a stopped count would skip the COMMIT. The row
    // written before the big result is committed, and visible to a new session.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn allow_write_counts_exactly_and_the_commit_runs() {
        let (p, db) = target();
        let probe = Probe::create(&p, &db);
        let t = &probe.name;
        let sql = format!(
            "BEGIN TRAN; INSERT {t} VALUES (7); {}; COMMIT",
            votes(3_000_000)
        );
        let r = live(&p, &db, &["--allow-write", "-Q", &sql]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.contains("-- 1 row affected\n"), "{}", r.stdout);
        assert!(
            r.stdout
                .contains("-- 100 of 3000000 rows shown (--max-rows 100)\n"),
            "{}",
            r.stdout
        );
        assert!(!r.stdout.contains("counting stopped"), "{}", r.stdout);
        let seen = live(&p, &db, &["-Q", &format!("SELECT COUNT(*) AS n FROM {t}")]);
        assert!(
            seen.stdout.contains("n:int\n1\n"),
            "the commit was lost: {}",
            seen.stdout
        );
    }

    // Decision 45, the MCP client's case: a capped result with more statements after it in the
    // same batch. One that ends inside the longer count (5 s) lets them run, and the run is
    // `ok` with an exact total. One that doesn't is cut after 5 s, not 250 ms: its later
    // statement doesn't run, and the note and the status line (`partial`, exit 0) say so.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_capped_result_lets_the_later_statements_run_or_the_run_is_partial() {
        let (p, _) = target();
        let sql = format!(
            "{}; SELECT 'second statement ran' AS s; SELECT 3 AS third",
            votes(200_000)
        );
        let r = live(&p, SO, &["-Q", &sql]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(
            r.stdout
                .contains("-- 100 of 200000 rows shown (--max-rows 100)\n"),
            "{}",
            r.stdout
        );
        assert!(
            r.stdout.contains("\nsecond statement ran\n") && r.stdout.contains("third:int\n3\n"),
            "{}",
            r.stdout
        );
        assert!(!r.stdout.contains("counting stopped"), "{}", r.stdout);
        assert!(
            last_line(&r.stdout).starts_with("-- ok: 1 batch, "),
            "{}",
            r.stdout
        );

        // Far more rows than 5 s can count: a three-way cross join.
        let huge = "SELECT TOP (2000000000) a.column_id FROM sys.all_columns AS a \
                    CROSS JOIN sys.all_columns AS b CROSS JOIN sys.all_columns AS c; \
                    SELECT 'second statement ran' AS s";
        let started = Instant::now();
        let r = live(&p, SO, &["-Q", huge]);
        let elapsed = started.elapsed();
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(
            elapsed >= Duration::from_secs(5) && elapsed < Duration::from_secs(15),
            "{elapsed:?}\n{}",
            r.stdout
        );
        assert!(r.stdout.contains("; counting stopped)\n"), "{}", r.stdout);
        assert!(!r.stdout.contains("second statement ran"), "{}", r.stdout);
        assert!(
            r.stdout.contains(
                "-- note: counting stopped in batch 1: the rest of that batch was cancelled, so \
                 its later statements did not run; put each query in its own batch (GO) to keep \
                 them; --exact-count counts every row\n"
            ),
            "{}",
            r.stdout
        );
        assert!(
            last_line(&r.stdout).starts_with(
                "-- partial: 1 batch, counting stopped in 1, the rest of batch 1 not run, "
            ),
            "{}",
            r.stdout
        );
    }

    // `GO n`: each repeat is its own batch with its own count; the note names them.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_repeated_batch_stops_counting_in_each_run() {
        let (p, _) = target();
        let sql = format!("{}\nGO 3", votes(5_000_000));
        let r = live(&p, SO, &["-Q", &sql]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert_eq!(
            r.stdout.matches("; counting stopped)").count(),
            3,
            "{}",
            r.stdout
        );
        assert!(
            r.stdout.contains(
                "-- note: counting stopped in batches 1, 2, 3, so their totals are lower bounds"
            ),
            "{}",
            r.stdout
        );
        assert!(
            last_line(&r.stdout).starts_with("-- ok: 3 batches, counting stopped in 3, "),
            "{}",
            r.stdout
        );
    }

    // Rows the --max-output budget has no room for are hidden rows too: they are counted for a
    // bounded time, and the footer names the budget as the limit. The run stays within the cap.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn rows_hidden_by_max_output_are_counted_for_a_bounded_time() {
        let (p, _) = target();
        let r = live(
            &p,
            SO,
            &[
                "--max-rows",
                "0",
                "--max-output",
                "4096",
                "-Q",
                &votes(5_000_000),
            ],
        );
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.len() <= 4096, "{} bytes", r.stdout.len());
        assert!(
            r.stdout
                .contains(" rows shown (--max-output; counting stopped)\n"),
            "{}",
            r.stdout
        );
        assert!(
            last_line(&r.stdout).starts_with("-- ok: 1 batch, counting stopped in 1, "),
            "{}",
            r.stdout
        );
        let r = live(
            &p,
            SO,
            &[
                "--max-rows",
                "0",
                "--max-output",
                "4096",
                "--format",
                "json",
                "-Q",
                &votes(5_000_000),
            ],
        );
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.len() <= 4096, "{} bytes", r.stdout.len());
        let doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("valid JSON");
        assert_eq!(
            doc["batches"][0]["events"][0]["row_count_exact"], false,
            "{doc}"
        );
        assert_eq!(doc["batches"][0]["counting_stopped"], true, "{doc}");
    }

    /// The server answers with 20,000 rows at once and then searches 15 billion combinations
    /// for a match that does not exist: a wait with no row coming, for the count to end or for
    /// `-t` to. (`-t` is sqlh's own deadline for the batch since R15, so it would also expire
    /// for a result that is read without any wait; a stall is what makes the wait certain.)
    const STALL_AFTER_20000_ROWS: &str = "SELECT TOP (20000) 1 AS n FROM sys.all_objects AS x \
        CROSS JOIN sys.all_objects AS y UNION ALL SELECT 2 FROM sys.all_objects AS a \
        CROSS JOIN sys.all_objects AS b CROSS JOIN sys.all_objects AS c \
        WHERE CONVERT(bigint, a.object_id) + b.object_id + c.object_id = -1";

    /// 154 rows of 400 characters (about 60 KB, so the server sends them before it stalls), and
    /// then the same stall as above.
    const STALL_AFTER_154_WIDE_ROWS: &str = "SELECT TOP (154) REPLICATE('x', 400) AS s \
        FROM sys.all_objects AS x CROSS JOIN sys.all_objects AS y UNION ALL SELECT 'y' \
        FROM sys.all_objects AS a CROSS JOIN sys.all_objects AS b \
        CROSS JOIN sys.all_objects AS c \
        WHERE CONVERT(bigint, a.object_id) + b.object_id + c.object_id = -1";

    // A count stopped after only a few hidden rows must not read as if nothing was hidden:
    // 154 rows counted floor to 100 with one significant digit, which is the 100 rows shown. The
    // bound is one more than the rows shown, and the result is `truncated`. (The server sent at
    // least 101 of the 154 rows before it stalled, and fewer than 200; the bound is 101 for all
    // of them.)
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_stop_after_a_few_hidden_rows_still_says_that_rows_were_hidden() {
        let (p, db) = target();
        let args = [
            "--max-rows",
            "100",
            "--max-cell",
            "5",
            "-t",
            "10",
            "-Q",
            STALL_AFTER_154_WIDE_ROWS,
        ];
        let r = live(&p, &db, &args);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(
            r.stdout.contains(
                "-- 100 of ≥101 rows shown (--max-rows 100; counting stopped); 100 values cut \
                 (--max-cell 5)\n"
            ),
            "{}",
            r.stdout
        );
        let mut json_args = vec!["--format", "json"];
        json_args.extend(args);
        let r = live(&p, &db, &json_args);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        let doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("valid JSON");
        let result = &doc["batches"][0]["events"][0];
        assert_eq!(result["rows"].as_array().unwrap().len(), 100, "{doc}");
        assert_eq!(result["row_count"], 101, "{doc}");
        assert_eq!(result["row_count_exact"], false, "{doc}");
        assert_eq!(result["truncated"], true, "{doc}");
        assert_eq!(doc["batches"][0]["counting_stopped"], true, "{doc}");
    }

    // `-t` expiring while only hidden rows are counted is no failure of a read-only run: the
    // rows shown are complete, so the run reports a lower bound and ends with its own exit
    // code, and the note advises raising `-t` (not `--exact-count`, which is already on).
    // With writes allowed it stays exit 4, because the stop would skip what follows. The
    // bounded count ends such a wait on its own, after 250 ms, and then advises
    // `--exact-count`.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_timeout_during_the_count_reports_a_bound_not_exit_4() {
        let (p, db) = target();
        let sql = STALL_AFTER_20000_ROWS;
        let stopped = " rows shown (--max-rows 5; counting stopped)\n";
        let started = Instant::now();
        let args = ["--exact-count", "-t", "1", "--max-rows", "5", "-Q", sql];
        let r = live(&p, &db, &args);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(
            started.elapsed() < Duration::from_secs(6),
            "{:?}",
            started.elapsed()
        );
        assert!(r.stdout.contains(stopped), "{}", r.stdout);
        let n = bound(&r.stdout);
        assert!(is_stopped_bound(n, 5, 20_000), "{}", r.stdout);
        assert!(
            r.stdout.contains(&format!("-- 5 of ≥{n}{stopped}")),
            "{}",
            r.stdout
        );
        assert!(
            r.stdout.contains(
                "-- note: counting stopped in batch 1, so its total is a lower bound; raise -t \
                 to count longer\n"
            ),
            "{}",
            r.stdout
        );
        assert!(
            last_line(&r.stdout).starts_with("-- ok: 1 batch, counting stopped in 1, "),
            "{}",
            r.stdout
        );

        let started = Instant::now();
        let r = live(
            &p,
            &db,
            &["--allow-write", "-t", "1", "--max-rows", "5", "-Q", sql],
        );
        assert_eq!(r.code, 4, "{}{}", r.stdout, r.stderr);
        assert!(
            started.elapsed() < Duration::from_secs(6),
            "{:?}",
            started.elapsed()
        );
        assert!(!r.stdout.contains("counting stopped"), "{}", r.stdout);

        // Without --exact-count the 250 ms budget is what ends the wait, long before -t.
        let started = Instant::now();
        let r = live(&p, &db, &["--max-rows", "5", "-Q", sql]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
        assert!(r.stdout.contains(stopped), "{}", r.stdout);
        let n = bound(&r.stdout);
        assert!(is_stopped_bound(n, 5, 20_000), "{}", r.stdout);
        assert!(
            r.stdout.contains(&format!("-- 5 of ≥{n}{stopped}")),
            "{}",
            r.stdout
        );
        assert!(
            r.stdout
                .contains("so its total is a lower bound; --exact-count counts every row\n"),
            "{}",
            r.stdout
        );

        // The same stop in JSON: the five rows shown, a bound that is not an exact count, the
        // batch says it was stopped, and `truncated` follows the rows that were counted past
        // the ones shown. The bound is checked for its shape (`is_stopped_bound`), never for a
        // throughput: until the R45 verification this case and the two above took only 10,000
        // or 20,000, and failed on a valid 9,000 (rows the server sent more slowly under the
        // full parallel run; the 250 ms budget promises no count).
        let r = live(&p, &db, &["--format", "json", "--max-rows", "5", "-Q", sql]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        let doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("valid JSON");
        let result = &doc["batches"][0]["events"][0];
        assert_eq!(result["rows"].as_array().map(Vec::len), Some(5), "{doc}");
        assert_eq!(result["row_count_exact"], false, "{doc}");
        assert_eq!(result["truncated"], true, "{doc}");
        let n = result["row_count"].as_u64().expect("a row count");
        assert!(is_stopped_bound(n, 5, 20_000), "{doc}");
        assert_eq!(doc["batches"][0]["counting_stopped"], true, "{doc}");
    }

    // The other side of the `-t` rule: it is the rows shown being complete that makes the stop
    // no failure. A wait for a row that would be shown (here `--max-rows 0`, which shows every
    // row) is still exit 4, with the rows that arrived and no stopped count. So is a wait with
    // XACT_ABORT in the input: the attention that stops a count would roll the read-only
    // wrapper transaction back, which ends the run with exit 1 (sqlh's own invariant) and hides
    // the timeout, so that run counts exactly and `-t` is a failure as it always was.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_timeout_that_is_not_in_hidden_rows_is_still_exit_4() {
        let (p, db) = target();
        let with_xact_abort = format!("SET XACT_ABORT ON\nGO\n{STALL_AFTER_20000_ROWS}");
        // What the run is called, its flags, its input and the batch that times out.
        let cases: [(&str, &[&str], &str, u32); 3] = [
            // Every row is shown, so the wait is for a row that would be shown.
            (
                "max-rows 0",
                &["--max-rows", "0"],
                STALL_AFTER_20000_ROWS,
                1,
            ),
            // Rows 6 and on are hidden, but the attention would roll the wrapper back.
            ("XACT_ABORT", &["--max-rows", "5"], &with_xact_abort, 2),
            // Both at once.
            ("both", &["--max-rows", "0"], &with_xact_abort, 2),
        ];
        for (what, flags, sql, batch) in cases {
            let started = Instant::now();
            let r = live(&p, &db, &[flags, &["-t", "2", "-Q", sql]].concat());
            assert_eq!(r.code, 4, "{what}: {}{}", r.stdout, r.stderr);
            assert!(
                started.elapsed() < Duration::from_secs(8),
                "{what}: {:?}",
                started.elapsed()
            );
            let timeout = format!(
                "-- error: query timeout after 2 s in batch {batch}; raise -t or narrow the query\n"
            );
            assert!(r.stdout.contains(&timeout), "{what}: {}", r.stdout);
            assert!(
                !r.stdout.contains("counting stopped"),
                "{what}: {}",
                r.stdout
            );
            assert!(
                last_line(&r.stdout).starts_with("-- failed (exit 4): timeout, "),
                "{what}: {}",
                r.stdout
            );
        }
        // In JSON the result that was cut short is not exact, and says it was interrupted.
        let r = live(
            &p,
            &db,
            &[
                "--format",
                "json",
                "--max-rows",
                "0",
                "-t",
                "2",
                "-Q",
                STALL_AFTER_20000_ROWS,
            ],
        );
        assert_eq!(r.code, 4, "{}{}", r.stdout, r.stderr);
        let doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("valid JSON");
        let result = &doc["batches"][0]["events"][0];
        assert_eq!(result["interrupted"], true, "{doc}");
        assert_eq!(result["row_count_exact"], false, "{doc}");
        assert_eq!(doc["batches"][0]["counting_stopped"], false, "{doc}");
    }

    // Ctrl+Break while a stopped count is being cancelled ends the run as a cancel, exit 6,
    // not as a stopped count (DESIGN.md §4.4, §6): the user's cancel wins, though the budget's
    // own cancel got there first.
    //
    // A debug build can hold the run between the moment the budget's cancel has been
    // acknowledged and the moment the run decides whose cancel it was
    // (SQLH_DEBUG_STOP_HOLD_MS), and it says when the hold begins (a line on stderr), which
    // makes the moment certain. The break lands in the middle of a 2 s hold, which then ends
    // 1 s later, inside the 2 s that a break gives the work. The run therefore ends through the
    // real decision, and says so: `the statement was cancelled; the connection stayed usable`.
    // (A break that landed after the grace would end the run by the grace, with `nothing
    // confirmed the cancel`, without reaching that decision, and the test could not tell
    // whether the user's cancel is honored. A build without debug assertions has no hold, so
    // the test exists only in a build that has one.)
    #[cfg(all(windows, debug_assertions))]
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn ctrl_break_while_a_count_is_being_cancelled_is_exit_6() {
        use std::io::BufRead;
        let (p, _) = target();
        let mut child = spawn_in_group(
            Command::new(exe())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .env("SQLH_DEBUG_STOP_HOLD_MS", "2000")
                .args(["--profile", &p, "-d", SO, "-Q", &votes(5_000_000)]),
        );
        // The hold begins when the count has been stopped and the cancel acknowledged.
        let mut stderr = std::io::BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        while !line.starts_with("sqlh: debug: holding 2000 ms") {
            line.clear();
            let read = stderr.read_line(&mut line).unwrap();
            assert_ne!(read, 0, "sqlh ended before it stopped counting");
        }
        std::thread::sleep(Duration::from_millis(1000));
        let started = Instant::now();
        ctrl_break(&child);
        let status = wait_within(&mut child, Duration::from_secs(10), "Ctrl+Break");
        let elapsed = started.elapsed();
        let mut stdout = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut stdout)
            .unwrap();
        let mut rest = String::new();
        stderr.read_to_string(&mut rest).unwrap();
        assert_eq!(status.code(), Some(6), "{stdout}{rest}");
        assert!(
            stdout.contains(
                "-- error: cancelled by Ctrl+Break: the statement was cancelled; the connection \
                 stayed usable\n"
            ),
            "{stdout}"
        );
        assert!(!stdout.contains("nothing confirmed"), "{stdout}");
        assert!(!stdout.contains("counting stopped"), "{stdout}");
        assert!(
            last_line(&stdout).starts_with("-- failed (exit 6): cancelled, "),
            "{stdout}"
        );
        // The hold had a second left, and the closing lines get another.
        assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
    }

    // R14. A session that starts with XACT_ABORT ON, as a server's `user options` setting
    // would make every session, without the word in the user's SQL and without touching the
    // server: a debug build sends `SQLH_DEBUG_SESSION_PREFIX` ahead of the session setup, in
    // the same batch. The setup's `SET XACT_ABORT OFF` has to undo it before the wrapper
    // transaction begins; otherwise the attention that stops a bounded count rolls the wrapper
    // back, the next batch fails sqlh's invariant, and a last batch ends in a success with the
    // wrapper gone. (Checked to fail with the OFF taken out of the setup: exit 1, `read-only
    // guard: an error rolled back the wrapper transaction`, for the first run below.)

    /// Like `live`, with environment variables set for the run. Only the debug-only seams'
    /// tests use it.
    #[cfg(debug_assertions)]
    fn live_with(profile: &str, database: &str, env: &[(&str, &str)], args: &[&str]) -> Run {
        let mut command = Command::new(exe());
        command
            .stdin(Stdio::null())
            .args(["--profile", profile, "-d", database])
            .args(args);
        for (name, value) in env {
            command.env(name, value);
        }
        run(&mut command)
    }

    #[cfg(debug_assertions)]
    const XACT_ABORT_ON: [(&str, &str); 1] = [("SQLH_DEBUG_SESSION_PREFIX", "SET XACT_ABORT ON;")];

    #[cfg(debug_assertions)]
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_session_setup_turns_xact_abort_off() {
        let (p, db) = target();
        let probe = "SELECT CASE WHEN (@@OPTIONS & 16384) = 16384 THEN 1 ELSE 0 END AS xact_abort";
        // The prefix alone would leave it ON; the setup after it decides, in both kinds of run.
        for flags in [&[][..], &["--allow-write"][..]] {
            let r = live_with(&p, &db, &XACT_ABORT_ON, &[flags, &["-Q", probe]].concat());
            assert_eq!(r.code, 0, "{flags:?}: {}{}", r.stdout, r.stderr);
            assert!(
                r.stdout.contains("xact_abort:int\n0\n"),
                "{flags:?}: {}",
                r.stdout
            );
        }
    }

    #[cfg(debug_assertions)]
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_stopped_count_keeps_the_wrapper_in_a_session_that_started_with_xact_abort_on() {
        let (p, _) = target();
        // A bounded stop (5 million rows are more than 250 ms reads), then a batch that runs.
        let sql = format!("{}\nGO\nSELECT @@TRANCOUNT AS open_trans", votes(5_000_000));
        let r = live_with(&p, SO, &XACT_ABORT_ON, &["-Q", &sql]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.contains("counting stopped)\n"), "{}", r.stdout);
        assert!(r.stdout.contains("open_trans:int\n1\n"), "{}", r.stdout);
        assert!(
            last_line(&r.stdout).starts_with("-- ok: 2 batches, counting stopped in 1, "),
            "{}",
            r.stdout
        );
        // The stopped count is the last batch: the wrapper is intact at the end, and the run is
        // a success because of it, not in spite of its absence.
        let r = live_with(&p, SO, &XACT_ABORT_ON, &["-Q", &votes(5_000_000)]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.contains("counting stopped)\n"), "{}", r.stdout);
        assert!(!r.stdout.contains("read-only guard"), "{}", r.stdout);
        // The same in JSON, which says the batch stopped and the run is ok.
        let json = ["--format", "json", "-Q", &votes(5_000_000)];
        let r = live_with(&p, SO, &XACT_ABORT_ON, &json);
        let doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("valid JSON");
        assert_eq!(doc["ok"], true, "{doc}");
        assert_eq!(doc["batches"][0]["counting_stopped"], true, "{doc}");
    }

    // The explicit-input cases are unchanged: XACT_ABORT in the SQL still counts exactly (and
    // `-t` over it is still exit 4: `a_timeout_that_is_not_in_hidden_rows_is_still_exit_4`),
    // also in a session that started with it ON.
    #[cfg(debug_assertions)]
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn xact_abort_in_the_input_still_counts_exactly_in_such_a_session() {
        let (p, _) = target();
        let sql = format!("SET XACT_ABORT ON\nGO\n{}; PRINT 'after'", votes(3_000_000));
        let r = live_with(&p, SO, &XACT_ABORT_ON, &["-Q", &sql]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(
            r.stdout
                .contains("-- 100 of 3000000 rows shown (--max-rows 100)\n-- msg: after\n"),
            "{}",
            r.stdout
        );
        assert!(!r.stdout.contains("counting stopped"), "{}", r.stdout);
    }

    // R15: `-t` is sqlh's own elapsed deadline for a batch, from when it is sent to when its
    // last result is read, whatever the batch is doing: reading rows that are already there,
    // formatting them, waiting for the reader. The driver's own `-t` adds up only the time it
    // waits for the server, so a result that the client read as fast as the server sent it ran
    // to the end (`--allow-write -t 1` on 10 million narrow rows: 7.4 s, in
    // docs/notes/drain-experiment.md). After the deadline the statement is cancelled with an
    // attention, which the server acknowledges after the data in flight: tens of milliseconds
    // in a release build, up to 2 s measured in a debug build that can't keep up with the
    // stream. The driver waits for it 5 s at most (DESIGN.md §4.4). These tests allow `-t`
    // plus those 5 s, which a run that reads to the end (7.4 s and up) does not meet; 4 s was
    // exceeded by a debug build with the whole live suite running in parallel.
    //
    // The bound is on sqlh's own clock, the run's time less its connect (`sqlh_time`), with
    // `SETUP` for the session setup before the batch and the close after it: it is the batch
    // that `-t` and the grace bound, not the login. Measured from outside, as it was until
    // 2026-10-19, the connect counted against it: a server busy enough to take the whole 5 s
    // to acknowledge the cancel (eight runs at once, each building a 16 MB value) ended the
    // batch at `-t` plus 5 s, as designed, and the run still failed the bound by its connect,
    // 200 to 450 ms under that load (plan-history.md, Phase 5.4, Still open). The outside clock
    // keeps a looser bound, `OUTSIDE`, enforced while the run goes on (`run_bounded`, R43): a run
    // still going past it is killed and fails with what it wrote, so a hang before or after
    // its batch, which sqlh's own clock can't show, fails too, and doesn't hold the suite up.
    // Until R43 it was checked only once the run had ended, which a hung run never does.
    const GRACE: Duration = Duration::from_secs(5);
    const SETUP: Duration = Duration::from_millis(500);
    const OUTSIDE: Duration = Duration::from_secs(5);

    /// sqlh's own time for a run, less its connect: the session setup, the batches and the
    /// close. From the status line in text (`..., N ms; server/db, connect N ms`, DESIGN.md
    /// §5.1) or from `elapsed_ms` and `connect_ms` in JSON.
    fn sqlh_time(r: &Run) -> Duration {
        let ms = |text: &str| text.strip_suffix(" ms").and_then(|n| n.parse::<u64>().ok());
        let (run, connect) = match serde_json::from_str::<serde_json::Value>(&r.stdout) {
            Ok(doc) => (doc["elapsed_ms"].as_u64(), doc["connect_ms"].as_u64()),
            Err(_) => {
                let line = last_line(&r.stdout);
                // The names come between the two, so neither can be mistaken for a time.
                let run = line.find(" ms; ").and_then(|end| {
                    let head = &line[..end];
                    head.rsplit(", ").next()?.parse::<u64>().ok()
                });
                let connect = line
                    .rsplit_once(", connect ")
                    .and_then(|(_, tail)| ms(tail));
                (run, connect)
            }
        };
        match (run, connect) {
            (Some(run), Some(connect)) => Duration::from_millis(run.saturating_sub(connect)),
            _ => panic!("no run and connect time:\n{}{}", r.stdout, r.stderr),
        }
    }

    /// Runs `sql` with `-t 1`, `flags` and `env`, and asserts it kept its bound: the whole
    /// process within `-t` plus the grace, `SETUP` and `OUTSIDE`, enforced while it runs
    /// (`run_bounded`: past it the run is killed, and fails here with what it wrote), and
    /// sqlh's own time within `-t` plus the grace and `SETUP`. The run, and sqlh's own time.
    fn timed_run(
        p: &str,
        db: &str,
        env: &[(&str, &str)],
        flags: &[&str],
        sql: &str,
    ) -> (Run, Duration) {
        let bound = Duration::from_secs(1) + GRACE + SETUP;
        let mut command = Command::new(exe());
        command
            .stdin(Stdio::null())
            .args(["--profile", p, "-d", db])
            .args(flags)
            .args(["-t", "1", "-Q", sql]);
        for (name, value) in env {
            command.env(name, value);
        }
        let b = run_bounded(&mut command, bound + OUTSIDE);
        assert!(
            !b.killed,
            "{flags:?}: killed after {:?}, still running past -t plus the grace, SETUP and \
             OUTSIDE\n{}{}",
            b.took, b.run.stdout, b.run.stderr
        );
        let own = sqlh_time(&b.run);
        assert!(
            own < bound,
            "{flags:?}: sqlh {own:?}, process {:?}\n{}{}",
            b.took,
            b.run.stdout,
            b.run.stderr
        );
        (b.run, own)
    }

    /// A run with `-t 1` that has to be over within `-t` plus the grace; sqlh's own time.
    fn timed(p: &str, db: &str, flags: &[&str], sql: &str) -> (Run, Duration) {
        timed_run(p, db, &[], flags, sql)
    }

    const TIMEOUT_1: &str =
        "-- error: query timeout after 1 s in batch 1; raise -t or narrow the query\n";

    // A fast, narrow result: 10 million rows of one int. Each mode ends within the deadline
    // plus the grace, with the exit code and the output its rule gives. Where a case looks at
    // rows, a server that sent none within the second gets the plain timeout instead
    // (`no_row_in_time`); what a deadline does to rows that did arrive is also held against
    // the fake server, where their arrival is arranged (`src/db/mod.rs`, `src/output/json.rs`).
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_fast_narrow_result_is_bounded_by_t_in_every_mode() {
        /// The server sent nothing before the deadline: exit 4, and not before `-t`.
        fn no_row_in_time(r: &Run, own: Duration, json: bool) -> bool {
            let none = timed_out_before_a_row(&r.stdout, json);
            if none {
                assert_eq!(r.code, 4, "{}{}", r.stdout, r.stderr);
                assert!(own >= Duration::from_secs(1), "{own:?}: {}", r.stdout);
            }
            none
        }
        let (p, _) = target();
        let sql = &votes(10_000_000);
        // Writes allowed: exact, and a failure when the time is up (a stop could skip a COMMIT).
        let (r, _) = timed(&p, SO, &["--allow-write"], sql);
        assert_eq!(r.code, 4, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.contains(TIMEOUT_1), "{}", r.stdout);
        assert!(!r.stdout.contains("counting stopped"), "{}", r.stdout);
        assert!(
            last_line(&r.stdout).starts_with("-- failed (exit 4): timeout, "),
            "{}",
            r.stdout
        );
        // --exact-count in a read-only run: only hidden rows were being read, the rows shown
        // are complete, so the count stops with the run's own exit code (owner decision 6).
        let (r, own) = timed(&p, SO, &["--exact-count"], sql);
        if !no_row_in_time(&r, own, false) {
            assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
            let n = bound(&r.stdout);
            assert!(is_stopped_bound(n, 100, 10_000_000), "{n}\n{}", r.stdout);
            assert!(
                r.stdout.contains(&format!(
                    "-- 100 of ≥{n} rows shown (--max-rows 100; counting stopped)\n"
                )),
                "{}",
                r.stdout
            );
            assert!(
                r.stdout
                    .contains("so its total is a lower bound; raise -t to count longer\n"),
                "{}",
                r.stdout
            );
            assert!(
                last_line(&r.stdout).starts_with("-- ok: 1 batch, counting stopped in 1, "),
                "{}",
                r.stdout
            );
        }
        // Every row shown, no output limit: the rows being produced are rows to show, so it is
        // a failure. (The default read-only mode, with its 250 ms count, has nothing hidden.)
        let (r, _) = timed(&p, SO, &["--max-rows", "0", "--max-output", "0"], sql);
        assert_eq!(r.code, 4, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.contains(TIMEOUT_1), "{}", r.stdout);
        assert!(!r.stdout.contains("counting stopped"), "{}", r.stdout);
        assert!(
            last_line(&r.stdout).starts_with("-- failed (exit 4): timeout, "),
            "{}",
            r.stdout
        );
        // The same in JSON: the result that was cut is not exact, and says so.
        let json = ["--format", "json", "--max-rows", "0", "--max-output", "0"];
        let (r, own) = timed(&p, SO, &json, sql);
        assert_eq!(r.code, 4, "{}{}", r.stdout, r.stderr);
        if !no_row_in_time(&r, own, true) {
            let doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("valid JSON");
            let result = &doc["batches"][0]["events"][0];
            assert_eq!(result["interrupted"], true, "{doc}");
            assert_eq!(result["row_count_exact"], false, "{doc}");
        }
        // --max-rows 0 with an output budget: the rows past the budget are hidden, and the
        // 250 ms count ends the run long before -t. The smallest budget (4096 bytes, about 500
        // rows) is reached at any throughput; the default 1 MB needs about 125,000 rows within
        // -t, which a loaded server over a WAN didn't send (78,034 in the second, Azure VM,
        // 2026-11-13), and a live clock can't promise.
        let (r, own) = timed(&p, SO, &["--max-rows", "0", "--max-output", "4096"], sql);
        if !no_row_in_time(&r, own, false) {
            assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
            assert!(
                r.stdout
                    .contains("rows shown (--max-output; counting stopped)\n"),
                "{}",
                r.stdout
            );
            assert!(own < Duration::from_secs(4), "{own:?}");
        }
        // The ordinary bounded mode: the budget, not -t, ends it.
        let (r, own) = timed(&p, SO, &[], sql);
        if !no_row_in_time(&r, own, false) {
            assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
            assert!(
                r.stdout
                    .contains("so its total is a lower bound; --exact-count counts every row\n"),
                "{}",
                r.stdout
            );
            assert!(own < Duration::from_secs(4), "{own:?}");
        }
    }

    // A single large value that is shown (cut to --max-cell as it arrives), 256 MB built on
    // the server. The value is a row to show, so the deadline is a failure, in a read-only run
    // and with writes allowed alike, and the value is not read to its end.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_large_visible_value_is_bounded_by_t() {
        let (p, db) = target();
        // Doubled in steps, not one REPLICATE: a step ends in well under a second, where one
        // call for 300 MB cannot be interrupted, and then the server would take its time to
        // answer the attention (the driver waits for it 5 s) however quickly sqlh gives it.
        let sql = "DECLARE @v varchar(max) = REPLICATE(CAST('x' AS varchar(max)), 4000000); \
                   SET @v += @v; SET @v += @v; SET @v += @v; SET @v += @v; SET @v += @v; \
                   SET @v += @v; SELECT @v AS v";
        for flags in [
            &["--max-cell", "10"][..],
            &["--max-cell", "10", "--allow-write"][..],
            &["--max-cell", "10", "--exact-count"][..],
        ] {
            let (r, _) = timed(&p, &db, flags, sql);
            assert_eq!(r.code, 4, "{flags:?}: {}{}", r.stdout, r.stderr);
            assert!(r.stdout.contains(TIMEOUT_1), "{flags:?}: {}", r.stdout);
            assert!(
                last_line(&r.stdout).starts_with("-- failed (exit 4): timeout, "),
                "{flags:?}: {}",
                r.stdout
            );
        }
    }

    // Many small result sets: a loop that selects a row per iteration. The count budget starts
    // again with each result, so no result is long, and `--max-results` stops showing them
    // after the first few; only the deadline bounds the batch. With writes allowed it is exit
    // 4. In a read-only run the deadline can land while one of the hidden rows is being read,
    // which is the owner's exception (exit 0, a stopped count), or between results, which is a
    // failure (exit 4): either ends the run inside the bound. The loop's later passes don't run
    // after a stop, so a stopped run is `partial` (decision 45).
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn many_small_results_are_bounded_by_t() {
        let (p, db) = target();
        let sql = "DECLARE @i int = 0; WHILE @i < 20000000 BEGIN SELECT @i AS i; SET @i += 1; END";
        let (r, _) = timed(&p, &db, &["--allow-write"], sql);
        assert_eq!(r.code, 4, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.contains(TIMEOUT_1), "{}", r.stdout);
        assert!(
            last_line(&r.stdout).starts_with("-- failed (exit 4): timeout, "),
            "{}",
            r.stdout
        );
        let (r, _) = timed(&p, &db, &[], sql);
        match r.code {
            4 => assert!(r.stdout.contains(TIMEOUT_1), "{}", r.stdout),
            0 => assert!(
                last_line(&r.stdout).starts_with(
                    "-- partial: 1 batch, counting stopped in 1, the rest of batch 1 not run, "
                ),
                "{}",
                r.stdout
            ),
            code => panic!("exit {code}: {}{}", r.stdout, r.stderr),
        }
    }

    // R15, through the real loops. In a debug build `SQLH_DEBUG_ROW_WORK_US` makes `count_rows`
    // and `large_value` do that much work of their own per row and per chunk, after the read,
    // so the stream is ready at once but the batch takes far longer than `-t`: the case the
    // driver's clock (waiting time only) never sees. Taking the `pace.tick` calls out of
    // `count_rows` makes the first test last as long as the work (8 s), where the deadline ends
    // it within `-t` plus the grace.
    #[cfg(debug_assertions)]
    fn timed_with_work(p: &str, db: &str, work_us: &str, flags: &[&str], sql: &str) -> Run {
        timed_run(p, db, &[("SQLH_DEBUG_ROW_WORK_US", work_us)], flags, sql).0
    }

    #[cfg(debug_assertions)]
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_row_loop_keeps_the_deadline_when_the_work_is_sqlhs_own() {
        let (p, _) = target();
        // 20,000 rows of 400 us is 8 s of work against a 1 s deadline: a run that ignores the
        // deadline fails the bound in 8 s, where 10 million rows would take over an hour.
        let sql = &votes(20_000);
        // Shown rows, and writes allowed: a failure.
        for flags in [
            &["--allow-write"][..],
            &["--max-rows", "0", "--max-output", "0"][..],
        ] {
            let r = timed_with_work(&p, SO, "400", flags, sql);
            assert_eq!(r.code, 4, "{flags:?}: {}{}", r.stdout, r.stderr);
            assert!(r.stdout.contains(TIMEOUT_1), "{flags:?}: {}", r.stdout);
        }
        // Hidden rows only, counted exactly in a read-only run: the owner's exception.
        let r = timed_with_work(&p, SO, "400", &["--exact-count"], sql);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.contains("counting stopped"), "{}", r.stdout);
    }

    // Not mutation-sensitive, as measured: with the `pace.tick` taken out of `large_value` this
    // still passes, because every 32 KB chunk takes several socket reads and tokio's own budget
    // for those hands the runtime back often enough for the timer to run. It pins the outcome
    // (exit 4, the message, within the bound); the tick itself is pinned by the `Pace` unit tests
    // in `src/db/mod.rs`, and the row loop by the test above (mutation-checked: it fails, with
    // the run lasting its 8 s of work, when the ticks come out of `count_rows`).
    #[cfg(debug_assertions)]
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_chunk_loop_keeps_the_deadline_when_the_work_is_sqlhs_own() {
        let (p, db) = target();
        // 16 MB, built in two steps on the server (well under a second), read in 32 KB chunks:
        // 512 chunks of 5 ms of work is 2.5 s against a 1 s deadline.
        let sql = "DECLARE @v varchar(max) = REPLICATE(CAST('x' AS varchar(max)), 4000000); \
                   SET @v += @v; SET @v += @v; SELECT @v AS v";
        for flags in [
            &["--max-cell", "10"][..],
            &["--max-cell", "10", "--allow-write"][..],
        ] {
            let r = timed_with_work(&p, &db, "5000", flags, sql);
            assert_eq!(r.code, 4, "{flags:?}: {}{}", r.stdout, r.stderr);
            assert!(r.stdout.contains(TIMEOUT_1), "{flags:?}: {}", r.stdout);
        }
    }

    // plan-history.md 3.4: tests/smoke.sql against the server, compared whole with the expected
    // output in tests/golden/: every data type's rendering, escapes, cut values, the row limit,
    // temp tables in read-only mode, `GO n`, messages, a result an error cut short, errors mapped
    // to their lines and the status line. Only what changes from run to run is normalized: the
    // times, the server's name and version, the database's name, and in JSON the script's
    // path, which is the checkout's. After a deliberate change to the output, rerun with
    // SQLH_BLESS=1 to rewrite the golden files, and review the diff.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_smoke_script_matches_its_golden_output() {
        let (p, db) = target();
        let smoke = root().join("tests/smoke.sql");
        let smoke = smoke.to_str().expect("a UTF-8 path");
        let golden = root().join("tests/golden");
        let bless = std::env::var_os("SQLH_BLESS").is_some();

        let r = live(&p, &db, &["-i", smoke, "--continue-on-error"]);
        assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
        let text = normalize_status(&r.stdout, &db);
        let r = live(
            &p,
            &db,
            &["-i", smoke, "--continue-on-error", "--format", "json"],
        );
        assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
        let mut doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("valid JSON");
        normalize_json(&mut doc, &db, smoke, server_auth(&p, &db));
        let json = serde_json::to_string_pretty(&doc).unwrap() + "\n";

        for (name, actual) in [("smoke.txt", &text), ("smoke.json", &json)] {
            let path = golden.join(name);
            if bless {
                fs::create_dir_all(&golden).unwrap();
                fs::write(&path, actual).unwrap();
                continue;
            }
            let expected = fs::read_to_string(&path).unwrap_or_else(|e| {
                panic!(
                    "{}: {e}; run with SQLH_BLESS=1 to create it",
                    path.display()
                )
            });
            // A checkout may have turned the golden file's line ends into CRLF.
            let expected = expected.replace("\r\n", "\n");
            if &expected != actual {
                let line = expected
                    .lines()
                    .zip(actual.lines())
                    .position(|(e, a)| e != a)
                    .unwrap_or_else(|| expected.lines().count().min(actual.lines().count()));
                panic!(
                    "{name} differs from {} from line {}:\n  expected: {:?}\n  actual:   {:?}\n\
                     (after a deliberate change, rerun with SQLH_BLESS=1 and review the diff)",
                    path.display(),
                    line + 1,
                    expected.lines().nth(line),
                    actual.lines().nth(line)
                );
            }
        }
    }

    /// The text output with the status line's volatile parts replaced: `, 273 ms; db01/sqlh_test,
    /// connect 216 ms` becomes `, N ms; <server>/<database>, connect N ms`.
    fn normalize_status(text: &str, db: &str) -> String {
        let mut out = String::new();
        for line in text.lines() {
            let line = if line.starts_with("-- ok: ") || line.starts_with("-- failed (") {
                let (status, tail) = line
                    .split_once("; ")
                    .map_or((line, None), |(s, t)| (s, Some(t)));
                let tail_db = format!("/{db}, connect ");
                let tail = tail.map(|t| {
                    assert!(t.contains(&tail_db), "{t}");
                    "<server>/<database>, connect N ms".to_owned()
                });
                let status = match status.rsplit_once(", ") {
                    Some((head, ms)) if ms.ends_with(" ms") => format!("{head}, N ms"),
                    _ => status.to_owned(),
                };
                match tail {
                    Some(tail) => format!("{status}; {tail}"),
                    None => status,
                }
            } else {
                line.to_owned()
            };
            out.push_str(&line);
            out.push('\n');
        }
        out
    }

    /// The auth method sqlh must report for the profile, as the server saw the login in a run
    /// of its own: `auth_scheme` is `SQL` for a SQL login, `NTLM` or `KERBEROS` for Windows
    /// authentication. The profile's method varies (SQL on the owner's servers, Windows on
    /// AppVeyor's, decision 75), so a test compares against this rather than a constant, and a
    /// report of the other valid method still fails (R63).
    fn server_auth(p: &str, db: &str) -> &'static str {
        let r = live(
            p,
            db,
            &[
                "--format",
                "csv",
                "-Q",
                "SELECT auth_scheme FROM sys.dm_exec_connections WHERE session_id = @@SPID",
            ],
        );
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        match r.stdout.lines().collect::<Vec<_>>()[..] {
            ["auth_scheme", "SQL"] => "sql",
            ["auth_scheme", "NTLM" | "KERBEROS"] => "windows",
            ref other => panic!("{other:?}"),
        }
    }

    /// The JSON document with its volatile values replaced: times, the script's path (`smoke`,
    /// which is the checkout's, so a worktree's differs), and the connection's server, version,
    /// database and auth method, the last once it matches `auth` (`server_auth`).
    fn normalize_json(doc: &mut serde_json::Value, db: &str, smoke: &str, auth: &str) {
        use serde_json::Value;
        fn walk(value: &mut Value, smoke: &str) {
            match value {
                Value::Object(map) => {
                    for (key, v) in map.iter_mut() {
                        if key.ends_with("_ms") && v.is_u64() {
                            *v = Value::from("N");
                        } else if key == "source" && v.as_str() == Some(smoke) {
                            *v = Value::from("<repo>/tests/smoke.sql");
                        } else {
                            walk(v, smoke);
                        }
                    }
                }
                Value::Array(items) => items.iter_mut().for_each(|item| walk(item, smoke)),
                _ => {}
            }
        }
        walk(doc, smoke);
        let connection = &mut doc["connection"];
        assert_eq!(connection["database"], db, "{connection}");
        connection["database"] = Value::from("<database>");
        connection["server"] = Value::from("<server>");
        connection["server_version"] = Value::from("<version>");
        assert_eq!(connection["auth"], auth, "{connection}");
        connection["auth"] = Value::from("<auth>");
        if let Some(summary) = doc["summary"].as_str() {
            let summary = match summary.rsplit_once(", ") {
                Some((head, ms)) if ms.ends_with(" ms") => format!("{head}, N ms"),
                _ => summary.to_owned(),
            };
            doc["summary"] = Value::from(summary);
        }
    }

    /// Objects for one test, made after `Probe` has checked the scratch marker, each named with
    /// the probe's unique name as a prefix; dropped in reverse order, before the probe's table,
    /// when this goes out of scope, whether the test passed or not (plan-history.md 3.4).
    struct Objects {
        probe: Probe,
    }

    impl Objects {
        fn new(profile: &str, database: &str) -> Objects {
            Objects {
                probe: Probe::create(profile, database),
            }
        }

        /// A name for a new object: the probe's, plus `suffix`.
        fn name(&self, suffix: &str) -> String {
            format!("{}_{suffix}", self.probe.name)
        }

        /// Arms `drop` (idempotent: `DROP ... IF EXISTS`), then runs `create` with writes
        /// allowed, so an object whose creation fails after it committed is dropped too (R24).
        fn make(&mut self, create: &str, drop: String) {
            self.probe.cleanup.arm(drop);
            let r = self.probe.server.write(create);
            assert_eq!(r.code, 0, "{create}\n{}", r.stdout);
        }
    }

    /// `CREATE PROCEDURE name AS SELECT N'xx…x😀' AS a`, padded so the emoji's first UTF-16 unit
    /// is the line's 200th.
    fn astral_line(name: &str) -> String {
        format!(
            "{}{}' AS a",
            astral_preview(name),
            char::from_u32(0x1F600).unwrap()
        )
    }

    /// What `find --text` shows of `astral_line`: the 199 units before the emoji.
    fn astral_preview(name: &str) -> String {
        let head = format!("CREATE PROCEDURE {name} AS SELECT N'");
        let pad = "x".repeat(199 - head.encode_utf16().count());
        format!("{head}{pad}")
    }

    /// The schema commands' fixture: a table with every feature `describe` reports (an
    /// identity, a default, a check, a persisted computed column, an alias type, a filtered
    /// index with a descending key and an include, a foreign key, a trigger, descriptions), the
    /// table it references, a view, a procedure with an output parameter and a comment line, a
    /// scalar and a table-valued function, a synonym, and two tables with one name in two
    /// schemas; an XML and a columnstore index; a table, columns, an index and a view whose
    /// names need brackets; and an encrypted procedure. Every name starts with the probe's, so
    /// the test's own objects are easy to find.
    struct Schema {
        objects: Objects,
    }

    impl Schema {
        fn create(profile: &str, database: &str) -> Schema {
            let mut objects = Objects::new(profile, database);
            let n = |suffix: &str| objects.name(suffix);
            let (phone, parent, orders, ix) = (n("phone"), n("parent"), n("orders"), n("open"));
            let (trg, view, get, double, by_status, alias) = (
                n("audit"),
                n("v"),
                n("get"),
                n("double"),
                n("by_status"),
                n("alias"),
            );
            let bare = |name: &str| name.trim_start_matches("dbo.").to_owned();
            let (s1, s2) = (bare(&n("s1")), bare(&n("s2")));
            let steps: Vec<(String, String)> = vec![
                (
                    format!("CREATE TYPE {phone} FROM varchar(20) NOT NULL"),
                    format!("DROP TYPE IF EXISTS {phone}"),
                ),
                (
                    format!(
                        "CREATE TABLE {parent} (id int NOT NULL CONSTRAINT {pk} PRIMARY KEY, \
                         code nchar(4) NOT NULL)",
                        pk = bare(&n("parent_pk"))
                    ),
                    format!("DROP TABLE IF EXISTS {parent}"),
                ),
                (
                    format!(
                        "CREATE TABLE {orders} (\
                         id int IDENTITY(1, 1) NOT NULL CONSTRAINT {pk} PRIMARY KEY, \
                         parent_id int NOT NULL CONSTRAINT {fk} REFERENCES {parent} (id) \
                         ON DELETE CASCADE, \
                         status nvarchar(20) NOT NULL CONSTRAINT {df} DEFAULT (N'open'), \
                         amount decimal(10, 2) NULL CONSTRAINT {ck} CHECK (amount >= 0), \
                         total AS (amount * 2) PERSISTED, \
                         phone {phone}, \
                         created datetime2(3) NOT NULL, \
                         note nvarchar(max) NULL, \
                         doc xml NULL);\n\
                         EXEC sys.sp_addextendedproperty N'MS_Description', N'Orders, one row \
                         each', N'SCHEMA', N'dbo', N'TABLE', N'{t}';\n\
                         EXEC sys.sp_addextendedproperty N'MS_Description', N'Open, paid or \
                         void', N'SCHEMA', N'dbo', N'TABLE', N'{t}', N'COLUMN', N'status';",
                        pk = bare(&n("orders_pk")),
                        fk = bare(&n("orders_fk")),
                        df = bare(&n("orders_df")),
                        ck = bare(&n("orders_ck")),
                        t = bare(&orders),
                    ),
                    format!("DROP TABLE IF EXISTS {orders}"),
                ),
                (
                    format!(
                        "CREATE INDEX {ix} ON {orders} (status, created DESC) INCLUDE (amount) \
                         WHERE status = N'open'",
                        ix = bare(&ix)
                    ),
                    format!("DROP INDEX IF EXISTS {} ON {orders}", bare(&ix)),
                ),
                (
                    format!(
                        "CREATE TRIGGER {trg} ON {orders} AFTER INSERT, UPDATE AS SET NOCOUNT ON"
                    ),
                    format!("DROP TRIGGER IF EXISTS {trg}"),
                ),
                (
                    format!(
                        "CREATE VIEW {view} AS SELECT id, amount FROM {orders} \
                         WHERE status = N'open'"
                    ),
                    format!("DROP VIEW IF EXISTS {view}"),
                ),
                (
                    format!(
                        "CREATE PROCEDURE {get} @id int, @status nvarchar(20) = N'open', \
                         @count int OUTPUT AS\n\
                         -- ok: a comment line that reads like a status line\n\
                         SELECT @count = COUNT(*) FROM {orders} WHERE id = @id AND status = @status;"
                    ),
                    format!("DROP PROCEDURE IF EXISTS {get}"),
                ),
                (
                    format!(
                        "CREATE FUNCTION {double} (@x decimal(10, 2)) RETURNS decimal(12, 2) AS \
                         BEGIN RETURN @x * 2; END"
                    ),
                    format!("DROP FUNCTION IF EXISTS {double}"),
                ),
                (
                    format!(
                        "CREATE FUNCTION {by_status} (@status nvarchar(20)) RETURNS TABLE AS \
                         RETURN SELECT id, amount FROM {orders} WHERE status = @status"
                    ),
                    format!("DROP FUNCTION IF EXISTS {by_status}"),
                ),
                (
                    format!("CREATE SYNONYM {alias} FOR {orders}"),
                    format!("DROP SYNONYM IF EXISTS {alias}"),
                ),
                (
                    format!("CREATE SCHEMA {s1}"),
                    format!("DROP SCHEMA IF EXISTS {s1}"),
                ),
                (
                    format!("CREATE SCHEMA {s2}"),
                    format!("DROP SCHEMA IF EXISTS {s2}"),
                ),
                (
                    format!("CREATE TABLE {s1}.twin (id int NOT NULL)"),
                    format!("DROP TABLE IF EXISTS {s1}.twin"),
                ),
                (
                    format!("CREATE TABLE {s2}.twin (id int NOT NULL)"),
                    format!("DROP TABLE IF EXISTS {s2}.twin"),
                ),
                // Index types whose columns have no key order (R29's catalog follow-up).
                (
                    format!(
                        "CREATE PRIMARY XML INDEX {px} ON {orders} (doc)",
                        px = bare(&n("px"))
                    ),
                    format!("DROP INDEX IF EXISTS {} ON {orders}", bare(&n("px"))),
                ),
                (
                    format!(
                        "CREATE NONCLUSTERED COLUMNSTORE INDEX {cs} ON {parent} (id, code)",
                        cs = bare(&n("cs"))
                    ),
                    format!("DROP INDEX IF EXISTS {} ON {parent}", bare(&n("cs"))),
                ),
                // Names that only brackets keep apart (R32).
                (
                    format!(
                        "CREATE TABLE {s1}.[x.y] ([a, b] int NOT NULL, [c DESC] int NOT NULL);\n\
                         CREATE INDEX [ix odd] ON {s1}.[x.y] ([a, b], [c DESC] DESC);"
                    ),
                    format!("DROP TABLE IF EXISTS {s1}.[x.y]"),
                ),
                (
                    format!("CREATE VIEW {s1}.[v.w] AS SELECT 1 AS one"),
                    format!("DROP VIEW IF EXISTS {s1}.[v.w]"),
                ),
                // A body nobody can see (R33).
                (
                    format!(
                        "CREATE PROCEDURE {secret} WITH ENCRYPTION AS SELECT COUNT(*) FROM {orders}",
                        secret = n("secret")
                    ),
                    format!("DROP PROCEDURE IF EXISTS {}", n("secret")),
                ),
                // A line whose 200th UTF-16 unit is the first half of a surrogate pair, where
                // `find --text` cuts its preview.
                (
                    astral_line(&n("astral")),
                    format!("DROP PROCEDURE IF EXISTS {}", n("astral")),
                ),
                // For deps: a constraint that calls a function, and a procedure whose
                // references are caller-dependent, missing and in another database.
                (
                    format!(
                        "ALTER TABLE {orders} ADD CONSTRAINT {ck2} CHECK ({double}(amount) >= 0)",
                        ck2 = bare(&n("orders_ck2"))
                    ),
                    format!(
                        "IF OBJECT_ID(N'{orders}') IS NOT NULL \
                         ALTER TABLE {orders} DROP CONSTRAINT IF EXISTS {}",
                        bare(&n("orders_ck2"))
                    ),
                ),
                (
                    format!(
                        "CREATE PROCEDURE {caller} AS\n\
                         EXEC {get} 1, N'open', NULL;\n\
                         SELECT number FROM master.dbo.spt_values WHERE 1 = 0;\n\
                         SELECT * FROM {missing};",
                        caller = n("caller"),
                        get = bare(&get),
                        missing = n("missing")
                    ),
                    format!("DROP PROCEDURE IF EXISTS {}", n("caller")),
                ),
            ];
            for (create, drop) in steps {
                objects.make(&create, drop);
            }
            Schema { objects }
        }

        /// A fixture object's schema-qualified name.
        fn name(&self, suffix: &str) -> String {
            self.objects.name(suffix)
        }

        /// The same, without `dbo.`.
        fn bare(&self, suffix: &str) -> String {
            self.name(suffix).trim_start_matches("dbo.").to_owned()
        }
    }

    // schema-commands.md and plan-history.md Phase 4, against SQL Server: `describe` reports every
    // section for a table, and what applies to views, procedures, functions and synonyms; `def`
    // prints a counted block; `find`, `find --text` and `tables` match names and bodies; a name
    // resolves case-insensitively but never outside an explicit schema; an ambiguous or unknown
    // name, and another database, are refused with what to do. All read-only. It runs alone:
    // `find --text` reads the whole catalog at low deadlock priority, so other tests' DDL made
    // it the victim (error 1205, 2026-11-01, PLAN.md, Carried over from finished work).
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn schema_commands_describe_what_the_catalog_holds() {
        let (_alone, p, db) = target_alone();
        let schema = Schema::create(&p, &db);
        let run = |args: &[&str]| live(&p, &db, args);
        let ok = |args: &[&str]| {
            let r = run(args);
            assert_eq!(r.code, 0, "{args:?}\n{}", r.stdout);
            r.stdout
        };
        let has = |out: &str, line: &str| {
            assert!(
                out.lines().any(|l| l == line),
                "no line {line:?} in:\n{out}"
            );
        };
        let (orders, parent) = (schema.name("orders"), schema.name("parent"));

        // A table: every section, and the empty one on the `no rows` line.
        let out = ok(&["describe", &orders]);
        assert!(
            out.starts_with("-- object\nname\ttype\trows\tflags\tcreated\tmodified\tdescription\n"),
            "{out}"
        );
        assert!(
            out.contains(&format!("\n{orders}\tUSER_TABLE\t0\tNULL\t")),
            "{out}"
        );
        assert!(
            out.contains("\tOrders, one row each\n-- columns\n"),
            "{out}"
        );
        has(
            &out,
            "column\ttype\tnull\tidentity\tdefault\tcomputed\tdescription",
        );
        has(&out, "id\tint\t0\t1\tNULL\tNULL\tNULL");
        has(
            &out,
            "status\tnvarchar(20)\t0\t0\t(N'open')\tNULL\tOpen, paid or void",
        );
        has(
            &out,
            "total\tdecimal(12,2)\t1\t0\tNULL\t([amount]*(2)) PERSISTED\tNULL",
        );
        has(
            &out,
            &format!(
                "phone\t{} (varchar(20))\t0\t0\tNULL\tNULL\tNULL",
                schema.bare("phone")
            ),
        );
        has(&out, "created\tdatetime2(3)\t0\t0\tNULL\tNULL\tNULL");
        has(&out, "note\tnvarchar(max)\t1\t0\tNULL\tNULL\tNULL");
        has(
            &out,
            &format!(
                "{}\tCLUSTERED\t1\t1\tid\tNULL\tNULL\t0",
                schema.bare("orders_pk")
            ),
        );
        has(
            &out,
            &format!(
                "{}\tNONCLUSTERED\t0\t0\tstatus, created DESC\tamount\t([status]=N'open')\t0",
                schema.bare("open")
            ),
        );
        has(
            &out,
            &format!(
                "{}\tparent_id\t{parent}\tid\tCASCADE\tNO_ACTION\t1",
                schema.bare("orders_fk")
            ),
        );
        has(
            &out,
            &format!("{}\t([amount]>=(0))\t1", schema.bare("orders_ck")),
        );
        has(
            &out,
            &format!("{}\tINSERT, UPDATE\t0\t0", schema.bare("audit")),
        );
        has(&out, "-- no rows: referenced_by");

        // What points at a table.
        let out = ok(&["describe", &parent]);
        has(
            &out,
            &format!(
                "{}\t{orders}\tparent_id\tid\tCASCADE\tNO_ACTION\t1",
                schema.bare("orders_fk")
            ),
        );
        has(
            &out,
            "-- no rows: foreign_keys, check_constraints, triggers",
        );

        // A view, a procedure, the functions, a synonym.
        let out = ok(&["describe", &schema.name("v")]);
        assert!(
            out.contains("\tVIEW\t") && out.contains("\n-- columns\n"),
            "{out}"
        );
        has(&out, "-- no rows: indexes");
        let out = ok(&["describe", &schema.name("get")]);
        has(&out, "name\ttype\toutput\treadonly");
        has(&out, "@status\tnvarchar(20)\t0\t0");
        has(&out, "@count\tint\t1\t0");
        let out = ok(&["describe", &schema.name("double")]);
        has(&out, "(return)\tdecimal(12,2)\t1\t0");
        let out = ok(&["describe", &schema.name("by_status")]);
        assert!(
            out.contains("-- parameters\n") && out.contains("-- columns\n"),
            "{out}"
        );
        has(&out, "amount\tdecimal(10,2)\t1\t0\tNULL\tNULL\tNULL");
        let out = ok(&["describe", &schema.name("alias")]);
        assert!(
            out.contains(&format!("\tSYNONYM\t[dbo].[{}]\t", schema.bare("orders"))),
            "{out}"
        );

        // A system view, as agent trial 1 needed.
        let out = ok(&["describe", "sys.objects"]);
        has(&out, "name\tsysname\t0\t0\tNULL\tNULL\tNULL");

        // `def`: a block of exactly as many lines as it says; a `--` line inside it.
        let out = ok(&["def", &schema.name("get")]);
        assert!(
            out.starts_with(&format!(
                "-- definition: {} (SQL_STORED_PROCEDURE), 3 lines\nCREATE PROCEDURE {} @id int",
                schema.name("get"),
                schema.name("get")
            )),
            "{out}"
        );
        has(&out, "-- ok: a comment line that reads like a status line");
        // R29: cut while read, with no output limit: the cell limit is named, and the line it
        // cut in two is marked; nothing claims --max-output.
        let out = ok(&[
            "def",
            &schema.name("get"),
            "--max-cell",
            "10",
            "--max-output",
            "0",
        ]);
        assert!(
            out.starts_with(&format!(
                "-- definition: {} (SQL_STORED_PROCEDURE), first 1 line shown, the last one cut \
                 short; ",
                schema.name("get")
            )) && out.contains(" more characters not shown (--max-cell 10)\nCREATE PRO\n-- ok:"),
            "{out}"
        );
        assert!(!out.contains("--max-output"), "{out}");
        let r = run(&["def", &orders]);
        assert_eq!(r.code, 1, "{}", r.stdout);
        assert!(
            r.stdout
                .contains(&format!("for a table use: sqlh describe {orders}")),
            "{}",
            r.stdout
        );

        // Name resolution: any case, any schema for an unqualified name; an explicit schema
        // is kept; ambiguous and unknown names say what to do; another database is refused.
        let out = ok(&["describe", &schema.bare("parent").to_uppercase()]);
        assert!(out.contains(&format!("\n{parent}\tUSER_TABLE\t")), "{out}");
        let r = run(&["describe", "twin"]);
        assert_eq!(r.code, 1, "{}", r.stdout);
        assert!(
            r.stdout.contains(&format!(
                "-- error: ambiguous name twin: {}.twin, {}.twin; qualify it with the schema",
                schema.bare("s1"),
                schema.bare("s2")
            )),
            "{}",
            r.stdout
        );
        assert!(
            ok(&["describe", &format!("{}.twin", schema.bare("s2"))]).contains("\tUSER_TABLE\t")
        );
        let r = run(&[
            "describe",
            &format!("{}.{}", schema.bare("s1"), schema.bare("parent")),
        ]);
        assert_eq!(
            r.code, 1,
            "an explicit schema is never set aside: {}",
            r.stdout
        );
        assert!(
            r.stdout.contains("-- error: no object named "),
            "{}",
            r.stdout
        );
        let r = run(&["describe", "master.dbo.spt_values"]);
        assert_eq!(r.code, 3, "{}", r.stdout);
        assert!(r.stdout.contains("run with -d master"), "{}", r.stdout);

        // `find`, by name and in bodies; `tables` by pattern.
        let stem = schema.bare("orders");
        let out = ok(&["find", &stem]);
        has(&out, &format!("{orders}\tUSER_TABLE"));
        let out = ok(&["find", "@count", "--text"]);
        assert!(
            out.contains(&format!(
                "{}\tSQL_STORED_PROCEDURE\t1\tCREATE PROCEDURE",
                schema.name("get")
            )),
            "{out}"
        );
        let probe = schema
            .objects
            .probe
            .name
            .trim_start_matches("dbo.")
            .to_owned();
        let out = ok(&["tables", &format!("{probe}*")]);
        assert!(out.contains(&format!("\n{orders}\ttable\t0\t")), "{out}");
        assert!(out.contains(&format!("\n{parent}\ttable\t0\t")), "{out}");
        assert!(
            out.contains(&format!("\n{}\tview\tNULL\t", schema.name("v"))),
            "{out}"
        );

        // Index types with no key order list the columns they cover as their keys.
        let out = ok(&["describe", &orders]);
        has(
            &out,
            &format!("{}\tXML\t0\t0\tdoc\tNULL\tNULL\t0", schema.bare("px")),
        );
        let out = ok(&["describe", &parent]);
        has(
            &out,
            &format!(
                "{}\tNONCLUSTERED COLUMNSTORE\t0\t0\tid, code\tNULL\tNULL\t0",
                schema.bare("cs")
            ),
        );

        // R32: a name that needs brackets is shown in them, in names and in lists, and given
        // back it reaches the same object.
        let s1 = schema.bare("s1");
        let odd = format!("{s1}.[x.y]");
        let out = ok(&["describe", &odd]);
        assert!(out.contains(&format!("\n{odd}\tUSER_TABLE\t0\t")), "{out}");
        has(&out, "a, b\tint\t0\t0\tNULL\tNULL\tNULL");
        has(
            &out,
            "ix odd\tNONCLUSTERED\t0\t0\t[a, b], [c DESC] DESC\tNULL\tNULL\t0",
        );
        let out = ok(&["tables", &format!("{s1}.*")]);
        assert!(out.contains(&format!("\n{odd}\ttable\t0\t")), "{out}");
        let out = ok(&["def", &format!("{s1}.[v.w]")]);
        assert!(
            out.starts_with(&format!("-- definition: {s1}.[v.w] (VIEW), 1 line\n")),
            "{out}"
        );

        // R27: an invalid qualifier is refused (exit 3), never set aside for the object's name.
        let long = "s".repeat(129);
        let get = schema.bare("get");
        for name in [
            format!("[{long}].{get}"),
            format!("[{long}].dbo.{get}"),
            format!("[{long}].{db}.dbo.{get}"),
        ] {
            let r = run(&["def", &name]);
            assert_eq!(r.code, 3, "{name}: {}", r.stdout);
            assert!(!r.stdout.contains("-- definition"), "{}", r.stdout);
        }
        // R28: SQL Server decides whether a database part is the current database: in another
        // case it is (the server's collation is case-insensitive); one that doesn't exist is
        // refused.
        let out = ok(&[
            "describe",
            &format!("{}..{}", db.to_uppercase(), schema.bare("parent")),
        ]);
        assert!(out.contains(&format!("\n{parent}\tUSER_TABLE\t")), "{out}");
        let r = run(&["describe", "sqlh_no_such_db.dbo.x"]);
        assert_eq!(r.code, 3, "{}", r.stdout);
        assert!(
            r.stdout.contains("there is no database sqlh_no_such_db"),
            "{}",
            r.stdout
        );

        // deps (schema-commands.md §6.7): both directions, with the part of an object that
        // holds a reference (`via`) and what SQL Server says about it (`note`).
        let fk = schema.bare("orders_fk");
        let ck2 = schema.bare("orders_ck2");
        let (double, get, alias) = (
            schema.name("double"),
            schema.name("get"),
            schema.name("alias"),
        );
        let out = ok(&["deps", &orders]);
        assert!(out.starts_with("-- uses\nname\ttype\tvia\tnote\n"), "{out}");
        has(
            &out,
            &format!("{parent}\tUSER_TABLE\tforeign key {fk}\tNULL"),
        );
        has(
            &out,
            &format!("{double}\tSQL_SCALAR_FUNCTION\tcheck {ck2}\tschema-bound"),
        );
        has(&out, "-- used_by");
        has(&out, &format!("{get}\tSQL_STORED_PROCEDURE\tNULL\tNULL"));
        has(&out, &format!("{}\tVIEW\tNULL\tNULL", schema.name("v")));
        has(
            &out,
            &format!(
                "{}\tSQL_INLINE_TABLE_VALUED_FUNCTION\tNULL\tNULL",
                schema.name("by_status")
            ),
        );
        has(&out, &format!("{alias}\tSYNONYM\tNULL\tNULL"));
        let out = ok(&["deps", &parent]);
        has(
            &out,
            &format!("{orders}\tUSER_TABLE\tforeign key {fk}\tNULL"),
        );
        has(&out, "-- no rows: uses");
        let out = ok(&["deps", &double]);
        has(
            &out,
            &format!("{orders}\tUSER_TABLE\tcheck {ck2}\tschema-bound"),
        );
        let out = ok(&["deps", &alias]);
        has(&out, &format!("{orders}\tUSER_TABLE\tNULL\tNULL"));
        let caller = schema.name("caller");
        let out = ok(&["deps", &caller]);
        has(
            &out,
            &format!("{}\tNULL\tNULL\tcaller-dependent", schema.bare("get")),
        );
        has(&out, "master.dbo.spt_values\tNULL\tNULL\tother database");
        has(
            &out,
            &format!("{}\tNULL\tNULL\tnot found", schema.name("missing")),
        );
        let out = ok(&["deps", &get]);
        has(&out, &format!("{orders}\tUSER_TABLE\tNULL\tNULL"));
        has(
            &out,
            &format!("{caller}\tSQL_STORED_PROCEDURE\tNULL\tcaller-dependent"),
        );

        // R33: a body nobody can see (an encrypted procedure) isn't searched, and doesn't fail
        // the search; its name is still found.
        let secret = schema.name("secret");
        let out = ok(&["find", &probe, "--text"]);
        has(&out, &format!("{secret}\tSQL_STORED_PROCEDURE"));
        assert!(
            !out.contains(&format!("\n{secret}\tSQL_STORED_PROCEDURE\t")),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "\n{}\tSQL_STORED_PROCEDURE\t1\t",
                schema.name("get")
            )),
            "{out}"
        );
        // The preview stops before a character it would cut in half.
        let astral = schema.name("astral");
        has(
            &out,
            &format!(
                "{astral}\tSQL_STORED_PROCEDURE\t1\t{}",
                astral_preview(&astral)
            ),
        );
        // A login that sees a view (it may read it) but not its body: the same. It may see one
        // function's body, which is searched.
        let reader = Reader::create(&p, &db);
        let (view, by_status) = (schema.name("v"), schema.name("by_status"));
        let r = reader.probe.server.write(&format!(
            "REVOKE VIEW DEFINITION FROM [{login}];\n\
             GRANT VIEW DEFINITION ON {by_status} TO [{login}];",
            login = reader.login
        ));
        assert_eq!(r.code, 0, "{}", r.stdout);
        // Without VIEW DEFINITION on the database, SQL Server shows no dependencies at all, so
        // deps refuses rather than answer "none".
        let r = reader.run(&["deps", &orders]);
        assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
        assert!(
            r.stdout
                .contains("-- error: deps needs VIEW DEFINITION on the database"),
            "{}",
            r.stdout
        );
        let r = reader.run(&["find", &probe, "--text"]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        has(&r.stdout, &format!("{view}\tVIEW"));
        assert!(
            !r.stdout.contains(&format!("\n{view}\tVIEW\t")),
            "{}",
            r.stdout
        );
        assert!(
            r.stdout.contains(&format!(
                "\n{by_status}\tSQL_INLINE_TABLE_VALUED_FUNCTION\t1\tCREATE FUNCTION"
            )),
            "{}",
            r.stdout
        );

        // JSON: each section's result is labeled; an empty one is kept.
        let r = run(&["--format", "json", "describe", &parent]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        let doc: serde_json::Value = serde_json::from_str(&r.stdout).expect("one document");
        let labels: Vec<&str> = doc["batches"][0]["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["label"].as_str())
            .collect();
        assert_eq!(
            labels,
            [
                "object",
                "columns",
                "indexes",
                "foreign_keys",
                "referenced_by",
                "check_constraints",
                "triggers"
            ]
        );
    }

    /// Where `save_level` keeps the scratch database's compatibility level while a test has
    /// changed it: a table of the tests' own, with one fixed name, so a run killed before its
    /// cleanup leaves the level for the next run to put back before its first live test
    /// (`put_back_left_level`).
    const SAVED_LEVEL: &str = "dbo.probe_compatibility_level";

    /// The current database's compatibility level.
    const LEVEL: &str =
        "SELECT compatibility_level AS level FROM sys.databases WHERE database_id = DB_ID()";

    /// The first statement of every batch that saves, changes or restores the level: unless
    /// the current database is `sqlh_test` with its scratch marker, the only database whose
    /// level a test may change (owner decision 21), THROW ends the batch.
    const ONLY_SQLH_TEST: &str = "IF DB_NAME() <> N'sqlh_test' \
        OR OBJECT_ID(N'dbo.sqlh_scratch', N'U') IS NULL \
        THROW 50000, N'only sqlh_test, marked as scratch, may have its compatibility level \
        changed (owner decision 21)', 1;";

    /// The one value a query's text output holds: its first row's first column.
    fn first_value(out: &str) -> Option<&str> {
        out.lines()
            .filter(|l| !l.starts_with("-- "))
            .nth(1)
            .and_then(|row| row.split('\t').next())
    }

    /// The one value a query returns: its first row's first column, as text shows it.
    fn value(server: &dyn Server, sql: &str) -> String {
        let r = server.query(sql);
        assert_eq!(r.code, 0, "{sql}\n{}", r.stdout);
        first_value(&r.stdout)
            .unwrap_or_else(|| panic!("no value from {sql}:\n{}", r.stdout))
            .to_owned()
    }

    /// 13 is SQL Server 2016, 16 is 2022. A test whose expectation depends on the version states
    /// each one rather than skipping (PLAN.md, SQL Server 2016 support).
    fn server_major(server: &dyn Server) -> u32 {
        let sql = "SELECT CAST(SERVERPROPERTY('ProductMajorVersion') AS int) AS major";
        value(server, sql).parse().unwrap()
    }

    /// Puts back the level `SAVED_LEVEL` holds, then drops the table, which it keeps if the
    /// level can't be set, so the level is tried again later; nothing without the table. The
    /// level test's cleanup (`save_level`) and the start-of-run step (`put_back_left_level`).
    fn restore_level() -> String {
        format!(
            "{ONLY_SQLH_TEST}\n\
             IF OBJECT_ID(N'{SAVED_LEVEL}', N'U') IS NOT NULL\n\
             BEGIN\n\
             DECLARE @set nvarchar(100) = (SELECT N'ALTER DATABASE CURRENT SET \
             COMPATIBILITY_LEVEL = ' + CAST(level AS nvarchar(3)) FROM {SAVED_LEVEL});\n\
             BEGIN TRY\n\
             EXEC (@set);\n\
             DROP TABLE {SAVED_LEVEL};\n\
             END TRY\n\
             BEGIN CATCH\n\
             THROW;\n\
             END CATCH;\n\
             END"
        )
    }

    /// The start-of-run step (`hold_scratch`, owner decision 21): a run killed while the level
    /// test had changed the scratch database's compatibility level (or whose restore failed)
    /// left `SAVED_LEVEL`, and the level test's own restore (`restore_level`) puts that level
    /// back before any other test runs at the changed one. Without the table nothing is
    /// written, so a database where the level test never ran (it refuses all but
    /// `sqlh_test`) is only read. An error says why and, for the restore, gives the SQL that
    /// finishes it.
    fn put_back_left_level(server: &dyn Server) -> Result<(), String> {
        let check = format!(
            "SELECT CASE WHEN OBJECT_ID(N'{SAVED_LEVEL}', N'U') IS NULL THEN 0 ELSE 1 END \
             AS saved"
        );
        let r = server.query(&check);
        match (r.code, first_value(&r.stdout)) {
            (0, Some("0")) => Ok(()),
            (0, Some("1")) => {
                let restore = restore_level();
                let r = server.write(&restore);
                if r.code == 0 {
                    return Ok(());
                }
                Err(format!(
                    "a live run changed {db}'s compatibility level and did not put it back \
                     (it was killed, or its restore failed; {SAVED_LEVEL} holds the level), \
                     and putting it back failed (exit {code}), so no live test runs; to \
                     finish it, run: {restore}\n\
                     {out}{err}",
                    db = server.database(),
                    code = r.code,
                    out = r.stdout,
                    err = r.stderr
                ))
            }
            _ => Err(format!(
                "the live tests' check for a compatibility level a live run did not put back \
                 ({SAVED_LEVEL} in {db}) failed (exit {code}), so no live test runs:\n\
                 {out}{err}",
                db = server.database(),
                code = r.code,
                out = r.stdout,
                err = r.stderr
            )),
        }
    }

    /// Saves the scratch database's compatibility level in `SAVED_LEVEL` (owner decision 21)
    /// and returns it; a table a killed run left is kept, since its level is the one to put
    /// back. The restore (`restore_level`) is armed on `objects`' cleanup first (R24), so it
    /// runs when the test ends, failed or not; a run killed first leaves the table for the
    /// next run's start (`put_back_left_level`).
    fn save_level(objects: &mut Objects) -> String {
        objects.probe.cleanup.arm(restore_level());
        let r = objects.probe.server.write(&format!(
            "{ONLY_SQLH_TEST}\n\
             IF OBJECT_ID(N'{SAVED_LEVEL}', N'U') IS NULL\n\
             SELECT compatibility_level AS level INTO {SAVED_LEVEL} \
             FROM sys.databases WHERE database_id = DB_ID();"
        ));
        assert_eq!(
            r.code, 0,
            "saving the compatibility level failed:\n{}",
            r.stdout
        );
        value(
            &*objects.probe.server,
            &format!("SELECT level FROM {SAVED_LEVEL}"),
        )
    }

    /// Sets the scratch database's compatibility level; refused by the server unless
    /// `save_level` has saved the level to put back.
    fn set_level(objects: &Objects, level: u8) {
        let sql = format!(
            "{ONLY_SQLH_TEST}\n\
             IF OBJECT_ID(N'{SAVED_LEVEL}', N'U') IS NULL \
             THROW 50000, N'the compatibility level to put back is not saved', 1;\n\
             ALTER DATABASE CURRENT SET COMPATIBILITY_LEVEL = {level};"
        );
        let r = objects.probe.server.write(&sql);
        assert_eq!(r.code, 0, "{sql}\n{}", r.stdout);
    }

    // R37 (owner decision 21): from compatibility level 110, describe aggregates its lists
    // with STRING_AGG, which takes any character, so an index on a column whose name XML can't
    // carry (U+001B) is described at 110 and at 120, where the FOR XML PATH form sqlh used
    // there before failed (error 6841). At 100, which refuses WITHIN GROUP, the FOR XML form
    // still gives every list of an ordinary table (index keys and includes, foreign key columns
    // both ways, trigger events), in order. The level is saved, and its restore armed, before
    // it is changed; the test runs alone while it is, and checks that it was put back.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn describe_shows_any_name_from_compatibility_level_110() {
        let (_alone, p, db) = target_alone();
        // The check every level batch starts with refuses another database (here alone, and
        // read-only: there is nothing in it to refuse but itself).
        let refused = live(&p, "master", &["-Q", ONLY_SQLH_TEST]);
        assert_eq!(refused.code, 1, "{}", refused.stdout);
        assert!(
            refused.stdout.contains(
                "only sqlh_test, marked as scratch, may have its compatibility level changed"
            ),
            "{}",
            refused.stdout
        );
        let mut objects = Objects::new(&p, &db);
        let original = save_level(&mut objects);
        let server = objects.probe.server.clone();
        let bare = |name: &str| name.trim_start_matches("dbo.").to_owned();
        let (odd, odd_ix) = (objects.name("odd"), bare(&objects.name("odd_ix")));
        let (plain, trg) = (objects.name("plain"), objects.name("plain_trg"));
        let (pk, fk, ix) = (
            bare(&objects.name("plain_pk")),
            bare(&objects.name("plain_fk")),
            bare(&objects.name("plain_ix")),
        );
        // A valid delimited name holding U+001B, made with NCHAR so no command holds the
        // character itself.
        objects.make(
            &format!(
                "DECLARE @c sysname = QUOTENAME(N'a' + NCHAR(27) + N'b');\n\
                 DECLARE @sql nvarchar(max) = N'CREATE TABLE {odd} (id int NOT NULL, ' + @c \
                 + N' int NOT NULL, note int NULL); \
                 CREATE INDEX {odd_ix} ON {odd} (id, ' + @c + N' DESC) INCLUDE (note);';\n\
                 EXEC (@sql);"
            ),
            format!("DROP TABLE IF EXISTS {odd}"),
        );
        objects.make(
            &format!(
                "CREATE TABLE {plain} (id int NOT NULL, code int NOT NULL, note int NULL, \
                 parent_id int NULL, parent_code int NULL, \
                 CONSTRAINT {pk} PRIMARY KEY (id, code), \
                 CONSTRAINT {fk} FOREIGN KEY (parent_id, parent_code) \
                 REFERENCES {plain} (id, code));\n\
                 CREATE INDEX {ix} ON {plain} (code, note DESC) INCLUDE (parent_id);"
            ),
            format!("DROP TABLE IF EXISTS {plain}"),
        );
        objects.make(
            &format!("CREATE TRIGGER {trg} ON {plain} AFTER INSERT, DELETE AS SET NOCOUNT ON"),
            format!("DROP TRIGGER IF EXISTS {trg}"),
        );
        let described = |name: &str, level: u8| {
            set_level(&objects, level);
            assert_eq!(value(&*server, LEVEL), level.to_string());
            let r = live(&p, &db, &["describe", name]);
            assert_eq!(r.code, 0, "describe {name} at level {level}:\n{}", r.stdout);
            r.stdout
        };
        let has = |out: &str, line: &str| {
            assert!(
                out.lines().any(|l| l == line),
                "no line {line:?} in:\n{out}"
            );
        };

        // SQL Server 2016 has no STRING_AGG, so FOR XML has to carry this name there and can't:
        // the columns are shown, then the server's error (schema-commands.md §3).
        let major = server_major(&*server);
        for level in [110, 120] {
            if major >= 14 {
                let out = described(&odd, level);
                has(&out, "a\\x1Bb\tint\t0\t0\tNULL\tNULL\tNULL");
                has(
                    &out,
                    &format!("{odd_ix}\tNONCLUSTERED\t0\t0\tid, [a\\x1Bb] DESC\tnote\tNULL\t0"),
                );
            } else {
                set_level(&objects, level);
                let r = live(&p, &db, &["describe", &odd]);
                assert_eq!(r.code, 1, "describe {odd} at level {level}:\n{}", r.stdout);
                has(&r.stdout, "a\\x1Bb\tint\t0\t0\tNULL\tNULL\tNULL");
                assert!(r.stdout.contains("-- error 6841 "), "{}", r.stdout);
            }
        }

        let out = described(&plain, 100);
        has(
            &out,
            &format!("{pk}\tCLUSTERED\t1\t1\tid, code\tNULL\tNULL\t0"),
        );
        has(
            &out,
            &format!("{ix}\tNONCLUSTERED\t0\t0\tcode, note DESC\tparent_id\tNULL\t0"),
        );
        has(
            &out,
            &format!("{fk}\tparent_id, parent_code\t{plain}\tid, code\tNO_ACTION\tNO_ACTION\t1"),
        );
        has(
            &out,
            &format!("{fk}\t{plain}\tparent_id, parent_code\tid, code\tNO_ACTION\tNO_ACTION\t1"),
        );
        has(&out, &format!("{}\tINSERT, DELETE\t0\t0", bare(&trg)));

        // The cleanup puts the saved level back and drops the table that held it.
        drop(objects);
        assert_eq!(value(&*server, LEVEL), original, "the level is put back");
        assert_eq!(
            value(
                &*server,
                &format!("SELECT OBJECT_ID(N'{SAVED_LEVEL}', N'U') AS saved")
            ),
            "NULL",
            "the saved level's table is dropped"
        );
    }

    // F03 (plan-history.md 1.5), end to end: every shape the review got past the guard is refused
    // by the real binary before anything runs, and a sequence it would have advanced is where it
    // was. (Unit tests in src/guard.rs cover the classifier; this is the regression against a
    // server.)
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_guard_refuses_what_the_review_got_past_it() {
        let (p, db) = target();
        let mut objects = Objects::new(&p, &db);
        let seq = objects.name("seq");
        objects.make(
            &format!("CREATE SEQUENCE {seq} AS bigint START WITH 1"),
            format!("DROP SEQUENCE IF EXISTS {seq}"),
        );
        let t = objects.probe.name.clone();
        for sql in [
            format!("SELECT NEXT VALUE FOR {seq} AS n"),
            format!("EXEC sys.sp_spaceused N'{t}', N'true'"),
            "EXEC Lnk.master.sys.sp_who".to_owned(),
            "EXEC sales.sp_who".to_owned(),
            "INSERT ##shared_sqlh VALUES (1)".to_owned(),
        ] {
            let r = live(&p, &db, &["-Q", &sql]);
            assert_eq!(r.code, 5, "{sql}\n{}", r.stdout);
            assert!(
                r.stdout.contains("; nothing was run. "),
                "{sql}\n{}",
                r.stdout
            );
        }
        let current = live(
            &p,
            &db,
            &[
                "-Q",
                &format!(
                    "SELECT CAST(current_value AS bigint) AS v FROM sys.sequences \
                     WHERE object_id = OBJECT_ID(N'{seq}')"
                ),
            ],
        );
        assert!(
            current.stdout.contains("v:bigint\n1\n"),
            "{}",
            current.stdout
        );
    }

    // plan-history.md 3.4: a write reaches a table with a filtered index (which refuses writes from
    // a session whose SET options are wrong, error 1934) and fires its trigger; a foreign key's
    // refusal is an ordinary SQL error mapped to its line; without --allow-write none of it
    // runs.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn writes_reach_filtered_indexes_triggers_and_foreign_keys() {
        let (p, db) = target();
        let mut objects = Objects::new(&p, &db);
        let (parent, child, log) = (
            objects.name("parent"),
            objects.name("child"),
            objects.name("log"),
        );
        let (ix, trg) = (objects.name("ix"), objects.name("trg"));
        objects.make(
            &format!("CREATE TABLE {log} (id int NOT NULL)"),
            format!("DROP TABLE IF EXISTS {log}"),
        );
        objects.make(
            &format!("CREATE TABLE {parent} (id int NOT NULL PRIMARY KEY, active bit NOT NULL)"),
            format!("DROP TABLE IF EXISTS {parent}"),
        );
        objects.make(
            &format!("CREATE TABLE {child} (parent_id int NOT NULL REFERENCES {parent} (id))"),
            format!("DROP TABLE IF EXISTS {child}"),
        );
        let ix_name = ix.trim_start_matches("dbo.");
        objects.make(
            &format!("CREATE INDEX {ix_name} ON {parent} (id) WHERE active = 1"),
            format!("DROP INDEX IF EXISTS {ix_name} ON {parent}"),
        );
        objects.make(
            &format!(
                "CREATE TRIGGER {trg} ON {parent} AFTER INSERT AS \
                 INSERT {log} (id) SELECT id FROM inserted"
            ),
            format!("DROP TRIGGER IF EXISTS {trg}"),
        );

        let insert = format!("INSERT {parent} VALUES (1, 1)");
        let refused = live(&p, &db, &["-Q", &insert]);
        assert_eq!(refused.code, 5, "{}", refused.stdout);

        let written = live(&p, &db, &["--allow-write", "-Q", &insert]);
        assert_eq!(written.code, 0, "{}", written.stdout);
        let logged = live(
            &p,
            &db,
            &["-Q", &format!("SELECT COUNT(*) AS n FROM {log}")],
        );
        assert!(logged.stdout.contains("n:int\n1\n"), "{}", logged.stdout);

        let orphan = format!("PRINT 'first'\nINSERT {child} VALUES (99)");
        let failed = live(&p, &db, &["--allow-write", "-Q", &orphan]);
        assert_eq!(failed.code, 1, "{}", failed.stdout);
        assert!(
            failed
                .stdout
                .contains("-- error 547 (severity 16, state 0, line 2): "),
            "{}",
            failed.stdout
        );
    }

    // The review's open item (Phase 2 completion review): a procedure's large result. Under
    // --allow-write a count is exact, inside a procedure as anywhere, and the statement after
    // the procedure runs.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_procedures_large_result_is_counted_exactly_with_writes_allowed() {
        let (p, db) = target();
        let mut objects = Objects::new(&p, &db);
        let proc = objects.name("rows");
        objects.make(
            &format!("CREATE PROCEDURE {proc} AS {}", votes(300_000)),
            format!("DROP PROCEDURE IF EXISTS {proc}"),
        );
        let r = live(
            &p,
            &db,
            &[
                "--allow-write",
                "-Q",
                &format!("EXEC {proc}; PRINT 'after'"),
            ],
        );
        assert_eq!(r.code, 0, "{}", r.stdout);
        assert!(
            r.stdout
                .contains("-- 100 of 300000 rows shown (--max-rows 100)\n-- msg: after\n"),
            "{}",
            r.stdout
        );
        // Read-only, the guard refuses a procedure of the user's before anything runs.
        let r = live(&p, &db, &["-Q", &format!("EXEC {proc}")]);
        assert_eq!(r.code, 5, "{}", r.stdout);
    }

    // The review's open item: a cursor's FETCHes are result sets of one row each; past
    // --max-results they are hidden and counted, and the run ends normally.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_cursors_fetches_past_max_results_are_counted() {
        let (p, db) = target();
        let sql = format!(
            "DECLARE c CURSOR LOCAL FAST_FORWARD FOR {};\n\
             OPEN c;\n\
             DECLARE @i int = 0;\n\
             WHILE @i < 30 BEGIN FETCH NEXT FROM c; SET @i += 1; END\n\
             CLOSE c; DEALLOCATE c;\n\
             PRINT 'after'",
            votes(1_000)
        );
        let r = live(&p, &db, &["--max-results", "5", "-Q", &sql]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        assert_eq!(r.stdout.matches("-- 1 row\n").count(), 5, "{}", r.stdout);
        assert!(r.stdout.contains("-- msg: after\n"), "{}", r.stdout);
        assert!(
            r.stdout.contains(
                "-- note: 25 more result sets not shown (--max-results 5)
"
            ),
            "{}",
            r.stdout
        );
    }

    // The review's open item: SET ROWCOUNT ends a result early on the server's side, so the
    // count is the server's, exact, and the footer says how many rows the limit showed.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn set_rowcount_gives_an_exact_count() {
        let (p, db) = target();
        let sql = format!("SET ROWCOUNT 500;\n{};\nSET ROWCOUNT 0;", votes(5_000_000));
        let r = live(&p, &db, &["--max-rows", "10", "-Q", &sql]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        assert!(
            r.stdout
                .contains("-- 10 of 500 rows shown (--max-rows 10)\n"),
            "{}",
            r.stdout
        );
        assert!(!r.stdout.contains("counting stopped"), "{}", r.stdout);
    }

    /// A low-privilege login for one test (owner decision 5, plan-history.md 3.4): `db_datareader`
    /// in the scratch database and `VIEW DEFINITION`, nothing else. It is made through the test
    /// profile with a random password that never leaves this process and the sqlh processes it
    /// starts: the SQL that sets it reaches sqlh on stdin (never a command line or a file), and
    /// runs as the login get it from `SQLCMDPASSWORD` in their own environment (the test
    /// profile's stored password is for its own login only, so sqlh uses the variable). The
    /// login and its user are dropped when this goes out of scope, and if its creation fails
    /// partway (R24): the drop is armed before the login is made.
    struct Reader {
        probe: Probe,
        login: String,
        password: String,
    }

    impl Reader {
        fn create(profile: &str, database: &str) -> Reader {
            Reader::on(Live::server(profile, database))
        }

        fn on(server: Rc<dyn Server>) -> Reader {
            // The probe checks the scratch marker before anything is written.
            let mut probe = Probe::on(server);
            // One login per reader: the live tests run in parallel, and two readers of one
            // process sharing a name would refuse each other's CREATE LOGIN, or drop the
            // login under each other.
            static READERS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = READERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let login = format!("sqlh_reader_{}_{n}", std::process::id());
            let password = random_password();
            let database = probe.database().to_owned();
            // Holds no password, so a failure report can show it.
            probe.cleanup.arm(format!(
                "USE [{database}];\n\
                 IF USER_ID(N'{login}') IS NOT NULL DROP USER [{login}];\n\
                 USE master;\n\
                 IF SUSER_ID(N'{login}') IS NOT NULL DROP LOGIN [{login}];"
            ));
            let sql = format!(
                "USE master;\n\
                 CREATE LOGIN [{login}] WITH PASSWORD = N'{password}';\n\
                 USE [{database}];\n\
                 CREATE USER [{login}] FOR LOGIN [{login}];\n\
                 ALTER ROLE db_datareader ADD MEMBER [{login}];\n\
                 GRANT VIEW DEFINITION TO [{login}];"
            );
            let r = probe.server.write(&sql);
            // The output can't hold the password: sqlh never echoes its input.
            assert_eq!(r.code, 0, "creating the reader login failed:\n{}", r.stdout);
            Reader {
                probe,
                login,
                password,
            }
        }

        /// sqlh as the reader: the test profile's server, this login, `args`.
        fn run(&self, args: &[&str]) -> Run {
            let mut command = Command::new(exe());
            command
                .stdin(Stdio::null())
                .env("SQLCMDPASSWORD", &self.password)
                .args([
                    "--profile",
                    self.probe.profile(),
                    "-d",
                    self.probe.database(),
                ])
                .args(["-U", &self.login])
                .args(args);
            run(&mut command)
        }
    }

    /// A server for the fixtures' own tests (R24): records every query and write, fails one
    /// that contains `fail_on` (exit 1, as a SQL error would end it), and answers every query
    /// with `answer` (1 at first: the scratch marker is there).
    struct Fake {
        log: RefCell<Vec<String>>,
        reports: RefCell<Vec<String>>,
        fail_on: RefCell<Vec<String>>,
        answer: RefCell<String>,
    }

    impl Fake {
        fn new(fail_on: &[&str]) -> Rc<Fake> {
            Rc::new(Fake {
                log: RefCell::new(Vec::new()),
                reports: RefCell::new(Vec::new()),
                fail_on: RefCell::new(fail_on.iter().map(|s| s.to_string()).collect()),
                answer: RefCell::new("scratch:int\n1\n".into()),
            })
        }

        /// Whether `sql` is one to fail.
        fn fails(&self, sql: &str) -> bool {
            self.fail_on
                .borrow()
                .iter()
                .any(|f| sql.contains(f.as_str()))
        }

        /// The log, each entry cut to its first line.
        fn steps(&self) -> Vec<String> {
            self.log
                .borrow()
                .iter()
                .map(|sql| sql.lines().next().unwrap_or("").to_owned())
                .collect()
        }
    }

    impl Server for Fake {
        fn profile(&self) -> &str {
            "fake"
        }
        fn database(&self) -> &str {
            "scratch"
        }
        fn query(&self, sql: &str) -> Run {
            self.log.borrow_mut().push(format!("query: {sql}"));
            Run {
                code: if self.fails(sql) { 1 } else { 0 },
                stdout: self.answer.borrow().clone(),
                stderr: String::new(),
            }
        }
        fn write(&self, sql: &str) -> Run {
            self.log.borrow_mut().push(sql.to_owned());
            Run {
                code: if self.fails(sql) { 1 } else { 0 },
                stdout: String::new(),
                stderr: String::new(),
            }
        }
        fn report(&self, line: &str) {
            self.reports.borrow_mut().push(line.to_owned());
        }
    }

    /// The scratch lock for the fixtures' own tests: each move goes in the fake's log.
    struct FakeLock(Rc<Fake>);

    impl FakeLock {
        fn note(&self, step: &str) -> std::io::Result<()> {
            self.0.log.borrow_mut().push(format!("lock: {step}"));
            Ok(())
        }
    }

    impl ScratchLock for FakeLock {
        fn exclusive(&self) -> std::io::Result<()> {
            self.note("exclusive")
        }
        fn shared(&self) -> std::io::Result<()> {
            self.note("shared")
        }
        fn release(&self) -> std::io::Result<()> {
            self.note("release")
        }
    }

    // R24: a reader whose setup fails after its login was made (the batch fails at a later
    // statement) is cleaned up: the drop was armed first, and runs before the probe's table
    // goes. Nothing is written before the scratch check.
    #[test]
    fn a_reader_whose_setup_fails_is_cleaned_up() {
        let fake = Fake::new(&["GRANT VIEW DEFINITION"]);
        let server: Rc<dyn Server> = fake.clone();
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Reader::on(server);
        }));
        assert!(failed.is_err(), "the setup's failure is the test's");
        let steps = fake.steps();
        assert!(steps[0].starts_with("query: SELECT CASE WHEN OBJECT_ID(N'dbo.sqlh_scratch'"));
        assert!(steps[1].starts_with("CREATE TABLE dbo.probe_"), "{steps:?}");
        assert_eq!(steps[2], "USE master;", "the login batch: {steps:?}");
        assert_eq!(steps[3], "USE [scratch];", "the login's cleanup: {steps:?}");
        assert!(
            steps[4].starts_with("DROP TABLE IF EXISTS dbo.probe_"),
            "{steps:?}"
        );
        assert_eq!(steps.len(), 5, "{steps:?}");
        let log = fake.log.borrow();
        assert!(log[3].contains("DROP LOGIN [sqlh_reader_"), "{}", log[3]);
        assert!(!log[3].contains("PASSWORD"), "{}", log[3]);
        assert!(fake.reports.borrow().is_empty());
    }

    // R24: an object whose CREATE fails after committing (or whose success can't be
    // confirmed) is dropped with the rest, in reverse order; a cleanup that fails is reported
    // with the SQL that finishes it, without a panic, and the others still run.
    #[test]
    fn objects_are_dropped_even_when_a_create_fails_and_failed_drops_are_reported() {
        let fake = Fake::new(&["CREATE TRIGGER", "DROP SEQUENCE"]);
        let server: Rc<dyn Server> = fake.clone();
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut objects = Objects {
                probe: Probe::on(server),
            };
            let (seq, trg) = (objects.name("seq"), objects.name("trg"));
            objects.make(
                &format!("CREATE SEQUENCE {seq}"),
                format!("DROP SEQUENCE IF EXISTS {seq}"),
            );
            objects.make(
                &format!("CREATE TRIGGER {trg} ON x AFTER INSERT AS RETURN"),
                format!("DROP TRIGGER IF EXISTS {trg}"),
            );
        }));
        assert!(failed.is_err());
        let steps = fake.steps();
        let tail: Vec<&str> = steps[4..]
            .iter()
            .map(|s| s.split(" dbo.").next().unwrap_or(""))
            .collect();
        assert_eq!(
            tail,
            [
                "DROP TRIGGER IF EXISTS",
                "DROP SEQUENCE IF EXISTS",
                "DROP TABLE IF EXISTS"
            ],
            "{steps:?}"
        );
        let reports = fake.reports.borrow();
        assert_eq!(reports.len(), 1, "{reports:?}");
        assert!(
            reports[0].starts_with("live test cleanup failed in scratch (exit 1); to finish it, run: DROP SEQUENCE IF EXISTS dbo.probe_"),
            "{}",
            reports[0]
        );
    }

    // Owner decision 21 (R24): the level's restore is armed before the level is saved, so a
    // save or a change that fails still puts the level back, before the probe's table goes.
    // Each of these batches starts with the check that makes the server refuse it outside
    // sqlh_test, and a change also checks that the level to put back is saved.
    #[test]
    fn a_changed_compatibility_level_is_put_back_even_when_a_step_fails() {
        for fail_on in [
            format!("INTO {SAVED_LEVEL}"),
            "COMPATIBILITY_LEVEL = 110".to_owned(),
        ] {
            let fake = Fake::new(&[fail_on.as_str()]);
            let server: Rc<dyn Server> = fake.clone();
            let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut objects = Objects {
                    probe: Probe::on(server),
                };
                save_level(&mut objects);
                set_level(&objects, 110);
            }));
            assert!(failed.is_err(), "{fail_on}");
            let log = fake.log.borrow();
            let at_save = fail_on.starts_with("INTO");
            assert_eq!(log.len(), if at_save { 5 } else { 7 }, "{fail_on}: {log:?}");
            assert!(log[0].starts_with("query: SELECT CASE WHEN OBJECT_ID(N'dbo.sqlh_scratch'"));
            assert!(log[1].starts_with("CREATE TABLE dbo.probe_"), "{log:?}");
            // The level's batches: the save, then (when it worked) the read and the change.
            let mut level = vec![&log[2]];
            if !at_save {
                assert_eq!(log[3], format!("query: SELECT level FROM {SAVED_LEVEL}"));
                assert!(
                    log[4].contains(&format!(
                        "IF OBJECT_ID(N'{SAVED_LEVEL}', N'U') IS NULL THROW 50000"
                    )) && log[4].ends_with("SET COMPATIBILITY_LEVEL = 110;"),
                    "{}",
                    log[4]
                );
                level.push(&log[4]);
            }
            assert!(
                log[2].contains(&format!("INTO {SAVED_LEVEL} ")),
                "{}",
                log[2]
            );
            // Then the cleanup: the restore, and last the probe's table.
            let restore = &log[log.len() - 2];
            assert!(
                restore.contains(&format!("EXEC (@set);\nDROP TABLE {SAVED_LEVEL};")),
                "{restore}"
            );
            assert_eq!(
                *restore,
                restore_level(),
                "the start-of-run step's restore too"
            );
            level.push(restore);
            for sql in level {
                assert!(sql.starts_with(ONLY_SQLH_TEST), "{sql}");
            }
            assert!(
                log[log.len() - 1].starts_with("DROP TABLE IF EXISTS dbo.probe_"),
                "{log:?}"
            );
            assert!(fake.reports.borrow().is_empty());
        }
    }

    // Owner decision 21: a level a killed run left changed is put back once per test process,
    // before any live test holds the scratch lock: alone (exclusive), with the level test's
    // own guarded restore; then the lock is let go, and the test takes the hold it asked for.
    // Without a saved level nothing is written. If the restore or the check fails, the lock
    // is let go and never taken, and every live test in the process fails with that reason
    // without trying again.
    #[test]
    fn a_level_a_killed_run_left_is_put_back_before_any_live_test_runs() {
        let check = format!(
            "query: SELECT CASE WHEN OBJECT_ID(N'{SAVED_LEVEL}', N'U') IS NULL THEN 0 ELSE 1 \
             END AS saved"
        );
        let restore = restore_level();
        assert!(restore.starts_with(ONLY_SQLH_TEST), "{restore}");
        let holds = |fake: &Rc<Fake>, holds: &[Hold]| {
            let (lock, start) = (FakeLock(fake.clone()), OnceLock::new());
            holds
                .iter()
                .map(|&hold| hold_scratch(&start, &lock, &**fake, hold))
                .collect::<Vec<_>>()
        };

        // A saved level, and the first test shares, or is the level test: the level is put
        // back alone; later tests only take their holds.
        for (order, taken) in [
            (
                [Hold::Shared, Hold::Alone, Hold::Shared],
                ["lock: shared", "lock: exclusive", "lock: shared"],
            ),
            (
                [Hold::Alone, Hold::Shared, Hold::Shared],
                ["lock: exclusive", "lock: shared", "lock: shared"],
            ),
        ] {
            let fake = Fake::new(&[]);
            assert!(holds(&fake, &order).iter().all(|r| r.is_ok()));
            let mut steps = vec![
                "lock: exclusive",
                check.as_str(),
                restore.as_str(),
                "lock: release",
            ];
            steps.extend(taken);
            assert_eq!(*fake.log.borrow(), steps);
        }

        // Nothing saved: nothing written.
        let fake = Fake::new(&[]);
        *fake.answer.borrow_mut() = "saved:int\n0\n".into();
        assert!(holds(&fake, &[Hold::Shared]).iter().all(|r| r.is_ok()));
        assert_eq!(
            *fake.log.borrow(),
            [
                "lock: exclusive",
                check.as_str(),
                "lock: release",
                "lock: shared"
            ]
        );

        // The restore fails, or the check: no test takes the lock, each fails the same way,
        // and nothing is tried again.
        for fail_on in ["EXEC (@set)", "AS saved"] {
            let fake = Fake::new(&[fail_on]);
            let ends = holds(&fake, &[Hold::Shared, Hold::Shared, Hold::Alone]);
            let why = ends[0].clone().expect_err(fail_on);
            assert!(ends.iter().all(|r| *r == Err(why.clone())), "{ends:?}");
            let mut steps = vec!["lock: exclusive", check.as_str()];
            if fail_on == "EXEC (@set)" {
                steps.push(restore.as_str());
                assert!(
                    why.starts_with(&format!(
                        "a live run changed scratch's compatibility level and did not put it \
                         back (it was killed, or its restore failed; {SAVED_LEVEL} holds the \
                         level), and putting it back failed (exit 1), so no live test runs; \
                         to finish it, run: {restore}\n"
                    )),
                    "{why}"
                );
            } else {
                assert!(
                    why.starts_with(&format!(
                        "the live tests' check for a compatibility level a live run did not \
                         put back ({SAVED_LEVEL} in scratch) failed (exit 1), so no live test \
                         runs:\n"
                    )),
                    "{why}"
                );
            }
            steps.push("lock: release");
            assert_eq!(*fake.log.borrow(), steps, "{fail_on}");
        }
    }

    // R24: a failed scratch check writes nothing, and so arms nothing to undo.
    #[test]
    fn nothing_is_written_or_dropped_without_the_scratch_marker() {
        struct Unmarked(Rc<Fake>);
        impl Server for Unmarked {
            fn profile(&self) -> &str {
                "fake"
            }
            fn database(&self) -> &str {
                "production"
            }
            fn query(&self, sql: &str) -> Run {
                self.0.log.borrow_mut().push(format!("query: {sql}"));
                Run {
                    code: 0,
                    stdout: "scratch:int\n0\n".into(),
                    stderr: String::new(),
                }
            }
            fn write(&self, sql: &str) -> Run {
                self.0.write(sql)
            }
            fn report(&self, line: &str) {
                self.0.report(line)
            }
        }
        let fake = Fake::new(&[]);
        let server: Rc<dyn Server> = Rc::new(Unmarked(fake.clone()));
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Reader::on(server);
        }));
        assert!(failed.is_err());
        assert_eq!(fake.log.borrow().len(), 1, "{:?}", fake.log.borrow());
    }

    /// 128 random bits as a password that meets SQL Server's complexity policy: the keys of
    /// std's `RandomState` come from the operating system's random source.
    fn random_password() -> String {
        use std::hash::BuildHasher;
        let state = std::collections::hash_map::RandomState::new();
        let (a, b) = (state.hash_one(1u8), state.hash_one(2u8));
        format!("Aa1!{a:016x}{b:016x}")
    }

    // Owner decision 5 (plan-history.md 3.4): the database's permissions are the boundary, as
    // DESIGN.md §7 says. A login with only read rights reads; asked to write, with --allow-write
    // getting past sqlh's guard, the server refuses (error 229) and nothing changes; without
    // --allow-write, sqlh's guard refuses first.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_read_only_login_reads_and_the_server_refuses_its_writes() {
        let (p, db) = target();
        let reader = Reader::create(&p, &db);
        let t = reader.probe.name.clone();

        let r = reader.run(&["-Q", &format!("SELECT COUNT(*) AS n FROM {t}")]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.contains("n:int\n0\n"), "{}", r.stdout);

        let insert = format!("INSERT {t} VALUES (1)");
        let refused = reader.run(&["-Q", &insert]);
        assert_eq!(refused.code, 5, "{}", refused.stdout);

        let denied = reader.run(&["--allow-write", "-Q", &insert]);
        assert_eq!(denied.code, 1, "{}", denied.stdout);
        assert!(
            denied.stdout.contains("-- error 229 (severity 14, "),
            "{}",
            denied.stdout
        );
        let count = live(&p, &db, &["-Q", &format!("SELECT COUNT(*) AS n FROM {t}")]);
        assert!(count.stdout.contains("n:int\n0\n"), "{}", count.stdout);
        assert!(
            !denied.stdout.contains(&reader.password) && !denied.stderr.contains(&reader.password),
            "the password never appears in the output"
        );
    }

    // mssql-tds 0.3.0 (docs/notes/driver-0.3.0.md §3): an empty image is 0x, as DESIGN.md §5.1
    // says, and only a NULL one is NULL; 0.2.0 decoded both as NULL. Checked on the plain row
    // path and on the column cursor, which a max column puts the result on, in every format.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn an_empty_image_is_0x_and_only_a_null_one_is_null() {
        let (p, db) = target();
        let plain = "SELECT CAST(0x AS image) AS e, CAST(NULL AS image) AS n";
        let cursor = "SELECT CAST(0x AS image) AS e, CAST(NULL AS image) AS n, \
                      CAST('x' AS varchar(max)) AS m";
        let r = live(&p, &db, &["-Q", plain]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        assert!(
            r.stdout.contains("e:image\tn:image\n0x\tNULL\n"),
            "{}",
            r.stdout
        );
        let r = live(&p, &db, &["-Q", cursor]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        assert!(r.stdout.contains("\n0x\tNULL\tx\n"), "{}", r.stdout);
        for (sql, json_rows, csv) in [
            (plain, r#""rows":[["0x",null]]"#, "e,n\n0x,\n"),
            (cursor, r#""rows":[["0x",null,"x"]]"#, "e,n,m\n0x,,x\n"),
        ] {
            let r = live(&p, &db, &["--format", "json", "-Q", sql]);
            assert_eq!(r.code, 0, "{}", r.stdout);
            assert!(r.stdout.contains(json_rows), "{}", r.stdout);
            let r = live(&p, &db, &["--format", "csv", "-Q", sql]);
            assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
            assert!(r.stdout.starts_with(csv), "{}", r.stdout);
        }
    }

    // Decision 71: under vector feature version 2 a float32 vector prints as it did under
    // version 1, in every format (SQL Server 2025). A float16 one needs the database's
    // PREVIEW_FEATURES, which sqlh_test leaves off (turning it on is a database-level change
    // outside decision 21), so the server refuses the type and sqlh's native rendering is
    // checked by the unit tests in `db::value`; with the setting on, this checks what the server
    // sends (run on a throwaway Azure VM, 2026-11-14). SQL Server 2016 has no vector type.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_vector_prints_its_elements_at_their_own_precision() {
        let (p, db) = target();
        let server = Live::server(&p, &db);
        let float32 = "SELECT CAST('[0.1,2,-3.5,1e-8]' AS vector(4)) AS v";
        let float16 = "SELECT CAST('[0.1,2,-3.5,65504]' AS vector(4, float16)) AS v";
        if server_major(&*server) < 17 {
            let r = live(&p, &db, &["-Q", float32]);
            assert_eq!(r.code, 1, "{}", r.stdout);
            assert!(
                r.stdout.contains(
                    "-- error 243 (severity 16, state 1, line 1): Type vector is not a \
                               defined system type."
                ),
                "{}",
                r.stdout
            );
            return;
        }
        let shown = |sql: &str, ty: &str, elements: &str| {
            let r = live(&p, &db, &["-Q", sql]);
            assert_eq!(r.code, 0, "{}", r.stdout);
            assert!(
                r.stdout
                    .starts_with(&format!("-- result 1\nv:{ty}\n{elements}\n-- 1 row\n")),
                "{}",
                r.stdout
            );
            let r = live(&p, &db, &["--format", "json", "-Q", sql]);
            assert_eq!(r.code, 0, "{}", r.stdout);
            assert!(
                r.stdout.contains(&format!(
                    r#""columns":[{{"name":"v","type":"{ty}","nullable":true}}],"rows":[["{elements}"]]"#
                )),
                "{}",
                r.stdout
            );
            let r = live(&p, &db, &["--format", "csv", "-Q", sql]);
            assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
            assert!(
                r.stdout.starts_with(&format!("v\n\"{elements}\"\n")),
                "{}",
                r.stdout
            );
        };
        shown(float32, "vector", "[0.1,2,-3.5,1e-8]");
        let preview = value(
            &*server,
            "SELECT CAST(value AS int) AS on_ FROM sys.database_scoped_configurations \
             WHERE name = N'PREVIEW_FEATURES'",
        );
        if preview == "1" {
            // SQL Server 2025 build 17.0.1155 sent float16 down-level to sqlh, which asks for
            // version 2 (2026-11-14, driver-0.4.0.md §10 item 8), as JSON text in its own
            // exponent form, which sqlh shows as written. A server that sends it natively gets
            // sqlh's own form, checked here as well.
            let header = live(&p, &db, &["-Q", float16]).stdout;
            if header.starts_with("-- result 1\nv:vector\n") {
                shown(float16, "vector", "[0.1,2,-3.5,65504]");
            } else {
                shown(
                    float16,
                    "varchar(max)",
                    "[9.9975586e-002,2.0000000e+000,-3.5000000e+000,6.5504000e+004]",
                );
            }
        } else {
            let r = live(&p, &db, &["-Q", float16]);
            assert_eq!(r.code, 1, "{}", r.stdout);
            assert!(
                r.stdout.contains(
                    "-- error 195 (severity 15, state 1, line 1): 'float16' is not a recognized \
                     vector base type."
                ),
                "{}",
                r.stdout
            );
        }
    }

    // Decision 30(d): what the refusal offers runs. TOP (1) reads the first index it reaches and
    // stops, so the call over every database costs the test server next to nothing, where the
    // same call counted in full took over 45 s on a cold 2016 instance.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn what_the_wildcard_stats_refusal_offers_runs() {
        let (p, db) = target();
        for (sql, shape) in [
            (
                "SELECT TOP (1) database_id FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, \
                 NULL, 'LIMITED')",
                "database_id:smallint\n",
            ),
            (
                "SELECT TOP (1) database_id FROM sys.dm_db_index_physical_stats(NULL, NULL, NULL, \
                 NULL, NULL)",
                "database_id:smallint\n",
            ),
            (
                "SELECT COUNT_BIG(*) AS levels FROM sys.dm_db_index_physical_stats(DB_ID(), \
                 OBJECT_ID(N'dbo.sqlh_scratch'), NULL, NULL, 'DETAILED')",
                "levels:bigint\n",
            ),
        ] {
            let r = live(&p, &db, &["-Q", sql]);
            assert_eq!(r.code, 0, "{sql}\n{}{}", r.stdout, r.stderr);
            assert!(r.stdout.contains(shape), "{sql}\n{}", r.stdout);
        }
    }

    // schema-commands.md §6.1: `info`'s last column names the server-wide permissions that decide
    // which server reads a login has, as the server answers for it: `sysadmin` for the owner's
    // login (in `info` and in `profiles test`, whose header is typed), `none` for a reader with
    // nothing on the server, then each permission granted alone and in the fixed order. VIEW
    // SERVER STATE hides the two SQL Server 2022 permissions it implies; on 2016 those and VIEW
    // ANY ERROR LOG don't exist (the grant doesn't parse), and are never listed.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn info_names_the_logins_server_permissions() {
        let (p, db) = target();
        // The row under the header that ends in `server_permissions`, and its last value.
        let permissions = |r: &Run, header_end: &str| -> String {
            assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
            let mut lines = r.stdout.lines();
            let header = lines.find(|l| l.starts_with("server")).unwrap_or_default();
            assert!(header.ends_with(header_end), "{}", r.stdout);
            let row = lines.next().unwrap_or_default();
            assert_eq!(
                row.split('\t').count(),
                header.split('\t').count(),
                "{}",
                r.stdout
            );
            row.rsplit('\t').next().unwrap_or_default().to_owned()
        };
        let named = "\tauth_scheme\tserver_time\tserver_permissions";
        let typed = "\tserver_time:datetimeoffset(7)\tserver_permissions:nvarchar(114)";
        assert_eq!(permissions(&live(&p, &db, &["info"]), named), "sysadmin");
        let mut test = Command::new(exe());
        test.stdin(Stdio::null()).args(["profiles", "test", &p]);
        assert_eq!(permissions(&run(&mut test), typed), "sysadmin");

        let reader = Reader::create(&p, &db);
        let login = reader.login.clone();
        let server = |sql: &str| {
            let sql = sql.replace("{login}", &login);
            let r = reader.probe.server.write(&format!("USE master; {sql}"));
            assert_eq!(r.code, 0, "{sql}\n{}", r.stdout);
        };
        let shown = || permissions(&reader.run(&["info"]), named);
        // VIEW DEFINITION on the scratch database isn't VIEW ANY DEFINITION on the server.
        assert_eq!(shown(), "none");
        let mut cases = vec![
            ("GRANT VIEW SERVER STATE TO [{login}];", "VIEW SERVER STATE"),
            (
                "GRANT VIEW ANY DEFINITION TO [{login}];",
                "VIEW ANY DEFINITION",
            ),
            (
                "ALTER SERVER ROLE securityadmin ADD MEMBER [{login}];",
                "securityadmin",
            ),
        ];
        let modern = server_major(&*reader.probe.server) >= 16;
        if modern {
            cases.extend([
                (
                    "GRANT VIEW ANY ERROR LOG TO [{login}];",
                    "VIEW ANY ERROR LOG",
                ),
                (
                    "GRANT VIEW SERVER PERFORMANCE STATE TO [{login}];",
                    "VIEW SERVER PERFORMANCE STATE",
                ),
                (
                    "GRANT VIEW SERVER SECURITY STATE TO [{login}];",
                    "VIEW SERVER SECURITY STATE",
                ),
            ]);
        }
        for (grant, expected) in cases {
            server(grant);
            assert_eq!(shown(), expected, "{grant}");
            server(
                &grant
                    .replace("GRANT ", "REVOKE ")
                    .replace(" TO [", " FROM [")
                    .replace(" ADD MEMBER [", " DROP MEMBER ["),
            );
            assert_eq!(shown(), "none", "after undoing {grant}");
        }

        // Several at once, in the fixed order whatever the grants' order.
        server(
            "ALTER SERVER ROLE securityadmin ADD MEMBER [{login}]; \
             GRANT VIEW ANY DEFINITION TO [{login}]; GRANT VIEW SERVER STATE TO [{login}];",
        );
        assert_eq!(
            shown(),
            "VIEW SERVER STATE, VIEW ANY DEFINITION, securityadmin"
        );
        if modern {
            server(
                "GRANT VIEW ANY ERROR LOG TO [{login}]; \
                 GRANT VIEW SERVER PERFORMANCE STATE TO [{login}];",
            );
            assert_eq!(
                shown(),
                "VIEW SERVER STATE, VIEW ANY ERROR LOG, VIEW ANY DEFINITION, securityadmin",
                "VIEW SERVER STATE hides what it implies"
            );
            server(
                "REVOKE VIEW SERVER STATE FROM [{login}]; \
                 GRANT VIEW SERVER SECURITY STATE TO [{login}];",
            );
            assert_eq!(
                shown(),
                "VIEW SERVER PERFORMANCE STATE, VIEW SERVER SECURITY STATE, VIEW ANY ERROR LOG, \
                 VIEW ANY DEFINITION, securityadmin"
            );
        } else {
            // VIEW ANY ERROR LOG is SQL Server 2022's: before that, the grant doesn't parse.
            let grant = format!("USE master; GRANT VIEW ANY ERROR LOG TO [{login}];");
            let r = reader.probe.server.write(&grant);
            assert_eq!(r.code, 1, "{grant}\n{}", r.stdout);
            assert!(r.stdout.contains("-- error 102 "), "{}", r.stdout);
            assert_eq!(
                shown(),
                "VIEW SERVER STATE, VIEW ANY DEFINITION, securityadmin"
            );
        }
    }

    /// A text run's rows (the lines after the first header, up to the first `-- ` line), each
    /// split at its tabs.
    fn section_rows(stdout: &str) -> Vec<Vec<&str>> {
        stdout
            .lines()
            .skip_while(|line| line.starts_with("-- "))
            .skip(1)
            .take_while(|line| !line.starts_with("-- "))
            .map(|line| line.split('\t').collect())
            .collect()
    }

    /// Whether `errorlog --agent` found no Agent log at all. AppVeyor's certification
    /// (decision 75) starts only the database engine, so an instance whose Agent never ran is
    /// possible there and its answer unmeasured (schema-commands.md §6.9): exit 1 with this
    /// error is taken, never exit 10.
    fn no_agent_log(r: &Run) -> bool {
        r.code == 1
            && r.stdout
                .starts_with("-- error: this server lists no SQL Server Agent log archives\n")
    }

    /// An `errorlog --agent` run's rows, the run made without `--since`: its section, possibly
    /// empty and then with decision 93's note, or none when the server lists no Agent log
    /// (`no_agent_log`).
    fn agent_log_rows(r: &Run) -> Vec<Vec<&str>> {
        if no_agent_log(r) {
            return Vec::new();
        }
        assert_eq!(r.code, 0, "{}", r.stdout);
        assert!(
            r.stdout.starts_with("-- agent_log\ntime\tlevel\ttext\n")
                || r.stdout.starts_with("-- no rows: agent_log (archive 0, "),
            "{}",
            r.stdout
        );
        section_rows(&r.stdout)
    }

    // schema-commands.md §6.9 as the owner (sysadmin): the server's log, newest first, in its
    // section; the Agent log with its levels as words, and its search's matching lines; an archive
    // past the last is exit 1 and never the driver's protocol error (exit 10, U14). A server
    // with no Agent log may answer `--agent` so (`no_agent_log`), and then has no Agent rows to
    // check.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn errorlog_reads_the_servers_and_the_agents_log() {
        let (p, db) = target();
        let r = live(&p, &db, &["errorlog", "--max-rows", "0"]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        assert!(
            r.stdout.starts_with("-- server_log\ntime\tsource\ttext\n"),
            "{}",
            r.stdout
        );
        let rows = section_rows(&r.stdout);
        assert!(!rows.is_empty(), "{}", r.stdout);
        for pair in rows.windows(2) {
            assert!(pair[0][0] >= pair[1][0], "newest first: {pair:?}");
        }
        // The server's trailing CR LF is gone.
        assert!(
            rows.iter().all(|row| !row[2].ends_with("\\r\\n")),
            "{}",
            r.stdout
        );
        // Decision 93: a search with nothing in archive 0 says how far back it read, and that
        // `--since` or `--archive` reads further, or that archive 0 is all the server keeps;
        // a window needs no note.
        let absent = format!("sqlh_absent_{}_zq", std::process::id());
        let r = live(&p, &db, &["errorlog", "--search", &absent]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        let note = r
            .stdout
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("-- no rows: server_log (archive 0, from "))
            .and_then(|rest| rest.strip_suffix(')'))
            .unwrap_or_else(|| panic!("the note:\n{}", r.stdout));
        let (from, further) = note.split_at(note.len().min(16));
        let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        assert!(
            from.len() == 16
                && digits(&from[0..4])
                && &from[4..5] == "-"
                && digits(&from[5..7])
                && &from[7..8] == "-"
                && digits(&from[8..10])
                && &from[10..11] == " "
                && digits(&from[11..13])
                && &from[13..14] == ":"
                && digits(&from[14..16]),
            "a server-local minute: {}",
            r.stdout
        );
        assert!(
            matches!(
                further,
                "; --since or --archive reads further back" | ", the oldest the server keeps"
            ),
            "{}",
            r.stdout
        );
        let r = live(&p, &db, &["errorlog", "--since", "1m", "--search", &absent]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        assert!(
            r.stdout.starts_with("-- no rows: server_log\n-- ok: "),
            "{}",
            r.stdout
        );
        let r = live(&p, &db, &["errorlog", "--agent", "--max-rows", "0"]);
        let agent_log = agent_log_rows(&r);
        assert!(
            agent_log
                .iter()
                .all(|row| matches!(row[1], "error" | "warning" | "info")),
            "{}",
            r.stdout
        );
        // The Agent log's search keeps the matching lines alone (decision 90): every row
        // matches. The search is a line shown whole, with no escape in it, and where the log
        // has one, a line sharing its second and level with a line it isn't in: decision 89's
        // companions would bring that line, so the check tells the two rules apart.
        let searchable = |row: &&Vec<&str>| {
            let text = row[2].trim();
            !text.is_empty() && text.len() < 400 && !row[2].contains(['\\', '…'])
        };
        let companion = |probe: &Vec<&str>| {
            let lower = probe[2].trim().to_lowercase();
            agent_log.iter().any(|row| {
                (row[0], row[1]) == (probe[0], probe[1]) && !row[2].to_lowercase().contains(&lower)
            })
        };
        let probe = agent_log
            .iter()
            .filter(searchable)
            .find(|row| companion(row))
            .or_else(|| {
                eprintln!(
                    "no Agent log line shares its second and level with another it isn't in: \
                     decision 90's difference from companions is unchecked on this server"
                );
                agent_log.iter().find(searchable)
            });
        if let Some(probe) = probe {
            let search = probe[2].trim();
            let r = live(
                &p,
                &db,
                &["errorlog", "--agent", "--search", search, "--max-rows", "0"],
            );
            assert_eq!(r.code, 0, "{search}: {}", r.stdout);
            let rows = section_rows(&r.stdout);
            // The search ignores case (decision 94).
            let lower = search.to_lowercase();
            assert!(!rows.is_empty(), "{search}: {}", r.stdout);
            assert!(
                rows.iter()
                    .all(|row| row[2].to_lowercase().contains(&lower)),
                "{search}: {}",
                r.stdout
            );
        }
        for agent in [&[][..], &["--agent"][..]] {
            let mut args = vec!["errorlog", "--archive", "99"];
            args.extend(agent);
            let r = live(&p, &db, &args);
            if !agent.is_empty() && no_agent_log(&r) {
                continue;
            }
            assert_eq!(r.code, 1, "{args:?}: {}", r.stdout);
            let log = if agent.is_empty() {
                "the error log"
            } else {
                "the SQL Server Agent log"
            };
            assert!(
                r.stdout.starts_with(&format!(
                    "-- error: {log} has no archive 99; it keeps 0 to "
                )),
                "{}",
                r.stdout
            );
        }
    }

    // Decisions 84 and 89: a failed login of the test's own makes a known entry, and a search
    // finds it whole: its `Error: 18456` line above its `Login failed` line, the two together
    // (same time and source), newest first. A window that starts inside archive 1 reads back
    // into it: its newest line is returned with archive 0's.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn errorlog_finds_a_whole_entry_and_reads_back_through_archives() {
        let (p, db) = target();
        let login = format!("sqlh_nologin_{}", std::process::id());
        let mut attempt = Command::new(exe());
        attempt
            .stdin(Stdio::null())
            .env("SQLCMDPASSWORD", random_password())
            .args(["--profile", &p, "-d", &db, "-U", &login, "-Q", "SELECT 1"]);
        let r = run(&mut attempt);
        assert_eq!(r.code, 2, "{}", r.stdout);
        let r = live(&p, &db, &["errorlog", "--since", "10m", "--search", &login]);
        assert_eq!(r.code, 0, "{}", r.stdout);
        let rows = section_rows(&r.stdout);
        let failed = rows
            .iter()
            .position(|row| row[2].starts_with(&format!("Login failed for user '{login}'.")))
            .unwrap_or_else(|| panic!("no Login failed line:\n{}", r.stdout));
        let line = &rows[failed];
        assert_eq!(line[1], "Logon", "{}", r.stdout);
        // Its Error line is above it among the lines of its time and source, not necessarily
        // next to it: other tests' failed logins of the same moment come too, and their lines
        // can interleave with this one's.
        assert!(
            rows[..failed]
                .iter()
                .rev()
                .take_while(|row| (row[0], row[1]) == (line[0], line[1]))
                .any(|row| row[2].starts_with("Error: 18456, Severity: 14, State: ")),
            "{}",
            r.stdout
        );
        // Decision 94: the search ignores case and accents on every server. Both test servers'
        // own collations are accent-sensitive, so this misses unless the search sets its own.
        let unlike = login.to_uppercase().replacen("NOLOGIN", "NÓLOGIN", 1);
        let r = live(
            &p,
            &db,
            &["errorlog", "--since", "10m", "--search", &unlike],
        );
        assert_eq!(r.code, 0, "{}", r.stdout);
        assert!(
            section_rows(&r.stdout)
                .iter()
                .any(|row| row[2].starts_with(&format!("Login failed for user '{login}'."))),
            "{unlike}:\n{}",
            r.stdout
        );

        // Archive 1's newest line, and a window from its second.
        let r = live(&p, &db, &["errorlog", "--archive", "1", "--max-rows", "1"]);
        if r.code == 1 && r.stdout.contains("has no archive 1") {
            // Only archive 0: what --since reads is archive 0's, checked above.
            return;
        }
        assert_eq!(r.code, 0, "{}", r.stdout);
        let newest = section_rows(&r.stdout)
            .into_iter()
            .next()
            .map(|row| row.join("\t"))
            .unwrap_or_else(|| panic!("archive 1 is empty:\n{}", r.stdout));
        let since = newest[..19].replace('T', " ");
        // Archive 1's line is the oldest shown, so nothing may cut the output before it.
        let r = live(
            &p,
            &db,
            &[
                "errorlog",
                "--since",
                &since,
                "--max-rows",
                "0",
                "--max-output",
                "0",
            ],
        );
        assert_eq!(r.code, 0, "{}", r.stdout);
        assert!(
            r.stdout.lines().any(|l| l == newest),
            "--since {since} reads back into archive 1 ({newest}):\n{}",
            r.stdout
        );
    }

    // schema-commands.md §6.9: who may read the log. A reader with nothing on the server is
    // refused (exit 1), in words by the server's version; VIEW SERVER STATE, VIEW ANY ERROR LOG
    // (SQL Server 2022 and later) and securityadmin each read it; VIEW SERVER PERFORMANCE STATE
    // alone doesn't (live check 10).
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn errorlog_needs_a_permission_and_says_which() {
        let (p, db) = target();
        let reader = Reader::create(&p, &db);
        let login = reader.login.clone();
        let server = |sql: &str| {
            let sql = sql.replace("{login}", &login);
            let r = reader.probe.server.write(&format!("USE master; {sql}"));
            assert_eq!(r.code, 0, "{sql}\n{}", r.stdout);
        };
        let modern = server_major(&*reader.probe.server) >= 16;
        let refused = |why: &str| {
            let r = reader.run(&["errorlog"]);
            assert_eq!(r.code, 1, "{why}: {}", r.stdout);
            let wanted = if modern {
                "-- error: errorlog needs VIEW ANY ERROR LOG or VIEW SERVER STATE, which this \
                 login lacks; a DBA can grant one\n"
            } else {
                "-- error: errorlog needs VIEW SERVER STATE, which this login lacks; a DBA can \
                 grant it\n"
            };
            assert!(r.stdout.starts_with(wanted), "{why}: {}", r.stdout);
        };
        refused("no permission");
        let mut grants = vec![
            "GRANT VIEW SERVER STATE TO [{login}];",
            "ALTER SERVER ROLE securityadmin ADD MEMBER [{login}];",
        ];
        if modern {
            grants.push("GRANT VIEW ANY ERROR LOG TO [{login}];");
            server("GRANT VIEW SERVER PERFORMANCE STATE TO [{login}];");
            refused("VIEW SERVER PERFORMANCE STATE alone");
            server("REVOKE VIEW SERVER PERFORMANCE STATE FROM [{login}];");
        }
        for grant in grants {
            server(grant);
            let r = reader.run(&["errorlog", "--max-rows", "1"]);
            assert_eq!(r.code, 0, "{grant}: {}", r.stdout);
            assert!(
                r.stdout.starts_with("-- server_log\ntime\tsource\ttext\n"),
                "{grant}: {}",
                r.stdout
            );
            server(
                &grant
                    .replace("GRANT ", "REVOKE ")
                    .replace(" TO [", " FROM [")
                    .replace(" ADD MEMBER [", " DROP MEMBER ["),
            );
            refused(&format!("after undoing {grant}"));
        }
    }

    // PLAN.md Phase 6, the interim step: the error log, registry reads, drives, version and the
    // configuration listing run in the read-only wrapper, from a user database; a value for
    // sp_configure is refused before anything runs. Whether a login may run each one is the
    // server's call, and this measures what SQL Server 2025 requires (the table in DESIGN.md
    // §7): for a login with only read rights, the error-log procedures give the server's own
    // refusal and xp_fixeddrives no rows, while xp_instance_regread, xp_msver and the
    // sp_configure listing run; VIEW SERVER STATE or VIEW ANY ERROR LOG opens the sp_ log
    // procedures, neither opens xp_readerrorlog or xp_fixeddrives, and an EXECUTE grant in
    // master opens xp_readerrorlog. SQL Server 2016 gives the same, without VIEW ANY ERROR LOG.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn the_error_log_and_server_reads_run_read_only_and_the_server_decides_who_may() {
        let (p, db) = target();
        let has = |r: &Run, code: i32, text: &str| {
            assert_eq!(r.code, code, "{text}\n{}{}", r.stdout, r.stderr);
            assert!(r.stdout.contains(text), "no {text:?} in:\n{}", r.stdout);
        };
        let as_owner = |sql: &str| live(&p, &db, &["--max-rows", "2", "-Q", sql]);
        let log = "LogDate:datetime\tProcessInfo:nvarchar(12)\tText:nvarchar(3999)\n";
        let archives = "Archive #:int\tDate:nvarchar(259)\tLog File Size (Byte):int\n";
        let regread = "EXEC master.dbo.xp_instance_regread N'HKEY_LOCAL_MACHINE', \
                       N'Software\\Microsoft\\MSSQLServer\\MSSQLServer', N'LoginMode'";
        let into_temp = "CREATE TABLE #log (d datetime, p nvarchar(50), t nvarchar(max));\n\
                         INSERT INTO #log EXEC xp_readerrorlog 0, 1;\n\
                         SELECT CASE WHEN COUNT_BIG(*) > 0 THEN 'read' END AS n FROM #log";

        has(&as_owner("EXEC xp_readerrorlog 0, 1"), 0, log);
        has(
            &as_owner("EXEC sys.sp_readerrorlog 0, 1, N'SQL Server'"),
            0,
            log,
        );
        has(&as_owner(into_temp), 0, "n:varchar(4)\nread\n");
        has(&as_owner("EXEC sp_enumerrorlogs"), 0, archives);
        has(
            &as_owner(regread),
            0,
            "Value:nvarchar(255)\tData:int\nLoginMode\t",
        );
        has(
            &as_owner("EXEC xp_fixeddrives"),
            0,
            "drive:nvarchar(1)\tMB free:int\n",
        );
        let drives = "CREATE TABLE #d (drive nchar(1), mb int);\n\
                      INSERT INTO #d EXEC xp_fixeddrives;\n\
                      SELECT CASE WHEN COUNT_BIG(*) > 0 THEN 'rows' ELSE 'none' END AS n FROM #d";
        has(&as_owner(drives), 0, "n:varchar(4)\nrows\n");
        has(
            &as_owner("EXEC xp_msver N'ProductVersion'"),
            0,
            "\tProductVersion\t",
        );
        has(
            &as_owner("EXEC sp_configure"),
            0,
            "name:nvarchar(35)\tminimum:int\t",
        );
        let r = as_owner("EXEC sp_configure 'show advanced options', 1; RECONFIGURE");
        has(&r, 5, "; nothing was run. Read sys.configurations");
        // The server takes a procedure number on sp_configure, so the guard reads past it.
        has(
            &as_owner("EXEC sp_configure;1"),
            0,
            "name:nvarchar(35)\tminimum:int\t",
        );
        let r = as_owner("EXEC sp_configure;1 'show advanced options', 1");
        has(&r, 5, "; nothing was run. Read sys.configurations");

        // A login with read rights in the scratch database and nothing on the server.
        let mut reader = Reader::create(&p, &db);
        // The user in master that the EXECUTE grant below needs: its drop is armed before it is
        // made, since dropping the login would leave it behind.
        let login = reader.login.clone();
        reader.probe.cleanup.arm(format!(
            "USE master; IF USER_ID(N'{login}') IS NOT NULL DROP USER [{login}];"
        ));
        let as_reader = |sql: &str| reader.run(&["--max-rows", "2", "-Q", sql]);
        let denied = "-- error 229 (severity 14, state 5, proc xp_readerrorlog, line 1): \
                      The EXECUTE permission was denied on the object 'xp_readerrorlog'";
        let no_rights = "-- error 27219 (severity 16, state 1, proc sp_readerrorlog, line 11): \
                         Caller does not have permissions to execute the stored procedure.";
        let none_to_list = "-- error 27219 (severity 16, state 1, proc sp_enumerrorlogs, line 8): \
                            Caller does not have permissions to execute the stored procedure.";
        has(&as_reader("EXEC xp_readerrorlog 0, 1"), 1, denied);
        has(&as_reader("EXEC sp_readerrorlog 0, 1"), 1, no_rights);
        has(&as_reader("EXEC sp_enumerrorlogs"), 1, none_to_list);
        has(
            &as_reader(regread),
            0,
            "Value:nvarchar(255)\tData:int\nLoginMode\t",
        );
        has(&as_reader("EXEC xp_fixeddrives"), 0, "-- 0 rows\n");
        has(
            &as_reader("EXEC xp_msver N'ProductVersion'"),
            0,
            "\tProductVersion\t",
        );
        has(
            &as_reader("EXEC sp_configure"),
            0,
            "name:nvarchar(35)\tminimum:int\t",
        );

        // Server permissions, each alone. Granted to the reader's login, they go with it.
        let server = |sql: &str| {
            let r = reader.probe.server.write(&format!("USE master; {sql}"));
            assert_eq!(r.code, 0, "{sql}\n{}", r.stdout);
        };
        let sp_procedures_only = |label: &str| {
            has(&as_reader("EXEC sp_readerrorlog 0, 1"), 0, log);
            has(&as_reader("EXEC sp_enumerrorlogs"), 0, archives);
            has(&as_reader("EXEC xp_readerrorlog 0, 1"), 1, denied);
            let r = as_reader("EXEC xp_fixeddrives");
            assert!(
                r.code == 0 && r.stdout.contains("-- 0 rows\n"),
                "{label}\n{}",
                r.stdout
            );
        };
        server(&format!("GRANT VIEW SERVER STATE TO [{login}];"));
        sp_procedures_only("VIEW SERVER STATE");
        server(&format!("REVOKE VIEW SERVER STATE FROM [{login}];"));
        // VIEW ANY ERROR LOG is SQL Server 2022's: before that, the grant doesn't parse.
        let grant = format!("GRANT VIEW ANY ERROR LOG TO [{login}];");
        if server_major(&*reader.probe.server) >= 16 {
            server(&grant);
            sp_procedures_only("VIEW ANY ERROR LOG");
            server(&format!("REVOKE VIEW ANY ERROR LOG FROM [{login}];"));
        } else {
            let r = reader.probe.server.write(&format!("USE master; {grant}"));
            assert_eq!(r.code, 1, "{grant}\n{}", r.stdout);
            assert!(r.stdout.contains("-- error 102 "), "{}", r.stdout);
        }

        // EXECUTE on the procedure, through a user in master (its drop was armed above).
        server(&format!(
            "CREATE USER [{login}] FOR LOGIN [{login}]; \
             GRANT EXECUTE ON sys.xp_readerrorlog TO [{login}];"
        ));
        has(
            &reader.run(&["--max-rows", "2", "-Q", "EXEC xp_readerrorlog 0, 1"]),
            0,
            log,
        );
    }

    // Phase 6 slice 3, read list round 2 (decision 26(a), DESIGN.md §7): each read runs inside
    // the read-only wrapper, as the owner's login (sysadmin), on SQL Server 2025 and 2016 SP3,
    // and the wrapper is still open at the end (a read that rolled it back would stop the run,
    // and the last batch reads @@TRANCOUNT). RESTORE's reads go to a file the server doesn't
    // have: the guard lets them through and the server's error leaves the wrapper open; a real
    // backup was read by command-categories.md §10 item 2 only.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn round_two_reads_run_read_only_inside_the_wrapper() {
        let (p, db) = target();
        let probe = Probe::create(&p, &db);
        let t = &probe.name;
        let dir = OwnScratch::new("round_two_reads");
        let file = dir.0.join("input.sql");
        let reads = format!(
            "EXEC sp_helplogins\nGO\nEXEC sp_helpserver\nGO\nEXEC sp_helplinkedsrvlogin\nGO\n\
             EXEC sp_helpsrvrole\nGO\nEXEC sp_helpsrvrolemember\nGO\nEXEC sp_helpntgroup\nGO\n\
             EXEC sp_dbfixedrolepermission\nGO\nEXEC sp_srvrolepermission\nGO\n\
             EXEC sp_linkedservers\nGO\nEXEC sp_autostats N'{t}'\nGO\n\
             EXEC sp_spaceused N'{t}', 'false'\nGO\n\
             EXEC sp_spaceused @objname = N'{t}', @updateusage = N'FALSE'\nGO\n\
             EXEC sp_change_users_login 'Report'\nGO\n\
             EXEC sp_server_diagnostics @repeat_interval = 0\nGO\n\
             EXEC msdb.dbo.sp_help_job\nGO\nEXEC msdb.dbo.sp_help_jobactivity\nGO\n\
             EXEC msdb.dbo.sp_help_jobhistory\nGO\nEXEC msdb.dbo.sp_help_alert\nGO\n\
             EXEC msdb.dbo.sp_help_operator\nGO\nEXEC msdb.dbo.sysmail_help_queue_sp\nGO\n\
             DBCC SQLPERF(LOGSPACE)\nGO\nDBCC CHECKCONSTRAINTS (N'{t}')\nGO\n\
             CREATE TABLE #t (id int IDENTITY(5, 1) PRIMARY KEY, a int);\n\
             INSERT INTO #t (a) VALUES (1);\n\
             DBCC CHECKIDENT (N'#t', NORESEED);\n\
             CREATE STATISTICS s ON #t (a);\n\
             UPDATE STATISTICS #t;\n\
             ALTER INDEX ALL ON #t REBUILD;\n\
             MERGE INTO #t AS d USING (VALUES (5, 7), (0, 8)) AS s (id, a) ON d.id = s.id\n\
             WHEN MATCHED THEN UPDATE SET a = s.a\n\
             WHEN NOT MATCHED THEN INSERT (a) VALUES (s.a);\n\
             SELECT COUNT(*) AS merged, SUM(a) AS total FROM #t\nGO\n\
             SELECT @@TRANCOUNT AS tc\n"
        );
        fs::write(&file, reads).unwrap();
        let r = live(
            &p,
            &db,
            &[
                "--max-rows",
                "1",
                "--max-results",
                "100",
                "-i",
                file.to_str().unwrap(),
            ],
        );
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        for wanted in [
            "merged:int\ttotal:int\n2\t15\n",
            "tc:int\n1\n",
            "Checking identity information: current identity value '5'",
        ] {
            assert!(r.stdout.contains(wanted), "no {wanted:?} in:\n{}", r.stdout);
        }
        // Among the most results a read gives; with --max-results' default it is cut, exit 0.
        let r = live(&p, &db, &["--max-rows", "1", "-Q", "DBCC MEMORYSTATUS"]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        // With Database Mail XPs off (both test servers) it is error 15281, which leaves the
        // wrapper open; with them on, it reads.
        let status = "EXEC msdb.dbo.sysmail_help_status_sp\nGO\nSELECT @@TRANCOUNT AS tc";
        let r = live(&p, &db, &["--continue-on-error", "-Q", status]);
        let off = r.code == 1
            && r.stdout.matches("-- error ").count() == 1
            && r.stdout.contains("-- error 15281 ");
        assert!(r.code == 0 || off, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.contains("tc:int\n1\n"), "{}", r.stdout);

        let restore = "RESTORE HEADERONLY FROM DISK = N'C:\\sqlh_no_such_dir\\none.bak'\nGO\n\
                       RESTORE FILELISTONLY FROM DISK = N'C:/sqlh_no_such_dir/none.bak' \
                       WITH FILE = 1\nGO\n\
                       RESTORE LABELONLY FROM DISK = N'C:\\sqlh_no_such_dir\\none.bak', \
                       DISK = N'C:\\sqlh_no_such_dir\\two.bak'\nGO\n\
                       SELECT @@TRANCOUNT AS tc\n";
        fs::write(&file, restore).unwrap();
        let r = live(
            &p,
            &db,
            &["--continue-on-error", "-i", file.to_str().unwrap()],
        );
        assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
        assert_eq!(
            r.stdout.matches("-- error 3201 ").count(),
            3,
            "{}",
            r.stdout
        );
        assert!(r.stdout.contains("tc:int\n1\n"), "{}", r.stdout);
    }

    // command-categories.md §10 item 4: sp_server_diagnostics and DBCC SQLPERF without the
    // permission they need are error 297, which ends the batch and rolls the wrapper back, so
    // the run stops before its next batch, --continue-on-error or not (DESIGN.md §7, layer 2).
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn a_read_refused_with_error_297_loses_the_wrapper_and_stops_the_run() {
        let (p, db) = target();
        let reader = Reader::create(&p, &db);
        for read in [
            "EXEC sp_server_diagnostics",
            "DBCC SQLPERF(LOGSPACE) WITH NO_INFOMSGS",
        ] {
            let sql = format!("{read}\nGO\nSELECT 2 AS later");
            let r = reader.run(&["--continue-on-error", "-Q", &sql]);
            assert_eq!(r.code, 1, "{read}: {}{}", r.stdout, r.stderr);
            assert!(r.stdout.contains("-- error 297 "), "{read}: {}", r.stdout);
            assert!(
                r.stdout.contains(
                    "read-only guard: an error rolled back the wrapper transaction; stopping so \
                     nothing runs outside it"
                ),
                "{read}: {}",
                r.stdout
            );
            assert!(!r.stdout.contains("later:int"), "{read}: {}", r.stdout);
            // In its own batch (R87): uncaught, the 297 ends the batch, so nothing after it runs.
            let uncaught = format!("{read}\nSELECT 'same batch' AS marker");
            let r = reader.run(&["--continue-on-error", "-Q", &uncaught]);
            assert_eq!(r.code, 1, "{read}: {}{}", r.stdout, r.stderr);
            assert!(r.stdout.contains("-- error 297 "), "{read}: {}", r.stdout);
            assert!(!r.stdout.contains("marker:"), "{read}: {}", r.stdout);
            // Caught, the handler and what follows run inside the wrapper, which the error left
            // open but uncommittable (XACT_STATE() -1, so a write fails), and the batch's end
            // rolls it back (3998): nothing runs outside it.
            let caught = format!(
                "BEGIN TRY\n{read}\nEND TRY\nBEGIN CATCH\nSELECT ERROR_NUMBER() AS e, \
                 @@TRANCOUNT AS tc, XACT_STATE() AS xs\nEND CATCH\n\
                 SELECT @@TRANCOUNT AS tc_after"
            );
            let r = reader.run(&["--continue-on-error", "-Q", &caught]);
            assert_eq!(r.code, 1, "{read}: {}{}", r.stdout, r.stderr);
            for wanted in [
                "e:int\ttc:int\txs:smallint\n297\t1\t-1\n",
                "tc_after:int\n1\n",
                "-- error 3998 ",
            ] {
                assert!(
                    r.stdout.contains(wanted),
                    "{read}: no {wanted:?} in {}",
                    r.stdout
                );
            }
        }
    }

    // Decision 26(e): in the CLI, EXECUTE AS USER reads as that user until REVERT.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn execute_as_a_user_reads_as_that_user_in_the_cli() {
        let (p, db) = target();
        let reader = Reader::create(&p, &db);
        let login = &reader.login;
        let sql = format!(
            "EXECUTE AS USER = N'{login}';\n\
             SELECT CAST(USER_NAME() AS varchar(128)) AS u,\n\
             HAS_PERMS_BY_NAME(DB_NAME(), 'DATABASE', 'CREATE TABLE') AS can_create;\n\
             REVERT;\n\
             SELECT CAST(USER_NAME() AS varchar(128)) AS back"
        );
        let r = live(&p, &db, &["-Q", &sql]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        let wanted = format!("u:varchar(128)\tcan_create:int\n{login}\t0\n");
        assert!(r.stdout.contains(&wanted), "{}", r.stdout);
        assert!(
            r.stdout.contains("back:varchar(128)\ndbo\n"),
            "{}",
            r.stdout
        );
    }

    // docs/mcp-mode.md §5, through sqlh mcp and the test server: calls on one profile share a
    // connection (--pool 1, so they queue and run in order), and nothing one call sets reaches
    // the next. The isolation level is the case the reset doesn't cover (the self-review's
    // P1): a call that sets READ UNCOMMITTED is followed, on the same session, by READ COMMITTED.
    // A call's database lasts for that call only; info carries its connection note.
    #[test]
    #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
    fn mcp_calls_share_a_connection_and_nothing_else() {
        let (p, db) = target();
        const META: &str = r#""_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}"#;
        let state = "SELECT @@SPID AS spid, transaction_isolation_level AS level, DB_NAME() AS db \
                     FROM sys.dm_exec_sessions WHERE session_id = @@SPID";
        let call = |id: u32, tool: &str, arguments: serde_json::Value| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{{META},"name":"{tool}","arguments":{arguments}}}}}"#
            )
        };
        let lines = [
            call(
                1,
                "query",
                serde_json::json!({"sql": state, "format": "json"}),
            ),
            call(
                2,
                "query",
                serde_json::json!({
                    "sql": format!("SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED; {state}"),
                    "database": db,
                    "format": "json",
                }),
            ),
            call(
                3,
                "query",
                serde_json::json!({"sql": state, "format": "json"}),
            ),
            call(4, "info", serde_json::json!({})),
        ];
        let mut input = lines.join("\n");
        input.push('\n');
        let mut command = Command::new(exe());
        command.args(["mcp", "--profile", &p, "--pool", "1"]);
        let r = run_with_stdin(&mut command, input.as_bytes());
        assert_eq!(r.code, 0, "{}", r.stderr);
        let messages: Vec<serde_json::Value> = r
            .stdout
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let text = |id: i64| {
            let message = messages
                .iter()
                .find(|m| m["id"] == id)
                .unwrap_or_else(|| panic!("no response {id}: {messages:?}"));
            assert_eq!(message["result"]["isError"], false, "{message}");
            message["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let row = |id: i64| {
            let document: serde_json::Value = serde_json::from_str(text(id).trim_end()).unwrap();
            document["batches"][0]["events"]
                .as_array()
                .and_then(|events| events.iter().find(|e| e["type"] == "result"))
                .unwrap_or_else(|| panic!("no result in {document}"))["rows"][0]
                .clone()
        };
        let (before, first, second) = (row(1), row(2), row(3));
        assert!(
            before[0] == first[0] && first[0] == second[0],
            "one session: {before} {first} {second}"
        );
        assert_eq!(before[1], 2, "a fresh login reads committed: {before}");
        assert_eq!(first[1], 1, "the call's own READ UNCOMMITTED: {first}");
        assert_eq!(
            second[1], 2,
            "READ COMMITTED again on the reused session: {second}"
        );
        assert_eq!(first[2], db.as_str(), "the call's database: {first}");
        assert_eq!(
            second[2], before[2],
            "the next call is back in the profile's database: {second}"
        );
        let info = text(4);
        assert!(
            info.contains(&format!("-- note: profile {p}; connected in 0 ms")),
            "{info}"
        );
    }

    /// plan-history.md 5.4: sqlh mcp's tools against the test server, through the real binary and
    /// the test profile (docs/mcp-mode.md §9, Still to do). A test that compares calls runs them on
    /// one connection (`--pool 1`) and asserts that they shared it: one `@@SPID` throughout,
    /// and no connect after the first call. A leak test across two connections proves nothing.
    mod mcp_tools {
        use super::*;
        use serde_json::{Value, json};

        /// The 2026-07-28 `_meta` every request carries.
        const META: &str = r#""_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}"#;

        /// A read that waits, for a call to time out or be cancelled in: it stands in for
        /// `WAITFOR`, which the read-only guard refuses in every MCP call (DESIGN.md §7: blocked
        /// anywhere). It reads a table of the test's own in the scratch database on which
        /// another session holds a write (the CLI's `--allow-write`, `hold_a_write`), so it
        /// waits for a lock, which costs the server no CPU: a CPU-bound read would take one of
        /// its schedulers from the live tests running meanwhile, some against a deadline. It
        /// asks for READ COMMITTED's locks whatever the session's level or the database's row
        /// versioning. Dropping this ends the write (the holder is killed, and the server rolls
        /// its transaction back) and then drops the table.
        struct Blocked {
            read: String,
            hold: Reaped,
            _probe: Probe,
        }

        impl Blocked {
            fn on(profile: &str, database: &str) -> Blocked {
                let probe = Probe::create(profile, database);
                let hold = hold_a_write(profile, database, &probe.name);
                let read = format!(
                    "SELECT COUNT(*) AS n FROM [{database}].{} WITH (READCOMMITTEDLOCK)",
                    probe.name
                );
                Blocked {
                    read,
                    hold,
                    _probe: probe,
                }
            }

            /// The test's own table, which only its own sessions' batches name.
            fn table(&self) -> &str {
                &self._probe.name
            }

            /// Fails the test, saying why, if the held write has ended: `hold_a_write` holds it
            /// for a minute, and what a test then sees is no longer its chain. Called after a
            /// look at the server and before its assertions, so a holder still running here was
            /// running during the look.
            fn still_held(&mut self, before: &str) {
                if let Some(status) = self.hold.child().try_wait().expect("the holder's status") {
                    panic!(
                        "the held write ended ({status}) before {before}: the test outran \
                         hold_a_write's minute"
                    );
                }
            }
        }

        /// `sqlh mcp` driven as a harness drives it: a request at a time, each answer read as
        /// it comes, so a test can act between them (cancel a call the server is running, look
        /// at the server meanwhile). Killed when dropped, if a failed test left it running.
        struct Mcp {
            child: Option<std::process::Child>,
            stdin: Option<std::process::ChildStdin>,
            lines: std::sync::mpsc::Receiver<String>,
            /// Every message read so far, in the order it came.
            seen: Vec<Value>,
            stderr: std::sync::Arc<std::sync::Mutex<String>>,
            stderr_reader: Option<std::thread::JoinHandle<()>>,
        }

        impl Mcp {
            /// `sqlh mcp --profile PROFILE --pool 1 --verbose -t 30` with the machine's real
            /// profiles: one connection, so the calls queue on one session, and a server limit
            /// of 30 s for the timeout advice to name.
            fn on(profile: &str) -> Mcp {
                let mut command = Command::new(exe());
                command.args(["mcp", "--profile", profile]).args(MCP_FLAGS);
                Mcp::start(&mut command)
            }

            fn start(command: &mut Command) -> Mcp {
                let mut child = command
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .expect("sqlh mcp starts");
                let stdin = child.stdin.take();
                let stdout = child.stdout.take().expect("a piped stdout");
                let (sender, lines) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    use std::io::BufRead as _;
                    for line in std::io::BufReader::new(stdout)
                        .lines()
                        .map_while(Result::ok)
                    {
                        if sender.send(line).is_err() {
                            break;
                        }
                    }
                });
                let mut pipe = child.stderr.take().expect("a piped stderr");
                let stderr = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
                let shared = std::sync::Arc::clone(&stderr);
                let stderr_reader = std::thread::spawn(move || {
                    let mut buffer = [0u8; 4096];
                    while let Ok(n) = pipe.read(&mut buffer) {
                        if n == 0 {
                            break;
                        }
                        if let Ok(mut text) = shared.lock() {
                            text.push_str(&String::from_utf8_lossy(&buffer[..n]));
                        }
                    }
                });
                Mcp {
                    child: Some(child),
                    stdin,
                    lines,
                    seen: Vec::new(),
                    stderr,
                    stderr_reader: Some(stderr_reader),
                }
            }

            fn send(&mut self, line: &str) {
                let stdin = self.stdin.as_mut().expect("stdin is open");
                writeln!(stdin, "{line}").expect("sqlh mcp reads its stdin");
                stdin.flush().expect("sqlh mcp reads its stdin");
            }

            /// Sends request `id`, a `tools/call` of `tool` with `arguments`.
            fn request(&mut self, id: u64, tool: &str, arguments: &Value) {
                self.send(&format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{{META},"name":"{tool}","arguments":{arguments}}}}}"#
                ));
            }

            /// Sends the client's cancel of request `id`.
            fn cancel(&mut self, id: u64) {
                self.send(&format!(
                    r#"{{"jsonrpc":"2.0","method":"notifications/cancelled","params":{{"requestId":{id}}}}}"#
                ));
            }

            /// Reads one message into `seen`, waiting at most until `deadline`; whether one came.
            fn read_until(&mut self, deadline: Instant) -> bool {
                let left = deadline.saturating_duration_since(Instant::now());
                match self.lines.recv_timeout(left) {
                    Ok(line) => {
                        let message = serde_json::from_str(&line)
                            .unwrap_or_else(|e| panic!("not a JSON message ({e}): {line:?}"));
                        self.seen.push(message);
                        true
                    }
                    Err(_) => false,
                }
            }

            /// The message answering request `id`, waiting for it at most a minute.
            fn answer(&mut self, id: u64) -> Value {
                let deadline = Instant::now() + Duration::from_secs(60);
                loop {
                    if let Some(found) = self.seen.iter().find(|m| m["id"] == id) {
                        return found.clone();
                    }
                    if !self.read_until(deadline) {
                        panic!("no answer to request {id}; stderr:\n{}", self.stderr());
                    }
                }
            }

            /// Calls `tool` and returns the call's result (the answer must not be a JSON-RPC
            /// error).
            fn call(&mut self, id: u64, tool: &str, arguments: Value) -> Value {
                self.request(id, tool, &arguments);
                let answer = self.answer(id);
                assert!(answer.get("result").is_some(), "{answer}");
                answer["result"].clone()
            }

            /// The answer to a `tools/list`, as request `id`.
            fn list(&mut self, id: u64) -> Value {
                self.send(&format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/list","params":{{{META}}}}}"#
                ));
                self.answer(id)
            }

            fn stderr(&self) -> String {
                self.stderr
                    .lock()
                    .map(|text| text.clone())
                    .unwrap_or_default()
            }

            /// stderr once it holds `wanted`, waiting at most `limit`.
            fn stderr_with(&self, wanted: &str, limit: Duration) -> String {
                let started = Instant::now();
                loop {
                    let text = self.stderr();
                    if text.contains(wanted) || started.elapsed() > limit {
                        return text;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }

            /// Closes stdin and waits for the server to end, at most 30 s: its exit code, every
            /// message it wrote, and its stderr.
            fn finish(mut self) -> (i32, Vec<Value>, String) {
                drop(self.stdin.take());
                let mut child = self.child.take().expect("the server is running");
                let started = Instant::now();
                let status = loop {
                    if let Some(status) = child.try_wait().expect("the server's status") {
                        break status;
                    }
                    if started.elapsed() > Duration::from_secs(30) {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!(
                            "sqlh mcp didn't end within 30 s of its stdin closing; stderr:\n{}",
                            self.stderr()
                        );
                    }
                    std::thread::sleep(Duration::from_millis(20));
                };
                // The reader threads end at the end of their pipes.
                while self.read_until(Instant::now() + Duration::from_secs(5)) {}
                if let Some(reader) = self.stderr_reader.take() {
                    let _ = reader.join();
                }
                let code = status.code().expect("an exit code");
                (code, std::mem::take(&mut self.seen), self.stderr())
            }
        }

        impl Drop for Mcp {
            fn drop(&mut self) {
                if let Some(mut child) = self.child.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        /// The flags after `--profile` of every server here.
        const MCP_FLAGS: [&str; 5] = ["--pool", "1", "--verbose", "-t", "30"];

        /// A tool result's text, and whether the result is an error (`isError`).
        fn tool_text(result: &Value) -> (bool, String) {
            let text = result["content"][0]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("no text in {result}"));
            (result["isError"] == true, text.to_owned())
        }

        /// A text result's body and its status line, the last.
        fn split_status(text: &str) -> (&str, &str) {
            let end = text.strip_suffix('\n').unwrap_or(text);
            text.split_at(end.rfind('\n').map_or(0, |at| at + 1))
        }

        /// The document of a `format: "json"` result that isn't an error.
        fn ok_document(result: &Value) -> Value {
            let (error, text) = tool_text(result);
            assert!(!error, "{text}");
            serde_json::from_str(text.trim_end())
                .unwrap_or_else(|e| panic!("not a JSON document ({e}): {text}"))
        }

        /// A JSON document's events of `kind`, in order across its batches.
        fn events<'a>(document: &'a Value, kind: &str) -> Vec<&'a Value> {
            document["batches"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|batch| batch["events"].as_array().into_iter().flatten())
                .filter(|event| event["type"] == kind)
                .collect()
        }

        type Row = serde_json::Map<String, Value>;

        /// A JSON document's result sets, in order: each one's rows, as maps from column name
        /// to value.
        fn result_sets(document: &Value) -> Vec<Vec<Row>> {
            events(document, "result")
                .into_iter()
                .map(|result| {
                    let names: Vec<String> = result["columns"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|column| column["name"].as_str().unwrap_or("").to_owned())
                        .collect();
                    result["rows"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|row| {
                            names
                                .iter()
                                .cloned()
                                .zip(row.as_array().into_iter().flatten().cloned())
                                .collect()
                        })
                        .collect()
                })
                .collect()
        }

        /// The first row of a JSON document's first result set.
        fn first_row(document: &Value) -> Row {
            result_sets(document)
                .first()
                .and_then(|rows| rows.first())
                .cloned()
                .unwrap_or_else(|| panic!("no row in {document}"))
        }

        /// What the server shows of session `spid`, read through the CLI on a session of its
        /// own: the first row of `columns`, a select list over `sys.dm_exec_sessions AS s`.
        fn on_server(profile: &str, database: &str, spid: i64, columns: &str) -> Row {
            let sql = format!(
                "SELECT {columns} FROM sys.dm_exec_sessions AS s WHERE s.session_id = {spid}"
            );
            let r = live(profile, database, &["--format", "json", "-Q", &sql]);
            assert_eq!(r.code, 0, "{}", r.stdout);
            first_row(&serde_json::from_str(r.stdout.trim_end()).expect("a JSON document"))
        }

        /// Waits until session `spid` waits for a lock, as the server sees it (at most 20 s):
        /// the call is past its own short statements and in `Blocked`'s read. Each look is a
        /// login, which costs this server about 150 ms of CPU (docs/notes/connect-latency.md),
        /// so it looks first after the read has had time to start.
        fn wait_until_blocked(profile: &str, database: &str, spid: i64) {
            let columns = "(SELECT COUNT(*) FROM sys.dm_exec_requests AS r \
                 WHERE r.session_id = s.session_id AND r.wait_type LIKE N'LCK[_]M[_]%') AS waiting";
            let give_up = Instant::now() + Duration::from_secs(20);
            loop {
                std::thread::sleep(Duration::from_millis(300));
                if on_server(profile, database, spid, columns)["waiting"] == 1 {
                    return;
                }
                assert!(
                    Instant::now() < give_up,
                    "session {spid} never waited for the held write"
                );
            }
        }

        // schema-commands.md §6.9 through sqlh mcp: the errorlog tool's sections in text and
        // JSON, its rows the newest within max_rows, and a bad since a tool error that names the
        // argument without `--`.
        #[test]
        #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
        fn the_errorlog_tool_reads_the_log() {
            let (p, _db) = target();
            let mut mcp = Mcp::on(&p);
            let (error, text) = tool_text(&mcp.call(1, "errorlog", json!({"max_rows": 2})));
            assert!(!error, "{text}");
            assert!(
                text.starts_with("-- server_log\ntime\tsource\ttext\n"),
                "{text}"
            );
            let (body, status) = split_status(&text);
            assert!(status.starts_with("-- ok: 1 batch, "), "{text}");
            assert!(
                body.lines()
                    .any(|l| l.starts_with("-- 2 of ") && l.contains(" rows shown (max_rows 2")),
                "{text}"
            );
            let document =
                ok_document(&mcp.call(2, "errorlog", json!({"max_rows": 1, "format": "json"})));
            let results = events(&document, "result");
            assert_eq!(results.len(), 1, "{document}");
            assert_eq!(results[0]["label"], "server_log", "{document}");
            let names: Vec<&str> = results[0]["columns"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["name"].as_str())
                .collect();
            assert_eq!(names, ["time", "source", "text"], "{document}");
            // The Agent log, or on a server that lists none (AppVeyor's, which never starts the
            // Agent) the command's own error, never exit 10.
            let (error, text) =
                tool_text(&mcp.call(4, "errorlog", json!({"agent": true, "max_rows": 1})));
            if error {
                assert!(
                    text.starts_with(
                        "-- error: this server lists no SQL Server Agent log archives\n\
                         -- failed (exit 1): "
                    ),
                    "{text}"
                );
            } else {
                assert!(
                    text.starts_with("-- agent_log\ntime\tlevel\ttext\n")
                        || text.starts_with("-- no rows: agent_log (archive 0, "),
                    "{text}"
                );
            }
            let (error, text) = tool_text(&mcp.call(3, "errorlog", json!({"since": "soon"})));
            assert!(error, "{text}");
            assert!(
                text.starts_with(
                    "-- error: since soon: expected 30m, 12h, 7d or a server-local time like \
                     2026-11-20 08:00 (no offset)\n-- failed (exit 3): usage error, "
                ),
                "{text}"
            );
            assert_eq!(mcp.finish().0, 0);
        }

        /// `activity`'s sessions, as a run in `--format json` gives them (none on any failure).
        fn activity_rows(r: &Run) -> Vec<Row> {
            if r.code != 0 {
                return Vec::new();
            }
            let document: Value = serde_json::from_str(r.stdout.trim_end())
                .unwrap_or_else(|e| panic!("not a JSON document ({e}): {}", r.stdout));
            assert_eq!(events(&document, "result")[0]["label"], "sessions");
            result_sets(&document)
                .into_iter()
                .next()
                .unwrap_or_default()
        }

        /// The test's own chain in `rows`, if both its sessions are there: the read waiting on
        /// `table` and the session it waits on. Other live tests' chains show too, so only
        /// these two are looked at.
        fn own_chain(rows: &[Row], table: &str) -> Option<(Row, Row)> {
            let names = |row: &Row, column: &str| {
                row[column]
                    .as_str()
                    .is_some_and(|text| text.contains(table))
            };
            let blocked = rows
                .iter()
                .find(|row| names(row, "statement") && !row["blocked_by"].is_null())?;
            let head = rows
                .iter()
                .find(|row| row["session"] == blocked["blocked_by"])?;
            Some((head.clone(), blocked.clone()))
        }

        // schema-commands.md §6.8 and decision 86, on a chain of the test's own: a write held
        // open (`Blocked`'s holder) and a read waiting on it. The owner sees the head with
        // depth 0, what it blocks counted and its batch in input_buffer, and the read with
        // blocked_by the head, a lock wait on the heap's row, depth 1 and its statement. A
        // reader with no server permission is refused in its version's words; VIEW SERVER STATE
        // and, on SQL Server 2022 and later, VIEW SERVER PERFORMANCE STATE alone each see it.
        #[test]
        #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
        fn activity_shows_the_tests_own_chain_to_who_may_see_it() {
            let (p, db) = target();
            let mut blocked = Blocked::on(&p, &db);
            let table = blocked.table().to_owned();
            // Laid out over lines, so its statement shows decision 92's collapse: one line,
            // single spaces, nothing at either end.
            let laid_out = format!(
                "{}\r\n\t",
                blocked.read.replacen(" FROM ", "\r\n\t   FROM  ", 1)
            );
            let _waiter = Reaped(Some(spawn_live(
                &p,
                &db,
                &["--lock-timeout", "0", "-t", "90", "-Q", &laid_out],
            )));
            let args = [
                "activity",
                "--format",
                "json",
                "--max-rows",
                "0",
                "--max-cell",
                "0",
            ];
            // Each look is a login, so the first comes after the read has had time to start.
            let give_up = Instant::now() + Duration::from_secs(20);
            let (head, waiting) = loop {
                std::thread::sleep(Duration::from_millis(300));
                let r = live(&p, &db, &args);
                assert_eq!(r.code, 0, "{}", r.stdout);
                if let Some(chain) = own_chain(&activity_rows(&r), &table) {
                    break chain;
                }
                blocked.still_held("the test's chain showed");
                assert!(
                    Instant::now() < give_up,
                    "the test's chain never showed:\n{}",
                    r.stdout
                );
            };
            assert_eq!(head["depth"], 0, "{head:?}");
            assert!(head["blocking"].as_i64() >= Some(1), "{head:?}");
            assert!(head["blocked_by"].is_null(), "{head:?}");
            assert_eq!(head["program"], "sqlh (writes)", "{head:?}");
            assert!(
                head["input_buffer"]
                    .as_str()
                    .is_some_and(|batch| batch.contains(&format!("INSERT {table} VALUES (1)"))),
                "{head:?}"
            );
            assert_eq!(waiting["depth"], 1, "{waiting:?}");
            assert!(waiting["blocking"].is_null(), "{waiting:?}");
            assert_eq!(waiting["status"], "suspended", "{waiting:?}");
            assert_eq!(waiting["command"], "SELECT", "{waiting:?}");
            assert_eq!(waiting["statement"], blocked.read.as_str(), "{waiting:?}");
            assert!(
                waiting["wait"]
                    .as_str()
                    .is_some_and(|w| w.starts_with("LCK_M_")),
                "{waiting:?}"
            );
            assert!(
                waiting["wait_resource"]
                    .as_str()
                    .is_some_and(|w| w.starts_with("RID: ")),
                "the compact form: {waiting:?}"
            );
            // A read-only sqlh run holds its rolled-back wrapper.
            assert_eq!(waiting["open_tran"], 1, "{waiting:?}");
            assert_eq!(waiting["program"], "sqlh", "{waiting:?}");
            assert!(waiting["input_buffer"].is_null(), "{waiting:?}");
            for column in ["wait_ms", "elapsed_ms", "tran_ms"] {
                assert!(waiting[column].as_i64() >= Some(0), "{column}: {waiting:?}");
            }

            let reader = Reader::create(&p, &db);
            let login = reader.login.clone();
            let server = |sql: &str| {
                let sql = sql.replace("{login}", &login);
                let r = reader.probe.server.write(&format!("USE master; {sql}"));
                assert_eq!(r.code, 0, "{sql}\n{}", r.stdout);
            };
            let modern = server_major(&*reader.probe.server) >= 16;
            let refused = |why: &str| {
                let r = reader.run(&["activity"]);
                assert_eq!(r.code, 1, "{why}: {}", r.stdout);
                let lacks = if modern {
                    "VIEW SERVER PERFORMANCE STATE"
                } else {
                    "VIEW SERVER STATE"
                };
                assert!(
                    r.stdout.starts_with(&format!(
                        "-- error: activity needs {lacks}, which this login lacks: without it \
                         SQL Server shows a login only its own session. A DBA can grant it\n"
                    )),
                    "{why}: {}",
                    r.stdout
                );
            };
            refused("no permission");
            let mut grants = vec!["VIEW SERVER STATE"];
            if modern {
                grants.push("VIEW SERVER PERFORMANCE STATE");
            }
            for grant in grants {
                server(&format!("GRANT {grant} TO [{{login}}];"));
                let r = reader.run(&args);
                blocked.still_held(&format!("the read with {grant}"));
                assert_eq!(r.code, 0, "{grant}: {}", r.stdout);
                let (seen_head, seen_waiting) = own_chain(&activity_rows(&r), &table)
                    .unwrap_or_else(|| panic!("{grant} sees the chain:\n{}", r.stdout));
                assert_eq!(seen_head["session"], head["session"], "{grant}");
                assert_eq!(seen_waiting["session"], waiting["session"], "{grant}");
                // The input buffer, the statement and the waiting task come from functions and
                // DMVs with permission checks of their own (dm_exec_input_buffer,
                // dm_exec_sql_text, dm_os_waiting_tasks): the grant alone shows them as the
                // owner sees them. `own_chain` found the read by its statement, which names
                // the table.
                assert_eq!(
                    seen_head["input_buffer"], head["input_buffer"],
                    "{grant}: {seen_head:?}"
                );
                assert!(
                    seen_waiting["wait"]
                        .as_str()
                        .is_some_and(|w| w.starts_with("LCK_M_")),
                    "{grant}: {seen_waiting:?}"
                );
                assert!(
                    seen_waiting["wait_resource"]
                        .as_str()
                        .is_some_and(|w| w.starts_with("RID: ")),
                    "{grant}: {seen_waiting:?}"
                );
                server(&format!("REVOKE {grant} FROM [{{login}}];"));
                refused(&format!("after revoking {grant}"));
            }
        }

        // schema-commands.md §6.8's step, the SQL `activity` runs (the unit test
        // `the_docs_show_activitys_sql_as_built` holds the doc to it), on a `#s` of made-up
        // sessions, since no server keeps a blocking cycle for long (the deadlock monitor ends
        // one within about 5 s): a chain's depths from its head; a cycle's two sessions, one
        // waiting on the cycle and one waiting on that, all with no depth rather than the hop
        // bound's 100; a chain of 101 sessions, 99 deep one from the end and no depth at 100
        // hops. Only temp tables are written.
        #[test]
        #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
        fn activitys_depth_is_null_in_a_cycle_and_behind_one() {
            let (p, db) = target();
            let doc = fs::read_to_string(root().join("docs").join("schema-commands.md"))
                .expect("docs/schema-commands.md");
            let step = doc
                .split_once("\n### 6.8 `activity`")
                .and_then(|(_, rest)| rest.split_once("\n### 6.9 "))
                .and_then(|(section, _)| section.split("```sql\n").nth(2))
                .and_then(|block| block.split_once("\n```"))
                .map(|(sql, _)| sql)
                .expect("§6.8's step");
            let mut sessions: Vec<(i64, Option<i64>)> = vec![
                (30001, None),
                (30002, Some(30001)),
                (30003, Some(30002)),
                (30011, Some(30012)),
                (30012, Some(30011)),
                (30013, Some(30011)),
                (30014, Some(30013)),
                (30101, None),
            ];
            sessions.extend((30102..=30201).map(|s| (s, Some(s - 1))));
            let values: Vec<String> = sessions
                .iter()
                .map(|(s, b)| format!("({s}, {})", b.map_or("NULL".into(), |b| b.to_string())))
                .collect();
            // `#s` as the lookup makes it, every session busy so the row rule shows it.
            let sql = format!(
                "SELECT CAST(v.s AS smallint) AS session_id, v.b AS blocked_by, \
                 N'suspended' AS status, N'SELECT' AS command, N'LCK_M_S' AS wait, \
                 CAST(1 AS bigint) AS wait_ms, N'RID: 1:1:1:0' AS wait_resource, 0 AS cpu_ms, \
                 CAST(0 AS bigint) AS reads, 1 AS elapsed_ms, CAST(NULL AS bigint) AS idle_ms, \
                 1 AS open_tran, CAST(1 AS bigint) AS tran_ms, N'made up' AS login, N'h' AS host, \
                 N'p' AS program, N'db' AS [database], CAST(NULL AS varbinary(64)) AS sql_handle, \
                 0 AS stmt_start, -1 AS stmt_end, 1 AS busy, CAST(1 AS bit) AS is_user \
                 INTO #s FROM (VALUES {}) AS v (s, b);\nGO\n{step}\n",
                values.join(", ")
            );
            let dir = OwnScratch::new("activity_depth");
            let input = dir.0.join("depth.sql");
            fs::write(&input, sql).expect("the script");
            let input = input.to_str().expect("a UTF-8 path");
            let r = live(
                &p,
                &db,
                &["--format", "json", "--max-rows", "0", "-i", input],
            );
            assert_eq!(r.code, 0, "{}", r.stdout);
            let document: Value = serde_json::from_str(r.stdout.trim_end())
                .unwrap_or_else(|e| panic!("not a JSON document ({e}): {}", r.stdout));
            let rows = result_sets(&document)
                .into_iter()
                .next()
                .unwrap_or_default();
            assert_eq!(rows.len(), sessions.len(), "{document}");
            let of = |session: i64, column: &str| {
                rows.iter()
                    .find(|row| row["session"] == session)
                    .unwrap_or_else(|| panic!("session {session} isn't shown: {document}"))[column]
                    .clone()
            };
            for (session, depth) in [
                (30001, json!(0)),
                (30002, json!(1)),
                (30003, json!(2)),
                (30011, Value::Null),
                (30012, Value::Null),
                (30013, Value::Null),
                (30014, Value::Null),
                (30101, json!(0)),
                (30200, json!(99)),
                (30201, Value::Null),
            ] {
                assert_eq!(of(session, "depth"), depth, "session {session}'s depth");
            }
            for (session, blocking) in [(30001, 2), (30011, 3), (30012, 3), (30101, 100)] {
                assert_eq!(of(session, "blocking"), blocking, "session {session}");
            }
        }

        // Decision 83 through sqlh mcp, on two pooled connections: a call stuck behind the
        // test's held write shows in another call's activity as `sqlh mcp`, blocked, with its
        // wrapper's open transaction; an idle pooled connection, rolled back by `put_back`,
        // has neither a request nor a transaction, so it doesn't show. The call runs on a
        // connection of the pool like any other (decision 88), and its own session is left
        // out. That the idle one was there to be left out is seen from another session.
        #[test]
        #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
        fn the_activity_tool_shows_a_busy_sqlh_mcp_session_and_not_an_idle_one() {
            let (p, db) = target();
            let mut blocked = Blocked::on(&p, &db);
            let mut command = Command::new(exe());
            command.args([
                "mcp",
                "--profile",
                &p,
                "--pool",
                "2",
                "--verbose",
                "-t",
                "30",
            ]);
            let mut mcp = Mcp::start(&mut command);
            let spid = json!({"sql": "SELECT @@SPID AS spid", "format": "json"});
            let spid_of = |result: &Value| {
                first_row(&ok_document(result))["spid"]
                    .as_i64()
                    .expect("an SPID")
            };
            let busy = spid_of(&mcp.call(1, "query", spid.clone()));
            // Longer than the looks below may take (`wait_until_blocked`'s 20 s at most, then
            // a connect), within the server's -t 30; it is cancelled once it has been seen.
            const BUSY_FOR: u64 = 28;
            let sent = Instant::now();
            mcp.request(
                2,
                "query",
                &json!({"sql": blocked.read, "timeout": BUSY_FOR}),
            );
            wait_until_blocked(&p, &db, busy);
            let idle = spid_of(&mcp.call(3, "query", spid));
            assert_ne!(idle, busy, "a second connection");

            // On the idle connection: the busy one shows, this call's own doesn't.
            let document =
                ok_document(&mcp.call(4, "activity", json!({"format": "json", "max_rows": 0})));
            let looked = sent.elapsed();
            assert!(
                looked < Duration::from_secs(BUSY_FOR),
                "the looks took {looked:?}, past the blocked call's {BUSY_FOR} s timeout, so it \
                 may have ended before activity read the server"
            );
            blocked.still_held("activity read the server");
            let rows = result_sets(&document)
                .into_iter()
                .next()
                .unwrap_or_default();
            let shown = rows
                .iter()
                .find(|row| row["session"] == busy)
                .unwrap_or_else(|| panic!("session {busy} isn't shown: {document}"));
            assert_eq!(shown["program"], "sqlh mcp", "{shown:?}");
            assert!(!shown["blocked_by"].is_null(), "{shown:?}");
            assert_eq!(shown["open_tran"], 1, "{shown:?}");
            assert!(
                shown["statement"]
                    .as_str()
                    .is_some_and(|s| s.contains(blocked.table())),
                "{shown:?}"
            );
            assert!(
                rows.iter().all(|row| row["session"] != idle),
                "the call's own session: {document}"
            );

            // The cancelled call's connection is put back, its wrapper rolled back, before its
            // end is logged.
            mcp.cancel(2);
            let stderr = mcp.stderr_with("exit 6 (cancelled)", Duration::from_secs(10));
            assert!(stderr.contains("exit 6 (cancelled)"), "{stderr}");
            // Each pooled session as another session sees it: there, idle and with no
            // transaction, before and after the next call. The reset on reuse gives the
            // session that call takes a new login_time (seen on both servers), so the other,
            // whose login_time doesn't change, sat idle in the pool while the call read the
            // server.
            let pooled = |spid: i64| {
                let sql = format!(
                    "SELECT s.program_name, CONVERT(nvarchar(30), s.login_time, 126) AS \
                     login_time, s.open_transaction_count AS open_tran, (SELECT COUNT(*) FROM \
                     sys.dm_exec_requests AS r WHERE r.session_id = s.session_id) AS requests \
                     FROM sys.dm_exec_sessions AS s WHERE s.session_id = {spid}"
                );
                let r = live(&p, &db, &["--format", "json", "-Q", &sql]);
                assert_eq!(r.code, 0, "{}", r.stdout);
                let document: Value = serde_json::from_str(r.stdout.trim_end())
                    .unwrap_or_else(|e| panic!("not a JSON document ({e}): {}", r.stdout));
                let row = result_sets(&document)
                    .into_iter()
                    .next()
                    .and_then(|rows| rows.into_iter().next())
                    .unwrap_or_else(|| panic!("session {spid} is gone: the pool didn't keep it"));
                assert_eq!(row["program_name"], "sqlh mcp", "{spid}: {row:?}");
                assert_eq!(row["open_tran"], 0, "{spid}: {row:?}");
                assert_eq!(row["requests"], 0, "{spid}: {row:?}");
                row
            };
            let before = [pooled(busy), pooled(idle)];
            let (error, text) = tool_text(&mcp.call(5, "activity", json!({"max_rows": 0})));
            assert!(!error, "{text}");
            let after = [pooled(busy), pooled(idle)];
            assert_eq!(
                before.iter().zip(&after).filter(|(b, a)| b == a).count(),
                1,
                "one connection the call reset, one idle: {before:?} then {after:?}"
            );
            assert!(
                text.starts_with(
                    "-- sessions\nsession\tblocked_by\tblocking\tdepth\tstatus\tcommand\twait\t\
                     wait_ms\twait_resource\tcpu_ms\treads\telapsed_ms\tidle_ms\topen_tran\t\
                     tran_ms\tlogin\thost\tprogram\tdatabase\tstatement\tinput_buffer\n"
                ) || text.starts_with("-- no rows: sessions\n"),
                "{text}"
            );
            for spid in [busy, idle] {
                assert!(
                    !text
                        .lines()
                        .any(|line| line.split('\t').next() == Some(&spid.to_string())),
                    "session {spid} is shown:\n{text}"
                );
            }
            assert_eq!(mcp.finish().0, 0);
        }

        // Decision 30(c), as the server sees it: `sqlh` for a read-only run, `sqlh (writes)` for
        // --allow-write (the SELECT writes nothing), and `sqlh mcp` on a pooled connection, on
        // its first call and on the next, which reuses it.
        #[test]
        #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
        fn the_login_names_what_the_run_may_do() {
            let (p, db) = target();
            let sql = "SELECT @@SPID AS spid, APP_NAME() AS app, s.program_name \
                       FROM sys.dm_exec_sessions AS s WHERE s.session_id = @@SPID";
            for (flags, name) in [(&[][..], "sqlh"), (&["--allow-write"][..], "sqlh (writes)")] {
                let mut args = vec!["--format", "json", "-Q", sql];
                args.extend(flags);
                let r = live(&p, &db, &args);
                assert_eq!(r.code, 0, "{}", r.stdout);
                let row = first_row(&serde_json::from_str(r.stdout.trim_end()).expect("JSON"));
                assert_eq!(row["app"], name);
                assert_eq!(row["program_name"], name);
            }

            let mut mcp = Mcp::on(&p);
            let mut call = |id| {
                let arguments = json!({"sql": sql, "format": "json"});
                first_row(&ok_document(&mcp.call(id, "query", arguments)))
            };
            let (first, second) = (call(1), call(2));
            assert_eq!(
                first["spid"], second["spid"],
                "--pool 1 reuses its connection"
            );
            for row in [first, second] {
                assert_eq!(row["app"], "sqlh mcp");
                assert_eq!(row["program_name"], "sqlh mcp");
            }
            assert_eq!(mcp.finish().0, 0);
        }

        // Decision 30(c), for what shows no rows of its own: a schema command and `profiles
        // test` are read-only runs whatever --allow-write says. The debug seam checks the name
        // in the session's first batch, and fails the run if it is another; the plain query
        // shows the seam can fail.
        #[cfg(debug_assertions)]
        #[test]
        #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
        fn sqlhs_own_sql_logs_in_as_read_only_under_allow_write() {
            let (p, db) = target();
            let env = [(
                "SQLH_DEBUG_SESSION_PREFIX",
                "IF APP_NAME() <> N'sqlh' THROW 50000, N'logged in as another', 1;",
            )];

            let command = live_with(&p, &db, &env, &["--allow-write", "tables"]);
            assert_eq!(command.code, 0, "{}", command.stdout);

            let mut test = Command::new(exe());
            test.stdin(Stdio::null())
                .args(["profiles", "test", &p])
                .env(env[0].0, env[0].1);
            let test = run(&mut test);
            assert_eq!(test.code, 0, "{}", test.stdout);

            let write = live_with(&p, &db, &env, &["--allow-write", "-Q", "SELECT 1"]);
            assert_ne!(write.code, 0, "{}", write.stdout);
            assert!(
                write.stdout.contains("logged in as another"),
                "{}",
                write.stdout
            );
        }

        // docs/mcp-mode.md §4: the query tool through sqlh mcp and the test profile. Rows come
        // back in the text format, its status line last, isError false. A SQL error is isError
        // with the error's number and its line in the call's SQL (line 4, in the second
        // batch), exit 1. Every write is refused before anything runs, exit 5, worded for MCP
        // (`sqlh mcp is read-only`, never --allow-write), in text and in JSON, and the test's
        // own table in the scratch database (the call's `database`) holds what it held before.
        // Decision 30(a) through `query`: a NOLOCK read past another session's open insert says
        // so, in the CLI's words since no setting is named; `check` claims no read. A call's own
        // SET is undone by the next call's setup, so that call says nothing, on the same
        // connection (the pool here holds one).
        #[test]
        #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
        fn mcp_query_says_when_the_sql_reads_uncommitted() {
            let (p, db) = target();
            let probe = Probe::create(&p, &db);
            let _blocker = hold_a_write(&p, &db, &probe.name);
            let table = format!("[{db}].{}", probe.name);
            let mut mcp = Mcp::on(&p);
            let hint = format!("SELECT COUNT(*) AS n FROM {table} WITH (NOLOCK)");
            let (error, text) = tool_text(&mcp.call(1, "query", json!({"sql": hint})));
            assert!(!error, "{text}");
            assert_eq!(
                split_status(&text).0,
                "-- note: some reads were uncommitted (NOLOCK in the SQL): rows may include \
                 uncommitted, duplicated or missing data\n\
                 -- result 1\nn:int\n1\n-- 1 row\n"
            );

            let (error, text) = tool_text(&mcp.call(2, "check", json!({"sql": hint})));
            assert!(!error, "{text}");
            assert!(!text.contains("uncommitted"), "{text}");

            let level = "SELECT transaction_isolation_level AS level FROM sys.dm_exec_sessions \
                         WHERE session_id = @@SPID";
            let set = format!("SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED; {level}");
            let (error, text) = tool_text(&mcp.call(3, "query", json!({"sql": set})));
            assert!(!error, "{text}");
            assert_eq!(
                split_status(&text).0,
                "-- note: some reads were uncommitted (SET TRANSACTION ISOLATION LEVEL READ \
                 UNCOMMITTED in the SQL): rows may include uncommitted, duplicated or missing \
                 data\n-- result 1\nlevel:smallint\n1\n-- 1 row\n"
            );
            let (error, text) = tool_text(&mcp.call(4, "query", json!({"sql": level})));
            assert!(!error, "{text}");
            assert_eq!(
                split_status(&text).0,
                "-- result 1\nlevel:smallint\n2\n-- 1 row\n"
            );
        }

        #[test]
        #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
        fn mcp_query_answers_rows_and_errors_and_writes_nothing() {
            let (p, db) = target();
            let probe = Probe::create(&p, &db);
            let t = probe.name.clone();
            let filled = probe.server.write(&format!("INSERT {t} VALUES (1), (2)"));
            assert_eq!(filled.code, 0, "{}", filled.stdout);
            let contents = || {
                let r = live(&p, &db, &["-Q", &format!("SELECT id FROM {t} ORDER BY id")]);
                assert_eq!(r.code, 0, "{}", r.stdout);
                split_status(&r.stdout).0.to_owned()
            };
            let held = "-- result 1\nid:int\n1\n2\n-- 2 rows\n";
            assert_eq!(contents(), held);

            let mut mcp = Mcp::on(&p);
            let rows = "SELECT n FROM (VALUES (1), (2), (3)) AS v(n) ORDER BY n";
            let (error, text) = tool_text(&mcp.call(1, "query", json!({"sql": rows})));
            assert!(!error, "{text}");
            let (body, status) = split_status(&text);
            assert_eq!(body, "-- result 1\nn:int\n1\n2\n3\n-- 3 rows\n");
            assert!(
                status.starts_with("-- ok: 1 batch, ")
                    && status.contains(" ms; ")
                    && status.contains(", connect ")
                    && status.ends_with(" ms\n"),
                "{status}"
            );

            let failing =
                "SELECT 1 AS one\nGO\nSELECT 2 AS two;\nSELECT * FROM dbo.sqlh_no_such_table";
            let (error, text) = tool_text(&mcp.call(2, "query", json!({"sql": failing})));
            assert!(error, "{text}");
            let (body, status) = split_status(&text);
            assert_eq!(
                body,
                "-- batch 1 (line 1)\n-- result 1\none:int\n1\n-- 1 row\n\
                 -- batch 2 (line 3)\n-- result 2\ntwo:int\n2\n-- 1 row\n\
                 -- error 208 (severity 16, state 1, line 4): Invalid object name \
                 'dbo.sqlh_no_such_table'.\n"
            );
            assert!(
                status.starts_with("-- failed (exit 1): 1 error, first in batch 2, "),
                "{status}"
            );

            // Each write as the guard names it; the last one's first batch is a read, which
            // doesn't run either.
            let writes = [
                (format!("INSERT {t} VALUES (3)"), 1, format!("INSERT {t}")),
                (
                    format!("UPDATE {t} SET id = id + 10"),
                    1,
                    format!("UPDATE {t}"),
                ),
                (format!("DELETE {t}"), 1, format!("DELETE {t}")),
                (
                    format!("TRUNCATE TABLE {t}"),
                    1,
                    format!("TRUNCATE TABLE {t}"),
                ),
                (format!("DROP TABLE {t}"), 1, format!("DROP TABLE {t}")),
                (
                    format!("SELECT 1 AS one\nGO\nDELETE {t}"),
                    3,
                    format!("DELETE {t}"),
                ),
            ];
            for (id, (sql, line, what)) in (3..).zip(&writes) {
                let result = mcp.call(id, "query", json!({"sql": sql, "database": db}));
                let (error, text) = tool_text(&result);
                assert!(error, "{text}");
                let (body, status) = split_status(&text);
                assert_eq!(
                    body,
                    format!(
                        "-- blocked: line {line}: {what} would write; nothing was run. \
                         sqlh mcp is read-only\n"
                    )
                );
                assert!(
                    status.starts_with("-- failed (exit 5): blocked by the read-only guard, "),
                    "{status}"
                );
            }
            let insert = format!("INSERT {t} VALUES (4)");
            let result = mcp.call(
                9,
                "query",
                json!({"sql": insert, "database": db, "format": "json"}),
            );
            let (error, text) = tool_text(&result);
            assert!(error, "{text}");
            let document: Value = serde_json::from_str(text.trim_end()).expect("a JSON document");
            assert_eq!(document["exit_code"], 5, "{document}");
            assert_eq!(document["batches"], json!([]), "{document}");
            assert_eq!(
                document["error"],
                format!("line 1: INSERT {t} would write; nothing was run. sqlh mcp is read-only"),
            );

            let (code, messages, stderr) = mcp.finish();
            assert_eq!(code, 0, "{stderr}");
            assert_eq!(messages.len(), 9, "{messages:?}");
            assert!(
                !messages
                    .iter()
                    .any(|m| m.to_string().contains("--allow-write")),
                "{messages:?}"
            );
            assert_eq!(contents(), held, "nothing was written");
        }

        // docs/mcp-mode.md §4 (Timeout) and §5 (After a cancel), on one connection: a call
        // under `timeout: 1` that runs longer ends at about 1 s, exit 4, with the advice the
        // call can follow (raise timeout, up to the server's 30 s), and the next call is
        // answered on the same session. A call the client cancels while the server runs it
        // gets no answer, `--verbose` logs the cancel and the call's end, and the next call is
        // answered on the same session, at once and clean: its @@TRANCOUNT a fresh call's
        // (the wrapper's own). WAITFOR, the natural wait, is refused in a read-only call, exit
        // 5 (DESIGN.md §7), so a read blocked behind another session's write stands in for it
        // (`Blocked`).
        #[test]
        #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
        fn mcp_a_timeout_and_a_cancel_keep_the_session_and_leave_it_clean() {
            let (p, db) = target();
            let blocked = Blocked::on(&p, &db);
            let mut mcp = Mcp::on(&p);
            let waitfor = json!({"sql": "WAITFOR DELAY '00:00:05'", "timeout": 1});
            let (error, text) = tool_text(&mcp.call(1, "query", waitfor));
            assert!(error, "{text}");
            assert_eq!(
                split_status(&text).0,
                "-- blocked: line 1: WAITFOR is not allowed in read-only mode (if it is a \
                 column name, write it as [WAITFOR]); nothing was run. sqlh mcp is read-only\n"
            );

            let state = json!({
                "sql": "SELECT @@SPID AS spid, @@TRANCOUNT AS trancount, @@LOCK_TIMEOUT AS lock_timeout",
                "format": "json",
            });
            let fresh = ok_document(&mcp.call(2, "query", state.clone()));
            assert!(
                fresh["connect_ms"].as_u64() > Some(0),
                "a new login: {fresh}"
            );
            let fresh = first_row(&fresh);
            assert_eq!(fresh["trancount"], 1, "the wrapper's own transaction");
            let lock_timeout = fresh["lock_timeout"].as_i64().expect("@@LOCK_TIMEOUT");
            assert!(
                lock_timeout == -1 || lock_timeout >= 5000,
                "the profile's lock timeout must outlast the waits here: {fresh:?}"
            );

            let started = Instant::now();
            let timed_out = mcp.call(3, "query", json!({"sql": blocked.read, "timeout": 1}));
            let took = started.elapsed();
            let (error, text) = tool_text(&timed_out);
            assert!(error, "{text}");
            let (body, status) = split_status(&text);
            assert_eq!(
                body,
                "-- error: query timeout after 1 s in batch 1; raise timeout (the server allows \
                 up to 30 s) or narrow the query\n"
            );
            assert!(
                status.starts_with("-- failed (exit 4): timeout, "),
                "{status}"
            );
            assert!(took < Duration::from_secs(1) + GRACE, "{took:?}");
            let after_timeout = ok_document(&mcp.call(4, "query", state.clone()));
            assert_eq!(after_timeout["connect_ms"], 0, "{after_timeout}");
            assert_eq!(first_row(&after_timeout), fresh, "the same session, clean");

            let spid = fresh["spid"].as_i64().expect("an SPID");
            mcp.request(5, "query", &json!({"sql": blocked.read}));
            wait_until_blocked(&p, &db, spid);
            let cancelled = Instant::now();
            mcp.cancel(5);
            let after_cancel = ok_document(&mcp.call(6, "query", state));
            let took = cancelled.elapsed();
            assert!(took < GRACE, "the cancel ended the wait: {took:?}");
            assert_eq!(after_cancel["connect_ms"], 0, "{after_cancel}");
            assert_eq!(first_row(&after_cancel), fresh, "the same session, clean");
            let ended = format!("query on {}: exit 6 (cancelled) in ", p.to_lowercase());
            let stderr = mcp.stderr_with("exit 6 (cancelled)", Duration::from_secs(5));
            assert!(
                stderr.contains("sqlh mcp: request 5 cancelled\n"),
                "{stderr}"
            );
            assert!(stderr.to_lowercase().contains(&ended), "{stderr}");

            let (code, messages, stderr) = mcp.finish();
            assert_eq!(code, 0, "{stderr}");
            let ids: Vec<&Value> = messages.iter().map(|m| &m["id"]).collect();
            assert_eq!(
                ids,
                [1, 2, 3, 4, 6],
                "nothing for the cancelled call: {messages:?}"
            );
        }

        // docs/mcp-mode.md §9 (what a call sets doesn't leak), on one connection: a call that
        // changes database with USE (to another the login can read), turns ANSI_NULLS off and
        // NOCOUNT on, sets its language and SERIALIZABLE (and IMPLICIT_TRANSACTIONS,
        // ARITHIGNORE, XACT_ABORT, a lock timeout and a deadlock priority of its own) and
        // creates a #temp table sees all of that in force. The next call on the session sees
        // none of it, nor any of its effects, and three different steps undo it:
        // - the reset before that call (§5, Reset before every call): the profile's database,
        //   the login's language (a month is named in it again), and NOCOUNT,
        //   IMPLICIT_TRANSACTIONS and ARITHIGNORE off (an INSERT reports its row again);
        // - sqlh's session setup, which every call sends after the reset: ANSI_NULLS on (NULL =
        //   NULL is unknown again), XACT_ABORT off, sqlh's lock timeout and deadlock priority,
        //   and READ COMMITTED;
        // - the setter call's own wrapper rollback, at its end: the #temp table was made inside
        //   the wrapper transaction, so the rollback drops it before any reset, and the next
        //   call can't read it (error 208).
        // So the #temp table and NULL = NULL are outcomes, not evidence of the reset: without
        // the reset they come out as here, and only the reset's items fail. The reset's own
        // drop of a #temp table can't be reached through sqlh mcp (the guard refuses
        // transaction control, so no call's #temp table outlives its wrapper);
        // db::spike::spike_reset covers it at the driver level.
        #[test]
        #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
        fn mcp_what_a_call_sets_is_gone_from_the_next_call() {
            let (p, _) = target();
            let mut mcp = Mcp::on(&p);
            let state = "CREATE TABLE #sqlh_counted (id int);\nINSERT #sqlh_counted VALUES (1);\n\
                 SELECT @@SPID AS spid, DB_NAME() AS db, s.transaction_isolation_level AS \
                 isolation, @@OPTIONS AS options, @@LANGUAGE AS language_name, \
                 @@LOCK_TIMEOUT AS lock_timeout, s.deadlock_priority, \
                 DATENAME(month, '20200101') AS month_name, \
                 CASE WHEN NULL = NULL THEN 1 ELSE 0 END AS null_equals_null, \
                 OBJECT_ID(N'tempdb..#sqlh_left') AS temp_table \
                 FROM sys.dm_exec_sessions AS s WHERE s.session_id = @@SPID";
            let options = |row: &Row| row["options"].as_i64().expect("@@OPTIONS");
            // @@OPTIONS bits: the two whose effects the test shows (ANSI_NULLS, which sqlh's
            // session setup turns on again, and NOCOUNT, which the reset turns off), and three
            // more the setter sets, which the reset clears (IMPLICIT_TRANSACTIONS, ARITHIGNORE)
            // or the session setup sets again (XACT_ABORT, with the lock timeout and the
            // deadlock priority).
            let (ansi_nulls, nocount) = (32, 512);
            let others = 2 | 128 | 16384;

            let fresh_document =
                ok_document(&mcp.call(1, "query", json!({"sql": state, "format": "json"})));
            assert!(
                fresh_document["connect_ms"].as_u64() > Some(0),
                "a new login"
            );
            let fresh = first_row(&fresh_document);
            assert_eq!(fresh["isolation"], 2, "READ COMMITTED: {fresh:?}");
            assert_eq!(
                options(&fresh) & (ansi_nulls | nocount | others),
                ansi_nulls,
                "{fresh:?}"
            );
            assert_eq!(fresh["null_equals_null"], 0, "{fresh:?}");
            assert_eq!(fresh["temp_table"], Value::Null, "{fresh:?}");
            let counted = events(&fresh_document, "rows_affected");
            assert_eq!(counted, [&json!({"type": "rows_affected", "count": 1})]);

            let other = if fresh["db"] == "master" {
                "tempdb"
            } else {
                "master"
            };
            let setter = format!(
                "USE [{other}];\nSET ANSI_NULLS OFF;\nSET NOCOUNT ON;\nSET LANGUAGE French;\n\
                 SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED;\n\
                 SET IMPLICIT_TRANSACTIONS ON;\nSET ARITHIGNORE ON;\nSET XACT_ABORT ON;\n\
                 SET LOCK_TIMEOUT 5;\nSET DEADLOCK_PRIORITY -8;\n\
                 CREATE TABLE #sqlh_left (id int);\nINSERT #sqlh_left VALUES (1);\n{state}"
            );
            let set_document =
                ok_document(&mcp.call(2, "query", json!({"sql": setter, "format": "json"})));
            let set = first_row(&set_document);
            assert_eq!(set["spid"], fresh["spid"], "one session");
            assert_eq!(set["db"], other, "{set:?}");
            assert_eq!(set["isolation"], 1, "READ UNCOMMITTED: {set:?}");
            assert_eq!(
                options(&set) & (ansi_nulls | nocount | others),
                nocount | others,
                "{set:?}"
            );
            assert_eq!(set["lock_timeout"], 5, "{set:?}");
            assert_eq!(set["deadlock_priority"], -8, "{set:?}");
            assert_ne!(set["lock_timeout"], fresh["lock_timeout"], "{fresh:?}");
            assert_ne!(
                set["deadlock_priority"], fresh["deadlock_priority"],
                "{fresh:?}"
            );
            assert_ne!(set["language_name"], fresh["language_name"], "{set:?}");
            assert_eq!(set["month_name"], "janvier", "{set:?}");
            assert_eq!(set["null_equals_null"], 1, "{set:?}");
            assert!(set["temp_table"].is_i64(), "{set:?}");
            assert!(events(&set_document, "rows_affected").is_empty(), "NOCOUNT");

            let next_document =
                ok_document(&mcp.call(3, "query", json!({"sql": state, "format": "json"})));
            assert_eq!(next_document["connect_ms"], 0, "no new login");
            assert_eq!(
                first_row(&next_document),
                fresh,
                "a fresh call's session again"
            );
            assert_eq!(
                events(&next_document, "rows_affected"),
                counted,
                "NOCOUNT off"
            );

            let (error, text) =
                tool_text(&mcp.call(4, "query", json!({"sql": "SELECT id FROM #sqlh_left"})));
            assert!(error, "{text}");
            let (body, status) = split_status(&text);
            assert_eq!(
                body,
                "-- error 208 (severity 16, state 0, line 1): Invalid object name '#sqlh_left'.\n"
            );
            assert!(status.ends_with(", connect 0 ms\n"), "{status}");
            let (code, _, stderr) = mcp.finish();
            assert_eq!(code, 0, "{stderr}");
        }

        #[test]
        #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
        fn mcp_refuses_the_session_state_the_cli_keeps() {
            let (p, db) = target();
            // The CLI, whose session ends with the run: AUTOPILOT takes hold of the next batch,
            // and an explicit identity goes in. All of it in the wrapper, on a #temp table.
            let autopilot = live(&p, &db, &["-Q", "SET AUTOPILOT ON\nGO\nSELECT 1 AS one"]);
            assert_eq!(autopilot.code, 0, "{}", autopilot.stdout);
            assert!(
                autopilot.stdout.contains("<ShowPlanXML"),
                "{}",
                autopilot.stdout
            );
            let identity = live(
                &p,
                &db,
                &[
                    "-Q",
                    "CREATE TABLE #t (id int IDENTITY, c int);\nSET IDENTITY_INSERT #t ON;\n\
                     INSERT #t (id, c) VALUES (7, 1);\nSET IDENTITY_INSERT #t OFF;\n\
                     SELECT id, c FROM #t",
                ],
            );
            assert_eq!(identity.code, 0, "{}", identity.stdout);
            assert!(identity.stdout.contains("\n7\t1\n"), "{}", identity.stdout);

            let mut mcp = Mcp::on(&p);
            let opened = "OPEN SYMMETRIC KEY k DECRYPTION BY CERTIFICATE c";
            for (id, tool, sql, what) in [
                (1, "query", "SET AUTOPILOT ON", "SET AUTOPILOT"),
                (2, "check", "SET AUTOPILOT ON", "SET AUTOPILOT"),
                (
                    3,
                    "query",
                    "SET IDENTITY_INSERT #t ON",
                    "SET IDENTITY_INSERT",
                ),
                (4, "query", opened, "OPEN SYMMETRIC KEY"),
                (5, "check", opened, "OPEN SYMMETRIC KEY"),
                (
                    6,
                    "query",
                    "OPEN MASTER KEY DECRYPTION BY PASSWORD = 'x'",
                    "OPEN MASTER KEY",
                ),
            ] {
                let result = mcp.call(id, tool, json!({"sql": sql}));
                assert_eq!(result["isError"], true, "{tool}: {sql}: {result}");
                let text = result["content"][0]["text"].as_str().unwrap();
                assert_eq!(
                    text.lines().next().unwrap_or(""),
                    format!(
                        "-- blocked: line 1: {what} leaves session state sqlh mcp's reset isn't \
                         known to clear; nothing was run. Run it with the sqlh CLI, whose \
                         session ends with the run"
                    ),
                    "{tool}: {sql}"
                );
            }
            // Nothing took hold: the next call on the session gets its rows, not a plan.
            let result = mcp.call(7, "query", json!({"sql": "SELECT 1 AS one"}));
            assert_eq!(result["isError"], false, "{result}");
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(text.starts_with("-- result 1\none:int\n1\n"), "{text}");
            mcp.finish();
        }

        // The external review's question 3 (plan-history.md, Phase 5.2 and 5.3 external review), on
        // one connection: a fresh login's session against the next call's, after a call that
        // sets ROWCOUNT, TEXTSIZE, LANGUAGE, DATEFORMAT, DATEFIRST and CONTEXT_INFO and opens a
        // GLOBAL cursor, all of which the guard lets through. Values: DBCC USEROPTIONS (which
        // lists rowcount while it is set), @@TEXTSIZE, @@LANGUAGE, @@DATEFIRST, the session's
        // date_format, CONTEXT_INFO() and CURSOR_STATUS. Effects: a SELECT of five rows
        // returns five (two under ROWCOUNT 2), a 50-character value comes whole (cut to 10
        // under TEXTSIZE 10), a month's name, a Sunday's weekday number and the reading of
        // '01/02/03' are the fresh session's, and FETCH finds no cursor (error 16916). Each is
        // in force in the call that set it and the fresh login's again in the next: the reset
        // restores them all, so the session setup needs no statement for any of them. App
        // locks and session context, the review's other two, are refused by the guard, exit 5.
        #[test]
        #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
        fn mcp_the_reset_gives_the_next_call_a_fresh_logins_session() {
            let (p, _) = target();
            let mut mcp = Mcp::on(&p);
            let state = "DBCC USEROPTIONS;\n\
                 SELECT @@SPID AS spid, @@TEXTSIZE AS text_size, @@LANGUAGE AS language_name, \
                 @@DATEFIRST AS date_first, s.date_format, CONTEXT_INFO() AS context, \
                 CURSOR_STATUS('global', 'sqlh_reset_cursor') AS cursor_status \
                 FROM sys.dm_exec_sessions AS s WHERE s.session_id = @@SPID;\n\
                 SELECT n FROM (VALUES (1), (2), (3), (4), (5)) AS v(n) ORDER BY n;\n\
                 SELECT REPLICATE(CAST('x' AS varchar(max)), 50) AS long_value;\n\
                 SELECT DATENAME(month, '20200101') AS month_name, \
                 DATEPART(weekday, '20200105') AS sunday, \
                 CONVERT(char(10), CAST('01/02/03' AS datetime), 23) AS read_as";
            let fresh_document =
                ok_document(&mcp.call(1, "query", json!({"sql": state, "format": "json"})));
            assert!(
                fresh_document["connect_ms"].as_u64() > Some(0),
                "a new login"
            );
            let fresh = result_sets(&fresh_document);
            assert_eq!(fresh.len(), 5, "{fresh_document}");
            let option = |sets: &[Vec<Row>], name: &str| {
                sets[0]
                    .iter()
                    .find(|row| row["Set Option"] == name)
                    .map(|row| row["Value"].clone())
            };
            assert_eq!(option(&fresh, "rowcount"), None, "{fresh:?}");
            assert_eq!(fresh[1][0]["cursor_status"], -3, "no cursor: {fresh:?}");
            assert_eq!(fresh[1][0]["context"], Value::Null, "{fresh:?}");
            assert_eq!(fresh[2].len(), 5, "{fresh:?}");
            assert_eq!(fresh[3][0]["long_value"], "x".repeat(50), "{fresh:?}");

            let setter = format!(
                "SET ROWCOUNT 2;\nSET TEXTSIZE 10;\nSET LANGUAGE French;\nSET DATEFORMAT ymd;\n\
                 SET DATEFIRST 3;\nSET CONTEXT_INFO 0x53514C48;\n\
                 DECLARE sqlh_reset_cursor CURSOR GLOBAL FOR SELECT 1 AS one;\n\
                 OPEN sqlh_reset_cursor;\n{state}"
            );
            let set_document =
                ok_document(&mcp.call(2, "query", json!({"sql": setter, "format": "json"})));
            let set = result_sets(&set_document);
            assert_eq!(set.len(), 5, "{set_document}");
            assert_eq!(option(&set, "rowcount"), Some(json!("2")), "{set:?}");
            assert_eq!(option(&set, "textsize"), Some(json!("10")), "{set:?}");
            assert_eq!(option(&set, "dateformat"), Some(json!("ymd")), "{set:?}");
            assert_eq!(option(&set, "datefirst"), Some(json!("3")), "{set:?}");
            let (was, now) = (&fresh[1][0], &set[1][0]);
            assert_eq!(now["spid"], was["spid"], "one session");
            assert_eq!(now["text_size"], 10, "{now:?}");
            assert_ne!(now["language_name"], was["language_name"], "{now:?}");
            assert_eq!(now["date_first"], 3, "{now:?}");
            assert_eq!(now["date_format"], "ymd", "{now:?}");
            assert!(
                now["context"]
                    .as_str()
                    .is_some_and(|c| c.starts_with("0x53514C48")),
                "{now:?}"
            );
            assert_eq!(now["cursor_status"], 1, "an open cursor: {now:?}");
            assert_eq!(set[2].len(), 2, "ROWCOUNT 2: {set:?}");
            assert_eq!(
                set[3][0]["long_value"],
                "x".repeat(10),
                "TEXTSIZE 10: {set:?}"
            );
            let effects = &set[4][0];
            assert_eq!(effects["month_name"], "janvier", "{effects:?}");
            assert_eq!(effects["sunday"], 5, "DATEFIRST 3: {effects:?}");
            assert_eq!(effects["read_as"], "2001-02-03", "ymd: {effects:?}");
            for name in ["month_name", "sunday", "read_as"] {
                assert_ne!(effects[name], fresh[4][0][name], "{name}: {fresh:?}");
            }

            let next_document =
                ok_document(&mcp.call(3, "query", json!({"sql": state, "format": "json"})));
            assert_eq!(next_document["connect_ms"], 0, "no new login");
            assert_eq!(
                result_sets(&next_document),
                fresh,
                "the fresh login's options, values and effects, on its SPID"
            );

            let fetch = json!({"sql": "FETCH NEXT FROM sqlh_reset_cursor"});
            let (error, text) = tool_text(&mcp.call(4, "query", fetch));
            assert!(error, "{text}");
            let (body, status) = split_status(&text);
            assert_eq!(
                body,
                "-- error 16916 (severity 16, state 1): A cursor with the name \
                 'sqlh_reset_cursor' does not exist.\n"
            );
            assert!(status.ends_with(", connect 0 ms\n"), "{status}");

            // App locks and session context can't be set at all: the guard's EXEC allowlist
            // admits neither procedure, so they are for the session layer to check if that
            // changes (the review's question 3).
            for (id, procedure, sql) in [
                (
                    5,
                    "sp_getapplock",
                    "EXEC sp_getapplock N'sqlh', N'Shared', N'Session'",
                ),
                (
                    6,
                    "sp_set_session_context",
                    "EXEC sp_set_session_context N'sqlh', 1",
                ),
            ] {
                let (error, text) = tool_text(&mcp.call(id, "query", json!({"sql": sql})));
                assert!(error, "{text}");
                assert_eq!(
                    split_status(&text).0,
                    format!(
                        "-- blocked: line 1: EXEC {procedure} isn't on sqlh's list of read-only \
                         procedures, so sqlh can't tell what it does; nothing was run. sqlh mcp \
                         is read-only\n"
                    )
                );
            }
            let (code, _, stderr) = mcp.finish();
            assert_eq!(code, 0, "{stderr}");
        }

        // Decision 17, amended (docs/mcp-mode.md §5, After a cancel), on one connection: a call
        // creates a #temp table, turns ANSI_NULLS off and NOCOUNT on, sets its language and
        // READ UNCOMMITTED, and is cancelled by the client while it waits in a read (`Blocked`,
        // since the guard refuses WAITFOR). The driver keeps the connection: the server shows
        // the session idle with no open transaction, so put_back has rolled the wrapper back,
        // and with it dropped the #temp table, which was made inside the wrapper; and still at
        // the cancelled call's level and language, since no call has run since. The next call,
        // on the same SPID with no new login, sees a fresh call's @@TRANCOUNT (1, the wrapper's
        // own), @@OPTIONS (ANSI_NULLS on again by sqlh's session setup, NOCOUNT off again by
        // the reset), language (the reset's) and level (READ COMMITTED, the session setup's:
        // the reset leaves the level as it was), and no #temp table (put_back's rollback).
        #[test]
        #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
        fn mcp_a_cancel_the_driver_kept_leaves_the_next_call_clean() {
            let (p, db) = target();
            let blocked = Blocked::on(&p, &db);
            let mut mcp = Mcp::on(&p);
            let state = "SELECT @@SPID AS spid, @@TRANCOUNT AS trancount, @@OPTIONS AS options, \
                 @@LANGUAGE AS language_name, s.transaction_isolation_level AS isolation, \
                 OBJECT_ID(N'tempdb..#sqlh_cancelled') AS temp_table \
                 FROM sys.dm_exec_sessions AS s WHERE s.session_id = @@SPID";
            let fresh_document =
                ok_document(&mcp.call(1, "query", json!({"sql": state, "format": "json"})));
            assert!(
                fresh_document["connect_ms"].as_u64() > Some(0),
                "a new login"
            );
            let fresh = first_row(&fresh_document);
            assert_eq!(
                fresh["trancount"], 1,
                "the wrapper's own transaction: {fresh:?}"
            );
            assert_eq!(fresh["isolation"], 2, "{fresh:?}");
            let spid = fresh["spid"].as_i64().expect("an SPID");

            let cancelled = format!(
                "CREATE TABLE #sqlh_cancelled (id int);\nINSERT #sqlh_cancelled VALUES (1);\n\
                 SET ANSI_NULLS OFF;\nSET NOCOUNT ON;\nSET LANGUAGE French;\n\
                 SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED;\n{}",
                blocked.read
            );
            mcp.request(2, "query", &json!({"sql": cancelled}));
            wait_until_blocked(&p, &db, spid);
            let session = "s.transaction_isolation_level AS isolation, s.language AS \
                 language_name, s.ansi_nulls, s.open_transaction_count AS transactions, \
                 (SELECT COUNT(*) FROM sys.dm_exec_requests AS r \
                 WHERE r.session_id = s.session_id) AS requests";
            let running = on_server(&p, &db, spid, session);
            assert_eq!(running["isolation"], 1, "{running:?}");
            assert_eq!(running["ansi_nulls"], 0, "{running:?}");
            assert_ne!(
                running["language_name"], fresh["language_name"],
                "{running:?}"
            );
            assert_eq!(running["requests"], 1, "{running:?}");

            mcp.cancel(2);
            let stderr = mcp.stderr_with("exit 6 (cancelled)", Duration::from_secs(10));
            assert!(
                stderr.contains("sqlh mcp: request 2 cancelled\n"),
                "{stderr}"
            );
            assert!(stderr.contains("exit 6 (cancelled)"), "{stderr}");
            // Logged once the call has put its connection back.
            let idle = on_server(&p, &db, spid, session);
            assert_eq!(idle["requests"], 0, "idle: {idle:?}");
            assert_eq!(idle["transactions"], 0, "the wrapper rolled back: {idle:?}");
            assert_eq!(idle["isolation"], 1, "no call has run since: {idle:?}");
            assert_eq!(idle["language_name"], running["language_name"], "{idle:?}");

            let next_document =
                ok_document(&mcp.call(3, "query", json!({"sql": state, "format": "json"})));
            assert_eq!(
                next_document["connect_ms"], 0,
                "the connection the driver kept"
            );
            assert_eq!(
                first_row(&next_document),
                fresh,
                "a fresh call's session, same SPID"
            );

            let (code, messages, stderr) = mcp.finish();
            assert_eq!(code, 0, "{stderr}");
            let ids: Vec<&Value> = messages.iter().map(|m| &m["id"]).collect();
            assert_eq!(ids, [1, 3], "nothing for the cancelled call: {messages:?}");
        }

        /// The test profile's table in the machine's profiles file (`SQLH_CONFIG`, else the
        /// default place), as the file has it: its spelling of the name and its key lines.
        /// Read, never written.
        fn test_profile_entry(profile: &str) -> (String, Vec<String>) {
            let path = std::env::var_os("SQLH_CONFIG")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    PathBuf::from(std::env::var_os("USERPROFILE").expect("USERPROFILE is set"))
                        .join(".sqlh")
                        .join("profiles.toml")
                });
            let text = fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("the profiles file {}: {e}", path.display()));
            let mut entry: Option<(String, Vec<String>)> = None;
            let mut inside = false;
            for line in text.lines().map(str::trim) {
                if let Some(header) = line.strip_prefix('[') {
                    let header = header.split('#').next().unwrap_or("").trim();
                    let name = header
                        .trim_end_matches(']')
                        .trim()
                        .trim_start_matches("profiles.")
                        .trim_matches('"');
                    inside = name.eq_ignore_ascii_case(profile);
                    if inside {
                        entry = Some((name.to_owned(), Vec::new()));
                    }
                } else if inside
                    && !line.is_empty()
                    && !line.starts_with('#')
                    && let Some((_, lines)) = entry.as_mut()
                {
                    lines.push(line.to_owned());
                }
            }
            entry.unwrap_or_else(|| panic!("no [profiles.{profile}] in {}", path.display()))
        }

        // Decision 24 through sqlh mcp, on one connection of a profile with snapshot = true (a
        // copy of the test profile's entry, as in the next test): every call reads under
        // SNAPSHOT, in the database it names too, past another session's open write; a level a
        // call sets for itself is gone from the next; and the connection's reset, setup and USE
        // all work at that level.
        #[test]
        #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
        fn mcp_a_snapshot_profile_reads_every_call_under_snapshot() {
            let (p, db) = target();
            let blocked = Blocked::on(&p, &db);
            let (spelled, lines) = test_profile_entry(&p);
            let kept: Vec<&str> = lines
                .iter()
                .map(String::as_str)
                .filter(|line| {
                    let key = line.split('=').next().unwrap_or("").trim();
                    !["snapshot", "read_uncommitted"].contains(&key)
                })
                .collect();
            let dir = OwnScratch::new("live_mcp_snapshot");
            let config = dir.0.join("profiles.toml");
            fs::write(
                &config,
                format!(
                    "[profiles.{spelled}]\n{}\nsnapshot = true\n",
                    kept.join("\n")
                ),
            )
            .expect("the scratch profiles file");
            let mut command = Command::new(exe());
            command
                .env("SQLH_CONFIG", &config)
                .args(["mcp", "--profile", &spelled])
                .args(MCP_FLAGS);
            let mut mcp = Mcp::start(&mut command);

            let state = "SELECT @@SPID AS spid, s.transaction_isolation_level AS isolation \
                         FROM sys.dm_exec_sessions AS s WHERE s.session_id = @@SPID";
            let read = format!("SELECT COUNT(*) AS n FROM {}", blocked.table());
            let mut call = |id: u64, sql: &str| {
                let arguments = json!({"sql": sql, "database": db, "format": "json"});
                ok_document(&mcp.call(id, "query", arguments))
            };
            let first = first_row(&call(1, state));
            assert_eq!(first["isolation"], 5, "{first:?}");
            assert_eq!(first_row(&call(2, &read))["n"], 0, "the committed rows");
            // Another level for one call, which then reads the open insert's row.
            let dirty = format!("SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED; {read}");
            assert_eq!(first_row(&call(3, &dirty))["n"], 1, "the open insert's row");
            let next = call(4, state);
            assert_eq!(next["connect_ms"], 0, "one connection");
            assert_eq!(first_row(&next), first, "snapshot again, on one session");

            let sql = "CREATE TABLE #c (n int);\nCREATE INDEX i ON #c (n)";
            let (error, text) = tool_text(&mcp.call(5, "query", json!({"sql": sql})));
            assert!(error, "{text}");
            assert!(
                text.contains("-- error 3964 ")
                    && text.contains(
                        "\n-- note: the profile's snapshot = true starts the call in a snapshot \
                         transaction; use a profile without it, and no SET TRANSACTION ISOLATION \
                         LEVEL SNAPSHOT in the SQL\n"
                    ),
                "{text}"
            );
            // The error rolled the wrapper back; the connection serves the next calls all the same.
            for (id, tool) in [(6, "info"), (7, "activity"), (8, "databases")] {
                let (error, text) = tool_text(&mcp.call(id, tool, json!({})));
                assert!(!error, "{tool}: {text}");
            }
            let hint = format!("{read} WITH (HOLDLOCK)");
            let (error, text) = tool_text(&mcp.call(9, "query", json!({"sql": hint})));
            assert!(error, "{text}");
            assert_eq!(
                split_status(&text).0,
                "-- blocked: line 1: HOLDLOCK holds its locks until the run ends, so other \
                 sessions wait on them (if it is a column name, write it as [HOLDLOCK], or \
                 t.[HOLDLOCK] in parentheses; where a column list defines it, use another name); \
                 nothing was run. Remove it: a read without it releases its locks as it goes\n"
            );
            let (code, _, stderr) = mcp.finish();
            assert_eq!(code, 0, "{stderr}");
        }

        // docs/mcp-mode.md §3 (decision 18): a server reaches the profiles listed at its
        // launch, each by a call's `profile`, and no other. The machine's profiles file need
        // hold only the test profile, so this server reads a scratch one (SQLH_CONFIG) with
        // three: a copy of the test profile's entry, whose password Credential Manager still
        // gives, since a credential is bound to the profile's name, its login and its
        // connection identity (R20) and the copy keeps all three; a profile for a read-only
        // login made for this test (Reader, decision 5) on the same server and the scratch
        // database, whose password reaches sqlh through SQLCMDPASSWORD (Credential Manager
        // holds none for it); and a third like it, in the file but not listed. Calls reach the
        // test profile's login and the reader's (its login, its database and its read rights),
        // info names each profile, and a call naming the unlisted profile, one in no file, or
        // none (with two listed) is refused: isError, the usage error, exit 3. The scratch file
        // is in a directory of this test process's own (`OwnScratch`), removed at the end.
        #[test]
        #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
        fn mcp_each_listed_profile_is_reached_and_no_other() {
            let (p, db) = target();
            let reader = Reader::create(&p, &db);
            let (spelled, lines) = test_profile_entry(&p);
            let pid = std::process::id();
            let (reading, unlisted) =
                (format!("live-reader-{pid}"), format!("live-unlisted-{pid}"));
            let key = |line: &str| {
                line.split_once('=')
                    .map_or("", |(key, _)| key.trim())
                    .to_owned()
            };
            let connection: Vec<&String> = lines
                .iter()
                .filter(|line| {
                    [
                        "server",
                        "encrypt",
                        "trust_server_certificate",
                        "login_timeout",
                    ]
                    .contains(&key(line).as_str())
                })
                .collect();
            assert!(
                connection.iter().any(|line| key(line) == "server"),
                "the test profile names its server"
            );
            let quoted = |text: &str| text.replace('\\', "\\\\").replace('"', "\\\"");
            let reader_entry = |name: &str| {
                let mut entry = format!("[profiles.{name}]\n");
                for line in &connection {
                    entry.push_str(line);
                    entry.push('\n');
                }
                entry.push_str(&format!(
                    "auth = \"sql\"\nuser = \"{}\"\ndatabase = \"{}\"\n",
                    reader.login,
                    quoted(&db)
                ));
                entry
            };
            let dir = OwnScratch::new("live_mcp_profiles");
            let config = dir.0.join("profiles.toml");
            fs::write(
                &config,
                format!(
                    "[profiles.{spelled}]\n{}\n\n{}\n{}",
                    lines.join("\n"),
                    reader_entry(&reading),
                    reader_entry(&unlisted)
                ),
            )
            .expect("the scratch profiles file");

            let mut command = Command::new(exe());
            command
                .env("SQLH_CONFIG", &config)
                .env("SQLCMDPASSWORD", &reader.password)
                .args(["mcp", "--profile", &spelled, "--profile", &reading])
                .args(MCP_FLAGS);
            let mut mcp = Mcp::start(&mut command);

            let tools = mcp.list(1);
            let schema = &tools["result"]["tools"][0]["inputSchema"];
            assert_eq!(
                schema["properties"]["profile"]["enum"],
                json!([spelled, reading])
            );
            assert!(
                schema["required"]
                    .as_array()
                    .is_some_and(|r| r.contains(&json!("profile"))),
                "{schema}"
            );

            let who = "SELECT SUSER_NAME() AS login, DB_NAME() AS db";
            let cli = live(&p, &db, &["--format", "json", "-Q", who]);
            assert_eq!(cli.code, 0, "{}", cli.stdout);
            let test_login = first_row(&serde_json::from_str(cli.stdout.trim_end()).expect("JSON"))
                ["login"]
                .clone();
            assert_ne!(test_login, reader.login.as_str());

            let as_test = first_row(&ok_document(&mcp.call(
                2,
                "query",
                json!({"sql": who, "profile": spelled, "format": "json"}),
            )));
            assert_eq!(as_test["login"], test_login, "{as_test:?}");
            let as_reader = first_row(&ok_document(&mcp.call(
                3,
                "query",
                json!({"sql": who, "profile": reading, "format": "json"}),
            )));
            assert_eq!(as_reader["login"], reader.login.as_str(), "{as_reader:?}");
            assert_eq!(
                as_reader["db"],
                db.as_str(),
                "the reader profile's database"
            );
            let count = format!("SELECT COUNT(*) AS n FROM {}", reader.probe.name);
            let read = first_row(&ok_document(&mcp.call(
                4,
                "query",
                json!({"sql": count, "profile": reading, "format": "json"}),
            )));
            assert_eq!(read["n"], 0, "{read:?}");
            for (id, profile) in [(5, &spelled), (6, &reading)] {
                let info = mcp.call(id, "info", json!({"profile": profile}));
                let (error, text) = tool_text(&info);
                assert!(!error, "{text}");
                assert!(
                    text.contains(&format!("-- note: profile {profile}; connected in 0 ms")),
                    "{text}"
                );
            }

            let refusal = |mcp: &mut Mcp, id: u64, arguments: Value, error: String| {
                let (failed, text) = tool_text(&mcp.call(id, "query", arguments));
                assert!(failed, "{text}");
                let (body, status) = split_status(&text);
                assert_eq!(
                    body,
                    format!("-- error: invalid arguments for query: {error}\n")
                );
                assert!(
                    status.starts_with("-- failed (exit 3): usage error, "),
                    "{status}"
                );
            };
            let listed = format!("{spelled}, {reading}");
            refusal(
                &mut mcp,
                7,
                json!({"sql": who}),
                format!("missing required property profile: one of {listed}"),
            );
            for (id, profile) in [(8, unlisted.as_str()), (9, "nowhere")] {
                refusal(
                    &mut mcp,
                    id,
                    json!({"sql": who, "profile": profile}),
                    format!("profile {profile} isn't one of {listed}"),
                );
            }

            let (code, messages, stderr) = mcp.finish();
            assert_eq!(code, 0, "{stderr}");
            assert_eq!(messages.len(), 9, "{messages:?}");
            assert!(
                stderr.contains(&format!("sqlh mcp: serving {listed}\n")),
                "{stderr}"
            );
            assert!(
                stderr.contains(&format!("query on {spelled}: exit 0 in ")),
                "{stderr}"
            );
            assert!(
                stderr.contains(&format!("query on {reading}: exit 0 in ")),
                "{stderr}"
            );
            assert!(!stderr.contains(&unlisted), "{stderr}");
            let everything = format!("{messages:?}{stderr}");
            assert!(
                !everything.contains(&reader.password),
                "the password never shows"
            );
        }

        // Decisions 19 and 41 (docs/notes/driver-0.3.0.md §2): a pooled connection killed on
        // the server between two calls is replaced by the engine's own retry, on a new login
        // that the call reports as connect time, never by the driver's session recovery,
        // which sqlh keeps off. The kill is of this test's own server's session.
        #[test]
        #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
        fn a_pooled_connection_killed_between_calls_is_replaced_by_the_engines_retry() {
            let (p, db) = target();
            let mut mcp = Mcp::on(&p);
            // The connection's id, not the session's login time: a reset gives the session a
            // new login_time (seen live), while the connection keeps its id until it closes.
            let who = "SELECT @@SPID AS spid, CAST(c.connection_id AS varchar(36)) AS connection \
                 FROM sys.dm_exec_connections AS c WHERE c.session_id = @@SPID";
            let first = ok_document(&mcp.call(1, "query", json!({"sql": who, "format": "json"})));
            let before = result_sets(&first)[0][0].clone();
            let spid = before["spid"].as_i64().expect("a session id");
            let reused = ok_document(&mcp.call(2, "query", json!({"sql": who, "format": "json"})));
            assert_eq!(reused["connect_ms"], 0, "the same connection: {reused}");
            assert_eq!(result_sets(&reused)[0][0], before, "the same connection");

            let killed = live(&p, &db, &["--allow-write", "-Q", &format!("KILL {spid}")]);
            assert_eq!(killed.code, 0, "{}", killed.stdout);

            let after_kill =
                ok_document(&mcp.call(3, "query", json!({"sql": who, "format": "json"})));
            assert!(
                after_kill["connect_ms"].as_u64() > Some(0),
                "a new login: {after_kill}"
            );
            let after = result_sets(&after_kill)[0][0].clone();
            assert_ne!(
                after["connection"], before["connection"],
                "a new connection: {after:?} after {before:?}"
            );
        }

        // Decision 26(d) as amended by 106: `KILL n WITH STATUSONLY`, alone, runs without the
        // wrapper, in the CLI and in a call, and ends nothing; with other SQL it is refused.
        // EXECUTE AS, which the CLI allows, is refused in a call (decision 26(e)).
        #[test]
        #[ignore = "live: needs SQLH_TEST_PROFILE; run with --ignored"]
        fn kill_with_statusonly_runs_alone_and_execute_as_stays_in_the_cli() {
            let (p, db) = target();
            let mut mcp = Mcp::on(&p);
            let who = "SELECT @@SPID AS spid, @@TRANCOUNT AS tc";
            let first = ok_document(&mcp.call(1, "query", json!({"sql": who, "format": "json"})));
            let before = result_sets(&first)[0][0].clone();
            let spid = before["spid"].as_i64().expect("a session id");
            assert_eq!(before["tc"], 1, "{before:?}");

            // The CLI, on the server's idle session: a report, not error 6115.
            let r = live(&p, &db, &["-Q", &format!("KILL {spid} WITH STATUSONLY")]);
            assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
            let report = format!(
                "-- error 6120 (severity 16, state 1, line 1): Status report cannot be obtained. \
                 Rollback operation for Process ID {spid} is not in progress.\n"
            );
            assert!(r.stdout.contains(&report), "{}", r.stdout);
            let r = live(
                &p,
                &db,
                &["-Q", &format!("KILL {spid} WITH STATUSONLY; SELECT 1")],
            );
            assert_eq!(r.code, 5, "{}{}", r.stdout, r.stderr);
            assert!(
                r.stdout.contains(
                    "-- blocked: line 1: KILL ... WITH STATUSONLY runs only by itself, once"
                ),
                "{}",
                r.stdout
            );

            // A call, on another server's idle session (R89: not a fixed id, which a busy
            // server can have given out): the same report, not 6115.
            let mut other = Mcp::on(&p);
            let theirs =
                ok_document(&other.call(1, "query", json!({"sql": who, "format": "json"})));
            let idle = result_sets(&theirs)[0][0]["spid"]
                .as_i64()
                .expect("a session id");
            let kill = format!("KILL {idle} WITH STATUSONLY");
            let (error, text) = tool_text(&mcp.call(2, "query", json!({ "sql": kill })));
            assert!(error, "{text}");
            let report = format!(
                "-- error 6120 (severity 16, state 1, line 1): Status report cannot be obtained. \
                 Rollback operation for Process ID {idle} is not in progress.\n"
            );
            assert!(text.contains(&report), "{text}");
            drop(other);
            // The session still serves calls, with its wrapper back.
            let again = ok_document(&mcp.call(3, "query", json!({"sql": who, "format": "json"})));
            assert_eq!(again["connect_ms"], 0, "the same connection: {again}");
            assert_eq!(
                result_sets(&again)[0][0],
                before,
                "the same session, wrapped"
            );

            let (error, text) = tool_text(&mcp.call(
                4,
                "query",
                json!({"sql": "EXECUTE AS USER = N'dbo'; SELECT 1 AS one; REVERT;"}),
            ));
            assert!(error, "{text}");
            assert!(
                text.contains(
                    "-- blocked: line 1: EXECUTE AS leaves session state sqlh mcp's reset isn't \
                     known to clear; nothing was run. Run it with the sqlh CLI, whose session \
                     ends with the run"
                ),
                "{text}"
            );
        }
    }
}
