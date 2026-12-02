//! The client half: hand a hook's command to the resident, or decline.
//!
//! [`forward`] returns `None` whenever the command should run in-process
//! instead: it is not one hooks run, forwarding is switched off, there is no
//! resident (one is started for next time), the resident is another build or
//! busy, or anything at all goes wrong before the resident commits to running
//! it. Only once the client has sent [`wire::GO`] is the command the
//! resident's; from then on the client waits for its status and ends with it.

use std::ffi::OsString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::time::Duration;

use super::{lane_for, opted_out, place, wire, RESIDENT_ARG};

/// How long a client waits for the resident to admit its request before it
/// runs the command itself. An idle resident answers in well under a
/// millisecond; a resident that takes this long is wedged, and the person's
/// tool call should not wait on it.
const ADMISSION_WAIT: Duration = Duration::from_secs(2);

/// The exit code when the resident took the command and then vanished
/// without saying how it ended. The command ran, or partly ran, so running it
/// again here could do its work twice. 1 is what any failed command returns;
/// to a hook it is a non-blocking error, so it can never stop an edit.
const STATUS_LOST: i32 = 1;

/// How a forwarded command ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Exited(i32),
    Signalled(i32),
}

impl Outcome {
    /// End this process the way the command ended.
    pub(crate) fn finish(self) -> ! {
        match self {
            Outcome::Exited(code) => std::process::exit(code),
            Outcome::Signalled(signal) => {
                // SAFETY: restoring the default action and raising the signal
                // ends the process exactly as the command's own process ended.
                unsafe {
                    libc::signal(signal, libc::SIG_DFL);
                    libc::raise(signal);
                }
                std::process::exit(128 + signal)
            }
        }
    }
}

/// Forward `args` to this build's resident, or return `None` to run in-process.
pub(crate) fn forward(args: &[OsString]) -> Option<Outcome> {
    lane_for(args)?;
    if opted_out() {
        return None;
    }
    let dir = place::run_dir()?;
    let build = place::build_id()?;
    let sock = match connect(&dir, &place::socket_name(&build)) {
        Connection::Open(sock) => sock,
        Connection::NobodyHome => {
            start_resident(&dir, &build);
            return None;
        }
        Connection::Unusable => return None,
    };
    let request = request_for(args, build)?;
    hand_over(sock.as_raw_fd(), &request)
}

/// Send the request and, once the resident has it, wait for the outcome.
fn hand_over(sock: RawFd, request: &wire::Request) -> Option<Outcome> {
    wire::quiet_on_hangup(sock);
    let cwd = open_cwd()?;
    let fds = [0, 1, 2, cwd.as_raw_fd()];
    wire::set_read_timeout(sock, Some(ADMISSION_WAIT)).ok()?;
    wire::send_request(sock, request, &fds).ok()?;
    drop(cwd);
    match wire::read_byte(sock) {
        Ok(Some(wire::ADMIT)) => {}
        _ => return None,
    }
    wire::send_byte(sock, wire::GO).ok()?;

    // Committed: the command is the resident's now.
    let _ = wire::set_read_timeout(sock, None);
    match wire::read_status(sock) {
        Ok(Some((wire::EXITED, code))) => Some(Outcome::Exited(code)),
        Ok(Some((wire::SIGNALLED, signal))) => Some(Outcome::Signalled(signal)),
        // The resident could not start it after all; nothing ran.
        Ok(Some((wire::NOT_RUN, _))) => None,
        _ => Some(Outcome::Exited(STATUS_LOST)),
    }
}

/// Everything about this process a command can see, as the request carries
/// it. `None` when any of it is not UTF-8: rare, and not worth a lossy copy.
fn request_for(args: &[OsString], build: String) -> Option<wire::Request> {
    let argv = args.iter().map(|a| a.to_str().map(str::to_string)).collect::<Option<Vec<_>>>()?;
    let env = std::env::vars_os()
        .map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect::<Option<Vec<_>>>()?;
    let cwd = std::env::current_dir().ok()?.into_os_string().into_string().ok()?;
    Some(wire::Request { build, argv, env, umask: current_umask(), cwd })
}

fn current_umask() -> u32 {
    // SAFETY: umask cannot fail; setting it back at once leaves it unchanged.
    unsafe {
        let mask = libc::umask(0o022);
        libc::umask(mask);
        mask as u32
    }
}

