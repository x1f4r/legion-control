//! Runs the tests of a binary that has no standard harness.
//!
//! Such a binary also plays other parts: a connector, a supervisor, a child to be killed. Its
//! `main` looks for those first and otherwise calls [`main`] here with its tests.
//!
//! Every test runs in a process of its own, which is this binary started again. Nothing a test
//! leaves behind (its environment, open handles, a static) reaches the next one, and a test that
//! hangs is stopped and named. Several run at once, because these tests spend most of their time
//! waiting for the programs they start.
//!
//! With the `media` feature it also builds the picture and audio files tests need. Writing one
//! touches every pixel or byte, so this crate is optimised in every profile (see the root
//! `Cargo.toml`), and the encoders of `image`, which are generic, are to be called from here only.

#[cfg(feature = "media")]
pub mod audio;
#[cfg(feature = "media")]
pub mod pictures;

use std::env;
use std::fs::{self, File};
use std::io::{self, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// The first argument of a process started to run the one test named after it.
const RUN_ONE: &str = "--testkit-run";

/// How long one test may take before it counts as stuck. The slowest take about 30 seconds on a
/// busy Windows runner.
const LIMIT: Duration = Duration::from_secs(180);

/// `reply` as the line it is sent in. With pictures in it that is many MiB, and serde_json, which is
/// generic too, looks at every byte in code compiled where it is called.
#[cfg(feature = "media")]
pub fn reply_line(reply: &serde_json::Value) -> String {
    serde_json::to_string(reply).unwrap_or_default()
}

/// Whether there is an `ffmpeg` for the tests that need one, which check nothing without it. CI sets
/// `LEGION_REQUIRE_FFMPEG` where it installs one, so that they cannot pass that way there.
///
/// # Panics
///
/// When there is none although `LEGION_REQUIRE_FFMPEG` is set.
#[must_use]
pub fn has_ffmpeg() -> bool {
    let found = Command::new("ffmpeg")
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    let required = env::var_os("LEGION_REQUIRE_FFMPEG").is_some_and(|value| !value.is_empty());
    assert!(
        found || !required,
        "LEGION_REQUIRE_FFMPEG is set, but ffmpeg does not run"
    );
    found
}

/// Runs `tests` as the arguments `cargo test` passes ask for. `run` runs the body of one.
pub fn main<T: Sync>(tests: &[(&'static str, T)], run: impl Fn(&T)) -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if let [flag, name] = args.as_slice()
        && flag == RUN_ONE
    {
        let Some((_, test)) = tests.iter().find(|(known, _)| known == name) else {
            eprintln!("error: no test called {name}");
            return ExitCode::from(101);
        };
        // The panic message is already on stderr; the parent shows it with the verdict.
        return match catch_unwind(AssertUnwindSafe(|| run(test))) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::from(101),
        };
    }
    let options = match Options::parse(args) {
        Ok(options) => options,
        Err(problem) => {
            eprintln!("error: {problem}");
            return ExitCode::from(101);
        }
    };
    let names: Vec<&str> = tests
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| options.runs(name))
        .collect();
    if options.list {
        for name in &names {
            println!("{name}: test");
        }
        println!("\n{} tests, 0 benchmarks", names.len());
        return ExitCode::SUCCESS;
    }
    let started = Instant::now();
    println!("\nrunning {} tests", names.len());
    let failed = run_all(&names, &options, LIMIT, |name| {
        let mut command = Command::new(env::current_exe()?);
        command.args([RUN_ONE, name]);
        Ok(command)
    });
    println!(
        "\ntest result: {}. {} passed; {} failed; finished in {:.2}s",
        if failed.is_empty() { "ok" } else { "FAILED" },
        names.len() - failed.len(),
        failed.len(),
        started.elapsed().as_secs_f64()
    );
    if failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        println!("failures: {}", failed.join(", "));
        ExitCode::FAILURE
    }
}

