//! What every system has to do alike, and below it what only one of them has.

use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Instant;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::{sleep, timeout};

use super::*;

/// Tells `the_other_program` where to connect, and what to do there.
const PLACE: &str = "LEGION_TEST_SOCKET";
const WHAT: &str = "LEGION_TEST_SOCKET_DO";

const SOON: Duration = Duration::from_secs(20);

/// Runs one test of this module in a process of its own.
fn another_program(test: &str, place: &Path, what: &str) -> Command {
    // Another account may not get to where the file lies, and on Linux needs not to.
    let program = if cfg!(target_os = "linux") {
        "/proc/self/exe".into()
    } else {
        std::env::current_exe().unwrap()
    };
    let mut command = Command::new(program);
    command
        .args(["--exact", &format!("ipc::tests::{test}"), "--nocapture"])
        .env(PLACE, place)
        .env(WHAT, what)
        .stdin(Stdio::null());
    command
}

async fn soon<T>(what: &str, work: impl Future<Output = T>) -> T {
    timeout(SOON, work)
        .await
        .unwrap_or_else(|_| panic!("{what} takes too long"))
}

/// Sends everything back that each program sends, until it leaves.
fn echo(listener: LocalListener) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let (mut reader, mut writer) = stream.split();
                let mut buffer = vec![0; 16 * 1024];
                while let Ok(count @ 1..) = reader.read(&mut buffer).await {
                    if writer.write_all(&buffer[..count]).await.is_err() {
                        break;
                    }
                }
            });
        }
    })
}

/// Connects, sends a few bytes and gets them back.
async fn ask(place: &Path) -> io::Result<LocalStream> {
    let stream = LocalStream::connect(place).await?;
    Ok(stream)
}

async fn answered(stream: LocalStream, text: &[u8]) -> Vec<u8> {
    let (mut reader, mut writer) = stream.split();
    writer.write_all(text).await.unwrap();
    writer.flush().await.unwrap();
    let mut back = vec![0; text.len()];
    reader.read_exact(&mut back).await.unwrap();
    back
}

/// The other side of the tests that need a second process.
#[tokio::test]
async fn the_other_program() {
    let Some(place) = std::env::var_os(PLACE) else {
        return;
    };
    let stream = LocalStream::connect(Path::new(&place)).await.unwrap();
    let (mut reader, mut writer) = stream.split();
    match std::env::var(WHAT).unwrap().as_str() {
        "talk" => {
            writer.write_all(b"hello").await.unwrap();
            let mut answer = [0; 5];
            reader.read_exact(&mut answer).await.unwrap();
            assert_eq!(&answer, b"HELLO");
        }
        "last words" => {
            writer.write_all(&last_words()).await.unwrap();
            writer.shutdown().await.unwrap();
            // Without giving anything back to the system in an orderly way.
            std::process::exit(0);
        }
        "a word" => {
            writer.write_all(b"a word").await.unwrap();
            writer.shutdown().await.unwrap();
            std::process::exit(0);
        }
        other => panic!("{other}"),
    }
}

/// More than any system keeps for a socket.
fn last_words() -> Vec<u8> {
    (0..700_000u32)
        .flat_map(|n| (n as u16).to_le_bytes())
        .collect()
}

#[tokio::test]
async fn two_programs_talk() {
    let home = tempfile::tempdir().unwrap();
    let place = home.path().join("node").join("node.sock");
    let listener = LocalListener::bind(&place).unwrap();
    let mut child = another_program("the_other_program", &place, "talk")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let (stream, peer) = soon("the other program", listener.accept()).await.unwrap();
    assert_eq!(peer.pid, Some(child.id()));
    #[cfg(unix)]
    assert!(!peer.elevated);
    #[cfg(windows)]
    assert_eq!(peer.elevated, crate::user::is_privileged());
    let (mut reader, mut writer) = stream.split();
    let mut asked = [0; 5];
    reader.read_exact(&mut asked).await.unwrap();
    assert_eq!(&asked, b"hello");
    writer.write_all(b"HELLO").await.unwrap();
    // It leaves, and that is the end of the connection.
    let end = soon("its end", reader.read(&mut asked)).await;
    assert!(matches!(end, Ok(0) | Err(_)), "{end:?}");
    assert!(child.wait().unwrap().success());
}