fn open_cwd() -> Option<OwnedFd> {
    // SAFETY: a constant, NUL-terminated path; the result is owned at once.
    let fd = unsafe { libc::open(c".".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    // SAFETY: a descriptor open() just returned is ours alone.
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

enum Connection {
    Open(OwnedFd),
    /// No resident is listening: the socket is missing or refuses.
    NobodyHome,
    /// Something is off (the directory is not private, the peer is not this
    /// user, an unexpected error): neither use it nor start one.
    Unusable,
}

fn connect(dir: &Path, name: &str) -> Connection {
    if !place::is_private_dir(dir) {
        return if dir.exists() { Connection::Unusable } else { Connection::NobodyHome };
    }
    // SAFETY: socket() has no preconditions; the result is owned at once.
    let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if raw < 0 {
        return Connection::Unusable;
    }
    // SAFETY: a descriptor socket() just returned is ours alone.
    let sock = unsafe { OwnedFd::from_raw_fd(raw) };
    set_cloexec(raw);
    let result = match unix_address(&dir.join(name)) {
        Some(addr) => connect_to(raw, &addr),
        // The full path does not fit in a socket address: connect by the
        // short name from inside the directory, then come straight back.
        None => match within(dir, || unix_address(Path::new(name)).map(|a| connect_to(raw, &a))) {
            Some(Some(r)) => r,
            _ => return Connection::Unusable,
        },
    };
    match result {
        Ok(()) => {}
        Err(e) => {
            return match e.raw_os_error() {
                Some(libc::ENOENT) | Some(libc::ECONNREFUSED) => Connection::NobodyHome,
                _ => Connection::Unusable,
            };
        }
    }
    if peer_uid(raw) == Some(place::effective_uid()) {
        Connection::Open(sock)
    } else {
        Connection::Unusable
    }
}

fn connect_to(sock: RawFd, addr: &libc::sockaddr_un) -> io::Result<()> {
    loop {
        // SAFETY: addr is a fully initialised sockaddr_un of the size passed.
        let rc = unsafe {
            libc::connect(
                sock,
                addr as *const libc::sockaddr_un as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// A socket address for `path`, or `None` when it is too long for one.
pub(super) fn unix_address(path: &Path) -> Option<libc::sockaddr_un> {
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: sockaddr_un is plain data.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return None;
    }
    addr.sun_family = libc::AF_UNIX as _;
    for (slot, b) in addr.sun_path.iter_mut().zip(bytes) {
        *slot = *b as libc::c_char;
    }
    Some(addr)
}

/// Run `f` with `dir` as the working directory and restore the original one
/// afterwards. `None` when either move fails. A failed move back would leave
/// the in-process fallback running in the wrong directory, so it ends the
/// process instead: nothing has run yet, and the hook treats exit 1 as a
/// non-blocking failure.
pub(super) fn within<T>(dir: &Path, f: impl FnOnce() -> T) -> Option<T> {
    let here = open_cwd()?;
    let target = place::c_path(dir)?;
    // SAFETY: a valid NUL-terminated path.
    if unsafe { libc::chdir(target.as_ptr()) } != 0 {
        return None;
    }
    let out = f();
    // SAFETY: `here` is an open directory descriptor.
    if unsafe { libc::fchdir(here.as_raw_fd()) } != 0 {
        std::process::exit(STATUS_LOST);
    }
    Some(out)
}

/// The uid of the process at the other end of `sock`.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(super) fn peer_uid(sock: RawFd) -> Option<u32> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: valid out-pointers for one uid and one gid.
    let rc = unsafe { libc::getpeereid(sock, &mut uid, &mut gid) };
    (rc == 0).then_some(uid)
}

/// The uid of the process at the other end of `sock` (Linux has no
/// getpeereid; the kernel hands the peer's credentials over as SO_PEERCRED).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn peer_uid(sock: RawFd) -> Option<u32> {
    // SAFETY: ucred is plain data.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: a valid out-buffer of the length passed.
    let rc = unsafe {
        libc::getsockopt(sock, libc::SOL_SOCKET, libc::SO_PEERCRED, &mut cred as *mut libc::ucred as *mut libc::c_void, &mut len)
    };
    (rc == 0 && len as usize == std::mem::size_of::<libc::ucred>()).then_some(cred.uid)
}

pub(super) fn set_cloexec(fd: RawFd) {
    // SAFETY: fcntl on a descriptor we own; failure only leaves it inheritable.
    unsafe {
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
    }
}

/// How long a start in progress keeps other clients from starting another.
const START_GRACE: Duration = Duration::from_secs(5);

/// Start a resident for the next command, in the background, detached from
/// this process's session. This command does not wait for it. Several
/// clients racing here start at most one resident between them: a start
/// marker keeps the rest from spawning, and the resident's own lock turns
/// away any that slip through.
fn start_resident(dir: &Path, build: &str) {
    if place::ensure_private_dir(dir).is_err() {
        return;
    }
    let marker = dir.join(place::starting_name(build));
    let recent = std::fs::metadata(&marker)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < START_GRACE);
    if recent {
        return;
    }
    let _ = std::fs::write(&marker, b"");
    let Ok(exe) = std::env::current_exe() else { return };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg(RESIDENT_ARG)
        .current_dir("/")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: setsid is async-signal-safe and touches nothing in the parent.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let _ = cmd.spawn();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn request() -> wire::Request {
        wire::Request {
            build: "b".into(),
            argv: vec!["aura".into(), "live".into(), "check".into()],
            env: vec![],
            umask: 0o022,
            cwd: "/".into(),
        }
    }

    /// A fake resident on the other end of a socket pair, sending `frames`
    /// in order once the request has arrived: a one-byte frame is a reply to
    /// the request, anything longer a status. After admitting, it waits for
    /// the client's go and returns what it heard.
    fn fake_resident(frames: Vec<Vec<u8>>, hang_up_after: bool) -> (UnixStream, std::thread::JoinHandle<Vec<u8>>) {
        let (client, server) = UnixStream::pair().unwrap();
        let handle = std::thread::spawn(move || {
            let (_req, _fds) = wire::recv_request(server.as_raw_fd()).unwrap();
            let mut heard = Vec::new();
            for frame in frames {
                if let [byte] = frame[..] {
                    wire::send_byte(server.as_raw_fd(), byte).unwrap();
                    if byte == wire::ADMIT {
                        if let Ok(Some(b)) = wire::read_byte(server.as_raw_fd()) {
                            heard.push(b);
                        }
                    }
                } else {
                    use std::io::Write;
                    (&server).write_all(&frame).unwrap();
                }
            }
            if !hang_up_after {
                std::thread::sleep(Duration::from_millis(50));
            }
            heard
        });
        (client, handle)
    }

    fn status(tag: u8, value: i32) -> Vec<u8> {
        let mut v = vec![tag];
        v.extend_from_slice(&value.to_be_bytes());
        v
    }

    #[test]
    fn an_admitted_command_ends_with_the_status_the_resident_reports() {
        let (client, handle) = fake_resident(vec![vec![wire::ADMIT], status(wire::EXITED, 3)], true);
        assert_eq!(hand_over(client.as_raw_fd(), &request()), Some(Outcome::Exited(3)));
        assert_eq!(handle.join().unwrap(), vec![wire::GO], "the client said go before waiting");

        let (client, _h) = fake_resident(vec![vec![wire::ADMIT], status(wire::SIGNALLED, libc::SIGTERM)], true);
        assert_eq!(hand_over(client.as_raw_fd(), &request()), Some(Outcome::Signalled(libc::SIGTERM)));
    }

    #[test]
    fn a_refusal_or_silence_before_admission_means_run_it_here() {
        for refusal in [wire::OTHER_BUILD, wire::BUSY] {
            let (client, handle) = fake_resident(vec![vec![refusal]], true);
            assert_eq!(hand_over(client.as_raw_fd(), &request()), None);
            assert!(handle.join().unwrap().is_empty(), "no go was ever sent");
        }
        let (client, _h) = fake_resident(vec![], true);
        assert_eq!(hand_over(client.as_raw_fd(), &request()), None, "hung up before admitting");
    }

    #[test]
    fn a_command_the_resident_could_not_start_runs_here() {
        let (client, _h) = fake_resident(vec![vec![wire::ADMIT], status(wire::NOT_RUN, 0)], true);
        assert_eq!(hand_over(client.as_raw_fd(), &request()), None);
    }

    #[test]
    fn a_resident_that_vanishes_after_go_is_not_run_twice() {
        let (client, _h) = fake_resident(vec![vec![wire::ADMIT]], true);
        assert_eq!(hand_over(client.as_raw_fd(), &request()), Some(Outcome::Exited(STATUS_LOST)));
    }

    #[test]
    fn nothing_listening_reads_as_nobody_home_and_a_shared_directory_as_unusable() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("resident");
        assert!(matches!(connect(&dir, "x.sock"), Connection::NobodyHome), "no directory yet");
        place::ensure_private_dir(&dir).unwrap();
        assert!(matches!(connect(&dir, "x.sock"), Connection::NobodyHome), "no socket");

        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(connect(&dir, "x.sock"), Connection::Unusable));
    }

    /// Moving the working directory would disturb tests running beside this
    /// one, so the work happens in a child: the test binary runs itself with a
    /// filter that selects only the helper below. The child starts in `/`,
    /// because the directory this process is in may be a temporary one that
    /// another test moved into and has since deleted.
    #[test]
    fn a_socket_deeper_than_an_address_holds_is_reached_from_its_directory() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "resident::client::tests::helper_deep_socket", "--include-ignored", "--test-threads=1"])
            .current_dir("/")
            .env("AURA_DEEP_SOCKET_HELPER", "1")
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    #[ignore = "run only as the child of the test above"]
    fn helper_deep_socket() {
        if std::env::var("AURA_DEEP_SOCKET_HELPER").is_err() {
            return;
        }
        let base = tempfile::tempdir().unwrap();
        let mut dir = base.path().to_path_buf();
        while dir.as_os_str().len() < 140 {
            dir = dir.join("deeper-directory");
        }
        place::ensure_private_dir(&dir).unwrap();
        assert!(unix_address(&dir.join("x.sock")).is_none());
        let listener = within(&dir, || std::os::unix::net::UnixListener::bind("x.sock").unwrap()).unwrap();
        let before = std::env::current_dir().unwrap();
        assert!(matches!(connect(&dir, "x.sock"), Connection::Open(_)));
        assert_eq!(std::env::current_dir().unwrap(), before, "the working directory is restored");
        drop(listener);
    }
}