/// Runs every named test and returns those that failed, in the order given.
fn run_all<'a>(
    names: &[&'a str],
    options: &Options,
    limit: Duration,
    command: impl Fn(&str) -> io::Result<Command> + Sync,
) -> Vec<&'a str> {
    let next = AtomicUsize::new(0);
    let failed = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..options.threads().min(names.len()) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(name) = names.get(index) else {
                        break;
                    };
                    let started = Instant::now();
                    let problem = run_one(name, index, options, limit, &command);
                    let took = started.elapsed().as_secs_f64();
                    // One write, so that lines of tests that end together stay whole.
                    let report = match &problem {
                        None => format!("test {name} ... ok ({took:.2}s)\n"),
                        Some(output) => {
                            format!("test {name} ... FAILED ({took:.2}s)\n{}\n", output.trim())
                        }
                    };
                    let _ = io::stdout().lock().write_all(report.as_bytes());
                    if problem.is_some()
                        && let Ok(mut failed) = failed.lock()
                    {
                        failed.push(index);
                    }
                }
            });
        }
    });
    let mut failed = failed.into_inner().unwrap_or_default();
    failed.sort_unstable();
    failed.into_iter().map(|index| names[index]).collect()
}

/// Runs one test in its own process. `None` when it passed, else what it printed.
fn run_one(
    name: &str,
    index: usize,
    options: &Options,
    limit: Duration,
    command: impl Fn(&str) -> io::Result<Command>,
) -> Option<String> {
    let captured = (!options.nocapture).then(|| Captured::new(index));
    let outcome = command(name).and_then(|mut command| {
        command.stdin(Stdio::null());
        if let Some(captured) = &captured {
            // A file, not a pipe: a program the test left running keeps a pipe open, and reading
            // it would wait for that program instead of the test.
            let file = File::create(&captured.0)?;
            command.stdout(file.try_clone()?).stderr(file);
        }
        wait(&mut command.spawn()?, limit)
    });
    let ending = match outcome {
        Ok(Some(status)) if status.success() => return None,
        Ok(Some(status)) => status.to_string(),
        Ok(None) => format!("stopped after {} seconds", limit.as_secs()),
        Err(error) => format!("could not run: {error}"),
    };
    let printed = captured.map(|captured| captured.read()).unwrap_or_default();
    Some(format!("{printed}\n{name}: {ending}"))
}

/// Waits for `child`, or stops it after `limit` and returns `None`.
fn wait(child: &mut Child, limit: Duration) -> io::Result<Option<ExitStatus>> {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if started.elapsed() >= limit {
            child.kill()?;
            child.wait()?;
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// The file one test's output goes to, removed again when the test is over.
struct Captured(PathBuf);

impl Captured {
    fn new(index: usize) -> Captured {
        let name = format!("legion-testkit-{}-{index}.log", std::process::id());
        Captured(env::temp_dir().join(name))
    }

    fn read(&self) -> String {
        fs::read(&self.0)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default()
    }
}

impl Drop for Captured {
    fn drop(&mut self) {
        // A program the test left running can still hold it on Windows; then it stays in temp.
        let _ = fs::remove_file(&self.0);
    }
}

/// What the arguments a test binary is given ask for, as libtest reads them.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Name the tests instead of running them.
    pub list: bool,
    /// Only tests whose name contains one of these, or equals one with `exact`.
    pub filters: Vec<String>,
    /// Leave out tests whose name contains one of these.
    pub skip: Vec<String>,
    /// Filters must match a whole name.
    pub exact: bool,
    /// Only ignored tests were asked for, and none of these is.
    pub only_ignored: bool,
    /// Let the tests write to the terminal as they run.
    pub nocapture: bool,
    /// How many tests run at once.
    pub test_threads: Option<usize>,
}

impl Options {
    /// Reads libtest's arguments. Options that change only how results are shown are accepted and
    /// have no effect; one this runner does not know is an error, so a misread never passes as a
    /// run of no tests.
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Options, String> {
        const SHOWN: [&str; 8] = [
            "--show-output",
            "-q",
            "--quiet",
            "--include-ignored",
            "--report-time",
            "--ensure-time",
            "--test",
            "--shuffle",
        ];
        const WITH_VALUE: [&str; 5] = ["--format", "--logfile", "--color", "-Z", "--shuffle-seed"];
        let mut options = Options::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let (flag, inline) = match arg.split_once('=') {
                Some((flag, value)) if arg.starts_with("--") => {
                    (flag.to_owned(), Some(value.to_owned()))
                }
                _ => (arg.clone(), None),
            };
            let mut value = || {
                inline
                    .clone()
                    .or_else(|| args.next())
                    .ok_or(format!("{flag} needs a value"))
            };
            match flag.as_str() {
                "--list" => options.list = true,
                "--exact" => options.exact = true,
                "--ignored" => options.only_ignored = true,
                "--nocapture" | "--no-capture" => options.nocapture = true,
                "--skip" => options.skip.push(value()?),
                "--test-threads" => options.test_threads = Some(threads(&value()?)?),
                flag if SHOWN.contains(&flag) => {}
                flag if WITH_VALUE.contains(&flag) => drop(value()?),
                flag if flag.starts_with('-') => return Err(format!("unknown option {flag}")),
                _ => options.filters.push(arg),
            }
        }
        if options.test_threads.is_none()
            && let Some(asked) = env::var_os("RUST_TEST_THREADS")
        {
            options.test_threads = Some(threads(&asked.to_string_lossy())?);
        }
        Ok(options)
    }

    /// Whether the test called `name` is to run.
    pub fn runs(&self, name: &str) -> bool {
        let matches = |filter: &String| {
            if self.exact {
                name == filter
            } else {
                name.contains(filter.as_str())
            }
        };
        !self.only_ignored
            && (self.filters.is_empty() || self.filters.iter().any(matches))
            && !self.skip.iter().any(|skip| name.contains(skip.as_str()))
    }

    /// Twice the processors unless told otherwise, since most of these tests wait.
    fn threads(&self) -> usize {
        self.test_threads.unwrap_or_else(|| {
            let processors = thread::available_parallelism().map_or(2, |count| count.get());
            (2 * processors).clamp(4, 16)
        })
    }
}

