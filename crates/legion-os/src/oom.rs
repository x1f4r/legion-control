//! What the node has and its children must not inherit: a place among the last that Linux ends when
//! memory runs out, and many open files.

/// Open files for a node with many peers.
#[cfg(unix)]
const MANY_FILES: u64 = 65_536;
/// Open files for everything else, as after a login.
#[cfg(unix)]
const USUAL_FILES: u64 = 1024;

/// Gives this process the usual place in that order, which a child of the node does not inherit: the
/// node is kept as long as possible, and a call is not. Only Linux has such an order.
pub fn reset_score() {
    #[cfg(target_os = "linux")]
    {
        const SCORE: &str = "/proc/self/oom_score_adj";
        let now = std::fs::read_to_string(SCORE)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok());
        // Whoever is to be ended before others stays so.
        if now.is_some_and(|score| score < 0) {
            // Everybody may give up such a place, so this cannot fail where there is one.
            let _ = std::fs::write(SCORE, "0");
        }
    }
}

/// Lets this process have as many files open as a node with many peers needs: 65536, or as many as
/// the system allows. A limit that is higher already stays. Windows has none.
pub fn raise_open_files() {
    #[cfg(unix)]
    {
        let Some((soft, hard)) = open_files() else {
            return;
        };
        let most = hard.min(MANY_FILES);
        #[cfg(target_vendor = "apple")]
        // The hard limit says "infinite" there, and the system still takes no more than this.
        let most = most_of_one_process().map_or(most, |limit| most.min(limit));
        if soft < most {
            set_open_files(most, hard);
        }
    }
}

/// Gives this process the usual limit of 1024 open files again. Older programs close every number
/// up to the limit when they start, or break above 1024.
pub fn reset_open_files() {
    #[cfg(unix)]
    if let Some((soft, hard)) = open_files() {
        let usual = hard.min(USUAL_FILES);
        if soft != usual {
            set_open_files(usual, hard);
        }
    }
}

/// The soft and the hard limit.
#[cfg(unix)]
#[allow(unsafe_code)]
fn open_files() -> Option<(u64, u64)> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid place for the answer.
    let done = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) };
    #[allow(clippy::useless_conversion)] // 32 bits on some systems
    (done == 0).then(|| (u64::from(limit.rlim_cur), u64::from(limit.rlim_max)))
}

/// Changes the soft limit to a number between 0 and the hard one, which always works.
#[cfg(unix)]
#[allow(unsafe_code)]
fn set_open_files(soft: u64, hard: u64) {
    let limit = libc::rlimit {
        rlim_cur: soft as libc::rlim_t,
        rlim_max: hard as libc::rlim_t,
    };
    // SAFETY: `limit` lives until the call returns.
    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) };
}

/// What macOS allows one process, whatever its limit says.
#[cfg(target_vendor = "apple")]
#[allow(unsafe_code)]
fn most_of_one_process() -> Option<u64> {
    let mut most: libc::c_int = 0;
    let mut size = size_of::<libc::c_int>();
    // SAFETY: the name ends with a zero, and `most` has the size that is given.
    let done = unsafe {
        libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            (&raw mut most).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (done == 0).then(|| u64::try_from(most).ok()).flatten()
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::process::Command;

    use super::*;

    /// Runs the test `inner` of this module in a shell that set its limits with `limits` before.
    fn under(limits: &str, inner: &str) -> String {
        let out = Command::new("sh")
            .arg("-c")
            .arg(format!("{limits}; exec \"$0\" \"$@\""))
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", &format!("oom::tests::{inner}"), "--nocapture"])
            .env("LEGION_TEST_LIMITS", "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        text
    }

    /// Whether this is such a run. In the usual one these tests have nothing to do, since the limits
    /// of all the others would change with theirs.
    fn inside() -> bool {
        std::env::var_os("LEGION_TEST_LIMITS").is_some()
    }

    #[test]
    fn a_low_limit_of_open_files_is_raised_and_given_back() {
        under("ulimit -Sn 256", "raises_and_resets");
        // Both limits, so the hard one is all there is.
        let text = under("ulimit -n 256", "raises_and_resets");
        assert!(text.contains("raised to 256\n"), "{text}");
        let text = under("ulimit -n 2000", "raises_and_resets");
        assert!(text.contains("raised to 2000\n"), "{text}");
    }

    #[test]
    fn raises_and_resets() {
        if !inside() {
            return;
        }
        let (_, hard) = open_files().unwrap();
        raise_open_files();
        let (soft, still) = open_files().unwrap();
        #[cfg(not(target_vendor = "apple"))]
        let most = hard.min(65_536);
        #[cfg(target_vendor = "apple")]
        let most = hard.min(65_536).min(most_of_one_process().unwrap());
        assert_eq!((soft, still), (most, hard));
        println!("raised to {soft}");
        // As many as it says.
        let files: Vec<_> = std::iter::from_fn(|| std::fs::File::open("/dev/null").ok())
            .take(1500)
            .collect();
        assert!(files.len() >= 1500.min(usize::try_from(most).unwrap() - 64));
        drop(files);
        reset_open_files();
        assert_eq!(open_files().unwrap(), (hard.min(1024), hard));
    }

    #[test]
    fn a_limit_that_is_higher_already_stays() {
        // Only where the hard limit has room for it.
        let text = under(
            "ulimit -Sn 70000 2>/dev/null || ulimit -Sn 256",
            "raises_only",
        );
        assert!(text.contains("never lowered"), "{text}");
    }

    #[test]
    fn raises_only() {
        if !inside() {
            return;
        }
        let (before, _) = open_files().unwrap();
        raise_open_files();
        assert!(open_files().unwrap().0 >= before);
        println!("never lowered");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_place_among_the_last_is_given_up() {
        // Everybody may make his own place worse. Only root can make one that is better than usual,
        // so this shows the other half where the tests run as root.
        let text = under("echo 900 > /proc/self/oom_score_adj", "resets_the_score");
        assert!(text.contains("score 900\n"), "{text}");
        if nix::unistd::Uid::effective().is_root() {
            let text = under(
                "echo -900 > /proc/self/oom_score_adj 2>/dev/null || exit 0",
                "resets_the_score",
            );
            assert!(text.is_empty() || text.contains("score 0\n"), "{text}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn resets_the_score() {
        if !inside() {
            return;
        }
        reset_score();
        let score = std::fs::read_to_string("/proc/self/oom_score_adj").unwrap();
        println!("score {}", score.trim());
    }
}
