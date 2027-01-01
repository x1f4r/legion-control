# Contributing

Legion is a Rust workspace (`crates/`), a static web interface (`apps/ui/`), Linux packaging
(`packaging/`), and supporting scripts and tests (`scripts/`, `tests/`). This is what a change is
held to before it is merged.

## Checks

    ./scripts/check.sh scripts   # JS syntax, invisible characters, script tests, UI unit tests, private data
    ./scripts/check.sh rust      # cargo fmt, cargo clippy, cargo test, generated tool reference check

`./scripts/check.sh` with no argument runs both legs. CI runs the same legs on Linux, macOS, and
Windows, except that one Linux runner formats and lints the code of all three (`./scripts/check.sh
clippy`, which works anywhere), together with:

- each changed crate on its own, and the transfer suites with the features that are off by default;
- ShellCheck (`shellcheck -S warning` on every tracked `*.sh` file) and PSScriptAnalyzer (`./scripts/check-powershell.ps1` on every tracked `*.ps1` file);
- headless browser end-to-end UI tests (`node --test apps/ui/test/browser.test.mjs`);
- real-SSH end-to-end tests (`.github/workflows/legion-e2e.yml`) on Linux, macOS, and Windows;
- Linux `.deb` and Arch `PKGBUILD` container verification (`.github/workflows/legion-packages.yml`).

A pull request starts from what the last run on main built, compiles what it changed, and leaves out
the test programs that have passed before, on main or on an earlier push, and came out byte for byte
the same (`scripts/check-rust-tests.mjs`). It also leaves out the jobs it cannot affect, and those that
passed on an earlier push and that no file changed since concerns (`scripts/ci-plan.mjs`). Main compiles
all of Legion itself again and runs all of its tests. A pull request from a fork does too.

The summary of a run says of each job why it runs or not. To try everything before a merge, start the
workflow by hand on the branch: such a run leaves nothing out and packs as it ships, like the weekly
one. What to look at when CI does something odd:

- it left out a job it should have run: the rules are in `checksJobs` and `appJobs` of
  `scripts/ci-plan.mjs`, one line for each job, and `tests/ci-plan.test.mjs` has an example of each;
- it did not compile a change: `scripts/ci-snapshot.mjs` dates the files for Cargo. Deleting the
  `rust-snapshot-` caches makes the next run start from nothing;
- it did not run a test program again: the list and the run that passed it are in the log of the Rust
  job. The records are the `rust-passed-` caches;
- a job was cancelled because GitHub had no machine: `.github/workflows/rerun-lost.yml` starts it again,
  unless the pull request has a newer commit by then.

When you add or change a built-in tool or its schema, regenerate the tool reference before
committing:

    cargo build -p legion-cli
    node scripts/legion-tools-doc.mjs

## The repository is public

Write placeholders, never values from a real machine or network:

- user `me`, and homes `/home/me`, `/Users/me` and `C:\Users\me`;
- machines `tower`, `pi`, `nas`, `laptop`, `old-box`, `studio`, `shed` and `tv`;
- host names `desk-tower.local`, `*.example` and `*.example.net`;
- addresses from 192.0.2.0/24, 198.51.100.0/24, 100.64.0.0/10 and 2001:db8::/32, and for networks
  a test has to place, 10.0.0.0/24 and 192.168.1.0/24, 192.168.10.0/24 and 192.168.50.0/24;
- hardware addresses `02:00:00:00:00:01` to `02:00:00:00:00:09`.

`node scripts/check-private-data.mjs` refuses the rest, and also checks private terms from
`LEGION_PRIVATE_TERMS` or `~/.legion-control/private/terms.txt` when configured.

Write a zero-width, bidirectional or byte order mark character as an escape, never as the
character: a reader cannot see it, and `node scripts/check-invisible.mjs` refuses it.

## Commits

One change per commit. The subject is an imperative sentence in sentence case that says what the
change does, such as "Skip a kept revision peer intake refuses when choosing a merge base". A short
body, when the reason is not obvious, says why. Tests come with the change they test. A message
is as public as a file: before pushing, `node scripts/check-private-data.mjs --commits
origin/main..HEAD` reads the messages of the branch's commits.

## Security problems

Report security issues privately through a GitHub security advisory on this repository rather than
opening a public issue.