fn threads(value: &str) -> Result<usize, String> {
    match value.parse() {
        Ok(count) if count > 0 => Ok(count),
        _ => Err(format!("the number of test threads cannot be {value}")),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    /// Runs the ignored tests below, named by their last word, as `main` would run its own.
    fn failed(names: &[&'static str], limit: Duration) -> Vec<&'static str> {
        run_all(names, &Options::default(), limit, helper)
            .into_iter()
            .collect()
    }

    fn helper(name: &str) -> io::Result<Command> {
        let mut command = Command::new(env::current_exe()?);
        command.args(["--ignored", "--exact", &format!("tests::plays_{name}")]);
        Ok(command)
    }

    #[test]
    #[ignore = "played by the tests that start it"]
    fn plays_passing() {}

    #[test]
    #[ignore = "played by the tests that start it"]
    fn plays_failing() {
        panic!("what went wrong");
    }

    #[test]
    #[ignore = "played by the tests that start it"]
    fn plays_stuck() {
        thread::sleep(Duration::from_secs(120));
    }

    #[test]
    fn failures_are_named_in_order_whatever_ends_first() {
        let names = ["failing", "passing", "failing", "passing", "passing"];
        assert_eq!(failed(&names, LIMIT), ["failing", "failing"]);
        assert!(failed(&[], LIMIT).is_empty());
    }

    #[test]
    fn a_failure_shows_what_the_test_printed_and_how_it_ended() {
        let output = run_one("failing", 100, &Options::default(), LIMIT, helper).unwrap();
        assert!(output.contains("what went wrong"), "{output}");
        assert!(output.contains("101"), "{output}");
        assert!(run_one("passing", 101, &Options::default(), LIMIT, helper).is_none());
    }

    #[test]
    fn a_stuck_test_is_stopped_and_named() {
        let started = Instant::now();
        let limit = Duration::from_secs(2);
        let output = run_one("stuck", 102, &Options::default(), limit, helper).unwrap();
        assert!(
            output.contains("stuck: stopped after 2 seconds"),
            "{output}"
        );
        assert!(started.elapsed() < Duration::from_secs(60));
    }

    #[test]
    fn a_test_that_cannot_start_fails() {
        let gone = |_: &str| Ok(Command::new("legion-testkit-no-such-program"));
        let output = run_one("gone", 103, &Options::default(), LIMIT, gone).unwrap();
        assert!(output.contains("could not run"), "{output}");
    }

    #[test]
    fn thread_counts_are_read_and_checked() {
        let parse = |args: &[&str]| Options::parse(args.iter().map(|arg| (*arg).to_owned()));
        assert_eq!(parse(&["--test-threads=3"]).unwrap().threads(), 3);
        assert_eq!(parse(&["--test-threads", "1"]).unwrap().threads(), 1);
        for wrong in ["0", "-1", "many"] {
            assert!(parse(&["--test-threads", wrong]).is_err(), "{wrong}");
        }
        assert!(parse(&["--test-threads"]).is_err());
    }
}