#[tokio::test]
async fn the_last_words_of_a_program_arrive() {
    let home = tempfile::tempdir().unwrap();
    let place = home.path().join("sock");
    let listener = LocalListener::bind(&place).unwrap();
    let mut child = another_program("the_other_program", &place, "last words")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let (stream, _) = soon("the other program", listener.accept()).await.unwrap();
    let (mut reader, _writer) = stream.split();
    // It has to wait for us and may only leave when the system has all of it.
    sleep(Duration::from_millis(200)).await;
    let mut all = Vec::new();
    soon("its words", reader.read_to_end(&mut all))
        .await
        .unwrap();
    assert!(all == last_words(), "{} bytes came", all.len());
    assert!(child.wait().unwrap().success());
}

#[tokio::test]
async fn a_program_that_left_before_it_was_let_in_is_still_heard() {
    let home = tempfile::tempdir().unwrap();
    let place = home.path().join("sock");
    let listener = LocalListener::bind(&place).unwrap();
    for _ in 0..5 {
        let mut programs: Vec<_> = (0..3)
            .map(|_| {
                another_program("the_other_program", &place, "a word")
                    .stdout(Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        // What it says fits into the system, so it waits for nobody.
        for program in &mut programs {
            assert!(program.wait().unwrap().success());
        }
        for _ in &programs {
            let (stream, _) = soon("a program", listener.accept()).await.unwrap();
            let (mut reader, _writer) = stream.split();
            let mut all = Vec::new();
            soon("its word", reader.read_to_end(&mut all))
                .await
                .unwrap();
            assert_eq!(all, b"a word");
        }
    }
}

#[tokio::test]
async fn a_listener_without_room_is_busy_and_not_gone() {
    let home = tempfile::tempdir().unwrap();
    let place = home.path().join("sock");
    let listener = LocalListener::bind(&place).unwrap();
    // Windows has room for a few anyway.
    #[cfg(unix)]
    unix::let_few_wait(&listener);
    let mut waiting = Vec::new();
    let error = loop {
        match soon("a connect", ask(&place)).await {
            Ok(stream) => waiting.push(stream),
            Err(error) => break error,
        }
        assert!(waiting.len() < 50, "there is no end of room");
    };
    assert_eq!(error.kind(), io::ErrorKind::ResourceBusy, "{error}");
    assert!(!waiting.is_empty());
    // And one that comes now waits until there is room again.
    tokio::spawn(async move {
        sleep(Duration::from_millis(300)).await;
        drop(waiting);
        echo(listener).await
    });
    let stream = ask(&place).await.unwrap();
    assert_eq!(answered(stream, b"room").await, b"room");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_thousand_programs_at_once() {
    const ALL: usize = 1000;
    // Both ends of each are in this process.
    crate::oom::raise_open_files();
    let home = tempfile::tempdir().unwrap();
    let place = Arc::new(home.path().join("node.sock"));
    let server = echo(LocalListener::bind(&place).unwrap());
    let together = Arc::new(tokio::sync::Barrier::new(ALL));
    let mut all = tokio::task::JoinSet::new();
    for number in 0..ALL {
        let (place, together) = (Arc::clone(&place), Arc::clone(&together));
        all.spawn(async move {
            let stream = ask(&place).await.unwrap();
            let (mut reader, mut writer) = stream.split();
            let text = (number as u64).to_le_bytes();
            writer.write_all(&text).await.unwrap();
            let mut back = [0; 8];
            reader.read_exact(&mut back).await.unwrap();
            assert_eq!(back, text);
            // All of them are open at the same time.
            together.wait().await;
        });
    }
    timeout(Duration::from_secs(60), async {
        while let Some(done) = all.join_next().await {
            done.unwrap();
        }
    })
    .await
    .expect("all of them in a minute");
    server.abort();
}

#[tokio::test]
async fn a_shutdown_only_flushes() {
    let home = tempfile::tempdir().unwrap();
    let place = home.path().join("sock");
    let listener = LocalListener::bind(&place).unwrap();
    let near = async {
        let (reader, mut writer) = ask(&place).await.unwrap().split();
        writer.write_all(b"all of it").await.unwrap();
        writer.shutdown().await.unwrap();
        drop(writer);
        reader
    };
    let (mut near, far) = tokio::join!(near, listener.accept());
    let (mut reader, mut writer) = far.unwrap().0.split();
    let mut asked = [0; 9];
    reader.read_exact(&mut asked).await.unwrap();
    assert_eq!(&asked, b"all of it");
    // The other direction is neither ended nor cut by that.
    let mut more = [0; 1];
    let silent = timeout(Duration::from_millis(200), reader.read(&mut more)).await;
    assert!(silent.is_err(), "{silent:?}");
    writer.write_all(b"the answer").await.unwrap();
    writer.flush().await.unwrap();
    let mut answer = [0; 10];
    near.read_exact(&mut answer).await.unwrap();
    assert_eq!(&answer, b"the answer");
    // Only when both halves are gone.
    drop(near);
    let end = soon("the end", reader.read(&mut more)).await;
    assert!(matches!(end, Ok(0) | Err(_)), "{end:?}");
}

#[tokio::test]
async fn a_program_that_left_is_noticed_behind_what_it_sent() {
    let home = tempfile::tempdir().unwrap();
    let place = home.path().join("sock");
    let listener = LocalListener::bind(&place).unwrap();
    let near = async {
        let (reader, mut writer) = ask(&place).await.unwrap().split();
        writer.write_all(&[7; 5000]).await.unwrap();
        writer.flush().await.unwrap();
        (reader, writer)
    };
    let (near, far) = tokio::join!(near, listener.accept());
    let far = far.unwrap().0;
    let gone = far.gone();
    let (mut reader, writer) = far.split();
    // One byte of many, so that the rest waits.
    assert_eq!(reader.read_u8().await.unwrap(), 7);
    tokio::pin!(gone);
    let early = timeout(Duration::from_millis(300), &mut gone).await;
    assert!(early.is_err(), "it is still there");
    drop(near);
    soon("its end", gone).await;
    // And nothing of what it sent is lost by that.
    let mut rest = Vec::new();
    let _ = reader.read_to_end(&mut rest).await;
    assert_eq!(rest.len(), 4999);
    drop((reader, writer));

    // The wait does not keep a connection open.
    let near = async { ask(&place).await.unwrap() };
    let far = async {
        let (mut reader, _writer) = listener.accept().await.unwrap().0.split();
        reader.read(&mut [0; 1]).await
    };
    let near = async {
        let near = near.await;
        let gone = near.gone();
        let (_, mut writer) = near.split();
        // Windows hands it out with its first byte.
        writer.write_all(b"x").await.unwrap();
        writer.flush().await.unwrap();
        drop(writer);
        gone.await;
    };
    let ((), read) = soon("both", async { tokio::join!(near, far) }).await;
    assert!(read.is_ok());
}

#[tokio::test]
async fn a_dead_socket_is_replaced_and_a_living_one_is_not() {
    let home = tempfile::tempdir().unwrap();
    let place = home.path().join("sock");
    let error = ask(&place).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
    assert!(!somebody_listens(&place));

    let first = LocalListener::bind(&place).unwrap();
    assert!(somebody_listens(&place));
    let error = LocalListener::bind(&place).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AddrInUse, "{error}");
    assert!(error.to_string().contains("already listens"), "{error}");
    // The attempt changed nothing.
    let server = echo(first);
    let stream = ask(&place).await.unwrap();
    assert_eq!(answered(stream, b"still here").await, b"still here");
    server.abort();
    let _ = server.await;

    // Its program died: refused, which is not the same as never there. With macOS a program that
    // another test is starting may still have a copy of the socket.
    assert!(!somebody_listens(&place));
    let error = soon("the end of the socket", async {
        loop {
            match ask(&place).await {
                Ok(_) => sleep(Duration::from_millis(5)).await,
                Err(error) => break error,
            }
        }
    })
    .await;
    assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused, "{error}");
    let second = LocalListener::bind(&place).unwrap();
    let server = echo(second);
    let stream = ask(&place).await.unwrap();
    assert_eq!(answered(stream, b"again").await, b"again");
    server.abort();
    let _ = server.await;

    // One that ends for good takes it away.
    LocalListener::bind(&place).unwrap().remove();
    let error = ask(&place).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_never_looks_like_no_socket() {
    let home = tempfile::tempdir().unwrap();
    let place = home.path().join("sock");
    drop(LocalListener::bind(&place).unwrap());
    let asking = {
        let place = place.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let (mut refused, mut open) = (0, 0);
            while started.elapsed() < Duration::from_secs(1) {
                match ask(&place).await {
                    Ok(_) => open += 1,
                    Err(error) => {
                        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused, "{error}");
                        refused += 1;
                    }
                }
                tokio::task::yield_now().await;
            }
            (refused, open)
        })
    };
    while !asking.is_finished() {
        let listener = LocalListener::bind(&place).unwrap();
        let _ = timeout(Duration::from_millis(3), async {
            loop {
                let _ = listener.accept().await;
            }
        })
        .await;
    }
    let (refused, open) = asking.await.unwrap();
    assert!(open > 0, "{refused} refused and none open");
}

#[tokio::test]
async fn a_long_path_works() {
    let home = tempfile::tempdir().unwrap();
    let mut folder = home.path().canonicalize().unwrap();
    while folder.as_os_str().len() < 180 - 4 {
        let left = 180 - 4 - folder.as_os_str().len();
        folder.push("x".repeat(left.saturating_sub(1).clamp(1, 40)));
    }
    let place = folder.join("sock");
    assert!(place.as_os_str().len() >= 180, "{}", place.display());
    let listener = LocalListener::bind(&place).unwrap();
    #[cfg(unix)]
    let socket = {
        let socket = listener.files[0].clone();
        let uid = crate::user::effective_uid().unwrap();
        assert_eq!(
            socket.parent().unwrap(),
            Path::new(&format!("/tmp/legion-{uid}"))
        );
        let name = socket.file_name().unwrap().to_str().unwrap();
        assert_eq!(name.len(), 16 + ".sock".len());
        socket
    };
    let server = echo(listener);
    let stream = ask(&place).await.unwrap();
    assert_eq!(answered(stream, b"far down").await, b"far down");
    assert!(somebody_listens(&place));
    server.abort();
    let _ = server.await;
    LocalListener::bind(&place).unwrap().remove();
    #[cfg(unix)]
    assert!(!socket.exists());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_open_and_an_answer_take_less_than_half_a_millisecond() {
    let home = tempfile::tempdir().unwrap();
    let place = home.path().join("sock");
    let _server = echo(LocalListener::bind(&place).unwrap());
    let mut times = Vec::new();
    for _ in 0..500 {
        let started = Instant::now();
        let stream = ask(&place).await.unwrap();
        answered(stream, b"a key").await;
        times.push(started.elapsed());
    }
    times.sort_unstable();
    println!("middle {:?}, fastest {:?}", times[250], times[0]);
    // Other tests run beside this one, so the slow half says nothing about the socket.
    assert!(times[125] < Duration::from_micros(500), "{:?}", times[125]);
}

#[cfg(unix)]
mod unix {
    use std::fs;
    #[cfg(target_os = "linux")]
    use std::os::fd::AsFd;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::net::UnixListener as Plain;

    use super::*;

    /// Makes the queue of this listener as short as the system allows.
    #[allow(unsafe_code)]
    pub(super) fn let_few_wait(listener: &LocalListener) {
        // SAFETY: takes numbers only, and the socket is open.
        let done = unsafe { libc::listen(listener.inner.socket.as_raw_fd(), 1) };
        assert_eq!(done, 0, "{}", io::Error::last_os_error());
    }

    /// A program that is being started has a copy of every socket until it runs.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_copy_of_a_closed_socket_takes_nobody() {
        let home = tempfile::tempdir().unwrap();
        let place = home.path().join("sock");
        let listener = LocalListener::bind(&place).unwrap();
        let copy = listener.inner.socket.as_fd().try_clone_to_owned().unwrap();
        ask(&place).await.unwrap();
        drop(listener);
        let error = ask(&place).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused, "{error}");
        drop(copy);
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[tokio::test]
    async fn folder_and_socket_are_private() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("state").join("node");
        fs::create_dir_all(&folder).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        let place = folder.join("node.sock");
        let _listener = LocalListener::bind(&place).unwrap();
        assert_eq!(mode(&folder), 0o700);
        assert_eq!(mode(&place), 0o600);
        assert_eq!(mode(&lock_file(&place)), 0o600);
        // Nothing is left of how it was made.
        let names: Vec<_> = fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
    }

    #[tokio::test]
    async fn a_shared_folder_and_a_file_in_the_way_are_left_alone() {
        let home = tempfile::tempdir().unwrap();
        let shared = home.path().join("tmp");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o1777)).unwrap();
        let error = LocalListener::bind(&shared.join("sock")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
        assert_eq!(mode(&shared), 0o1777);
        assert_eq!(fs::read_dir(&shared).unwrap().count(), 0);

        let folder = home.path().join("own");
        fs::create_dir(&folder).unwrap();
        let place = folder.join("sock");
        fs::write(&place, "a letter").unwrap();
        let error = LocalListener::bind(&place).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
        assert_eq!(fs::read(&place).unwrap(), b"a letter");
        // A link is no socket either, even if it leads to one.
        fs::remove_file(&place).unwrap();
        let _other = Plain::bind(folder.join("other")).unwrap();
        symlink(folder.join("other"), &place).unwrap();
        let error = LocalListener::bind(&place).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
    }

    #[tokio::test]
    async fn two_ways_to_a_folder_lead_to_one_socket() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("y".repeat(150));
        fs::create_dir(&folder).unwrap();
        let short = home.path().join("s");
        symlink(&folder, &short).unwrap();
        // The one is too long for a socket, and the other is not.
        let server = echo(LocalListener::bind(&short.join("sock")).unwrap());
        let stream = ask(&folder.join("sock")).await.unwrap();
        assert_eq!(answered(stream, b"same").await, b"same");
        let error = LocalListener::bind(&folder.join("sock")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse, "{error}");

        // It does not lie in `home`, so nothing else takes it away.
        server.abort();
        let _ = server.await;
        let listener = LocalListener::bind(&folder.join("sock")).unwrap();
        let socket = listener.files[0].clone();
        assert!(socket.exists());
        listener.remove();
        assert!(!socket.exists());
    }

    /// Only root can be somebody else. Everybody may be root of a namespace, if the system lets him
    /// have the other accounts in it as well.
    mod other_account {
        use std::io::Read as _;
        use std::os::unix::fs::chown;
        use std::os::unix::process::CommandExt;

        use super::*;

        const OTHER: u32 = 65534;

        /// Whether this is root. If not, the test `name` runs again as one, where that is possible.
        fn root(name: &str) -> bool {
            if nix::unistd::Uid::effective().is_root() {
                return true;
            }
            let works = |more: &[&str]| {
                Command::new("unshare")
                    .args(["--user", "--map-root-user"])
                    .args(more)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|status| status.success())
            };
            // First without the other accounts: where no namespace is allowed, some versions leave a
            // helper for those behind, which waits for ever.
            let other = OTHER.to_string();
            if !cfg!(target_os = "linux")
                || !works(&["true"])
                || !works(&["--map-auto", "setpriv", "--reuid", &other, "true"])
            {
                eprintln!("not tested: nobody here may start a program as another account");
                return false;
            }
            let out = Command::new("unshare")
                .args(["--user", "--map-root-user", "--map-auto"])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", "--nocapture"])
                .arg(format!("ipc::tests::unix::other_account::{name}"))
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            let errors = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{text}{errors}");
            assert!(text.contains("1 passed"), "{text}");
            false
        }

        /// A folder that every account may enter.
        fn open_folder() -> tempfile::TempDir {
            let home = tempfile::tempdir_in("/tmp").unwrap();
            fs::set_permissions(home.path(), fs::Permissions::from_mode(0o755)).unwrap();
            home
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn is_not_let_in() {
            if !root("is_not_let_in") {
                return;
            }
            let home = open_folder();
            let place = home.path().join("node").join("sock");
            let listener = LocalListener::bind(&place).unwrap();
            let try_it = |what: &str| {
                another_program("unix::other_account::a_stranger", &place, what)
                    .uid(OTHER)
                    .gid(OTHER)
                    .output()
                    .unwrap()
            };
            let out = try_it("closed");
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && text.contains("denied"), "{text}");

            // With the folder and the socket open to all, as if somebody had changed them, only the
            // look at the account is left.
            let folder = place.parent().unwrap();
            fs::set_permissions(folder, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&place, fs::Permissions::from_mode(0o666)).unwrap();
            let accepted = tokio::spawn(async move { listener.accept().await.map(|_| ()) });
            let out = tokio::task::block_in_place(|| try_it("open"));
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && text.contains("hung up"), "{text}");
            assert!(!accepted.is_finished(), "a stranger was handed out");
            accepted.abort();
        }

        /// The program of the other account.
        #[tokio::test]
        async fn a_stranger() {
            let Some(place) = std::env::var_os(PLACE) else {
                return;
            };
            let error = ask(Path::new(&place)).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
            println!("denied");
            if std::env::var(WHAT).unwrap() == "open" {
                // Past our own look at who listens there.
                let mut plain = std::os::unix::net::UnixStream::connect(&place).unwrap();
                plain.set_read_timeout(Some(SOON)).unwrap();
                let end = plain.read(&mut [0; 1]);
                assert!(matches!(end, Ok(0)), "{end:?}");
                println!("hung up");
            }
        }

        #[tokio::test]
        async fn gets_nothing_from_us() {
            if !root("gets_nothing_from_us") {
                return;
            }
            let home = open_folder();
            let place = home.path().join("sock");
            let trap = Plain::bind(&place).unwrap();
            chown(&place, Some(OTHER), Some(OTHER)).unwrap();
            // The socket tells who opened it, so it has to be opened by the other one.
            drop(trap);
            fs::remove_file(&place).unwrap();
            chown(home.path(), Some(OTHER), Some(OTHER)).unwrap();
            let mut child = another_program("unix::other_account::a_trap", &place, "listen")
                .uid(OTHER)
                .gid(OTHER)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            soon("the trap", async {
                while !place.exists() {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            let error = ask(&place).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
            let mut text = String::new();
            child
                .stdout
                .take()
                .unwrap()
                .read_to_string(&mut text)
                .unwrap();
            assert!(child.wait().unwrap().success());
            assert!(text.contains("got 0 bytes"), "{text}");
            // And its folder is not one for a socket of ours.
            let error = LocalListener::bind(&home.path().join("mine")).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        }

        /// Listens where a program of ours expects its node.
        #[test]
        fn a_trap() {
            let Some(place) = std::env::var_os(PLACE) else {
                return;
            };
            let (mut stream, _) = Plain::bind(place).unwrap().accept().unwrap();
            let mut got = Vec::new();
            let _ = stream.read_to_end(&mut got);
            println!("got {} bytes", got.len());
        }

        #[tokio::test]
        async fn cannot_prepare_the_folder_for_long_paths() {
            if !root("cannot_prepare_the_folder_for_long_paths") {
                return;
            }
            // In place of `/tmp`, where this account may have its folder already.
            let shared = open_folder();
            fs::set_permissions(shared.path(), fs::Permissions::from_mode(0o1777)).unwrap();
            crate::ipc::unix::SHARED.set(shared.path().to_owned());
            let folder = shared.path().join("legion-0");
            let home = tempfile::tempdir().unwrap();
            let place = home.path().join("z".repeat(150)).join("sock");

            let ours = LocalListener::bind(&place).unwrap();
            assert_eq!(ours.files[0].parent(), Some(&*folder));
            ask(&place).await.unwrap();
            ours.remove();
            fs::remove_dir(&folder).unwrap();

            // A folder of the other one, and a link that he made to one of ours.
            let other = Some(OTHER);
            fs::create_dir(&folder).unwrap();
            chown(&folder, other, other).unwrap();
            let in_his = [
                LocalListener::bind(&place).map(drop),
                ask(&place).await.map(drop),
            ];
            fs::remove_dir_all(&folder).unwrap();
            let target = shared.path().join("ours");
            fs::create_dir(&target).unwrap();
            symlink(&target, &folder).unwrap();
            std::os::unix::fs::lchown(&folder, other, other).unwrap();
            let over_his = [
                LocalListener::bind(&place).map(drop),
                ask(&place).await.map(drop),
            ];
            for (outcomes, kind) in [
                (in_his, io::ErrorKind::PermissionDenied),
                (over_his, io::ErrorKind::NotADirectory),
            ] {
                for outcome in outcomes {
                    let error = outcome.unwrap_err();
                    assert_eq!(error.kind(), kind, "{error}");
                }
            }
            assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        }
    }
}

#[cfg(windows)]
mod windows {
    use tokio::net::windows::named_pipe::{ClientOptions, PipeMode, ServerOptions};

    use super::*;

    fn name(what: &str) -> String {
        format!("legion-probe-{what}-{}", std::process::id())
    }

    #[tokio::test]
    async fn the_file_holds_a_random_name() {
        let home = tempfile::tempdir().unwrap();
        let place = home.path().join("sock");
        let first = LocalListener::bind(&place).unwrap();
        let one = std::fs::read_to_string(&place).unwrap();
        assert!(one.starts_with("legion-") && one.len() == 7 + 32, "{one}");
        drop(first);
        let _second = LocalListener::bind(&place).unwrap();
        assert_ne!(std::fs::read_to_string(&place).unwrap(), one);
        // What is no name of ours is not opened.
        std::fs::write(home.path().join("other"), r"legion-..\..\x").unwrap();
        let error = ask(&home.path().join("other")).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    }

    #[tokio::test]
    async fn a_pipe_has_exactly_the_name_it_was_given() {
        let name = name("plain");
        let _server = echo(LocalListener::bind_pipe(&name).unwrap());
        let mut client = ClientOptions::new()
            .open(format!(r"\\.\pipe\{name}"))
            .unwrap();
        client.write_all(b"as any program").await.unwrap();
        let mut back = [0; 14];
        soon("the answer", client.read_exact(&mut back))
            .await
            .unwrap();
        assert_eq!(&back, b"as any program");
        let error = LocalListener::bind_pipe(&name).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse, "{error}");
        for bad in ["", r"a\b", r"\\other\pipe\x", &"x".repeat(201)] {
            let error = LocalListener::bind_pipe(bad).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{bad}");
        }
        let long = format!("{name}{}", "x".repeat(200 - name.len()));
        LocalListener::bind_pipe(&long).unwrap();
    }

    #[tokio::test]
    async fn two_clients_right_after_each_other_both_connect() {
        let name = name("pair");
        let full = format!(r"\\.\pipe\{name}");
        let _server = echo(LocalListener::bind_pipe(&name).unwrap());
        for round in 0..100 {
            // Without any pause, and as a program that does not try again.
            let first = ClientOptions::new().open(&full);
            let second = ClientOptions::new().open(&full);
            for (client, number) in [(first, 1u8), (second, 2)] {
                let mut client =
                    client.unwrap_or_else(|error| panic!("round {round}, {number}: {error}"));
                client.write_all(&[number; 3]).await.unwrap();
                let mut back = [0; 3];
                soon("the answer", client.read_exact(&mut back))
                    .await
                    .unwrap();
                assert_eq!(back, [number; 3]);
            }
        }
    }

    #[tokio::test]
    async fn a_silent_client_of_a_chosen_name_is_handed_out() {
        let name = name("silent");
        let listener = LocalListener::bind_pipe(&name).unwrap();
        let mut client = ClientOptions::new()
            .open(format!(r"\\.\pipe\{name}"))
            .unwrap();
        let (stream, peer) = soon("the client", listener.accept()).await.unwrap();
        assert!(!peer.elevated);
        assert_eq!(peer.pid, Some(std::process::id()));
        let (mut reader, mut writer) = stream.split();
        // The server speaks first, as one for mail does.
        writer.write_all(b"220 ready").await.unwrap();
        let mut greeting = [0; 9];
        client.read_exact(&mut greeting).await.unwrap();
        assert_eq!(&greeting, b"220 ready");
        // And is looked at with the first thing it says, which is this account here.
        client.write_all(b"HELO").await.unwrap();
        let mut said = [0; 4];
        soon("its words", reader.read_exact(&mut said))
            .await
            .unwrap();
        assert_eq!(&said, b"HELO");
    }

    #[tokio::test]
    async fn an_empty_message_reaches_a_program_that_reads_messages() {
        for (mode, messages) in [(PipeMode::Message, true), (PipeMode::Byte, false)] {
            // Each with a name of its own, since a pipe stays what its first server made it.
            let full = format!(r"\\.\pipe\{}", name(&format!("{mode:?}")));
            let server = ServerOptions::new().pipe_mode(mode).create(&full).unwrap();
            let mut client = ClientOptions::new().open(&full).unwrap();
            server.connect().await.unwrap();
            assert_eq!(pipe_is_message(&client).unwrap(), messages);
            if messages {
                client.write_all(b"the last").await.unwrap();
                write_empty_message(&client).await.unwrap();
                let mut server = server;
                let mut buffer = [0; 64];
                assert_eq!(server.read(&mut buffer).await.unwrap(), 8);
                // Read as the end, while the other direction goes on.
                assert_eq!(server.read(&mut buffer).await.unwrap(), 0);
                server.write_all(b"bye").await.unwrap();
                assert_eq!(client.read(&mut buffer).await.unwrap(), 3);
            }
        }
    }
}
