//! What travels over the resident's socket, and how.
//!
//! A conversation is short and always the same:
//!
//! 1. client → resident: one request frame (`AUR1`, a length, JSON), with the
//!    client's stdin, stdout, stderr and working directory attached as file
//!    descriptors (`SCM_RIGHTS`).
//! 2. resident → client: one byte. [`ADMIT`] means "I can run this", anything
//!    else ([`OTHER_BUILD`], [`BUSY`]) or silence means "run it yourself".
//! 3. client → resident: [`GO`]. Only now may the command run. A client that
//!    gave up waiting for step 2 never sends it, so the command can never run
//!    twice: once there and once in the client's own fallback.
//! 4. resident → client: one status frame, five bytes: [`EXITED`] and the exit
//!    code, [`SIGNALLED`] and the signal, or [`NOT_RUN`] when it could not be
//!    started after all and the client should run it itself.

use std::io;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

use serde::{Deserialize, Serialize};

const MAGIC: [u8; 4] = *b"AUR1";

/// A request larger than this is refused. argv and the environment of a hook
/// are a few kilobytes; this leaves room for a long intent text.
pub(super) const MAX_REQUEST: usize = 4 << 20;

/// stdin, stdout, stderr and the working directory.
pub(super) const FDS_PER_REQUEST: usize = 4;

pub(super) const ADMIT: u8 = b'A';
pub(super) const GO: u8 = b'G';
pub(super) const OTHER_BUILD: u8 = b'R';
pub(super) const BUSY: u8 = b'B';
pub(super) const EXITED: u8 = b'X';
pub(super) const SIGNALLED: u8 = b'S';
pub(super) const NOT_RUN: u8 = b'F';

/// Everything about the client a command can see, apart from the descriptors.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub(super) struct Request {
    pub build: String,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub umask: u32,
    /// The working directory as a path. The child moves into the descriptor,
    /// not this; the resident uses the path only to tell repositories apart.
    pub cwd: String,
}

/// Send `req` with `fds` attached to its first bytes.
pub(super) fn send_request(sock: RawFd, req: &Request, fds: &[RawFd]) -> io::Result<()> {
    let body = serde_json::to_vec(req)?;
    if body.len() > MAX_REQUEST {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "request too large"));
    }
    let mut frame = Vec::with_capacity(8 + body.len());
    frame.extend_from_slice(&MAGIC);
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(&body);
    let sent = send_with_fds(sock, &frame, fds)?;
    write_all(sock, &frame[sent..])
}

/// Receive one request and the descriptors that came with it.
pub(super) fn recv_request(sock: RawFd) -> io::Result<(Request, Vec<OwnedFd>)> {
    let mut first = vec![0u8; 64 * 1024];
    let (n, fds) = recv_with_fds(sock, &mut first)?;
    let mut frame = first;
    frame.truncate(n);
    if fds.len() != FDS_PER_REQUEST {
        return Err(invalid("a request carries exactly four descriptors"));
    }
    read_until(sock, &mut frame, 8)?;
    if frame[..4] != MAGIC {
        return Err(invalid("not a resident request"));
    }
    let len = u32::from_be_bytes([frame[4], frame[5], frame[6], frame[7]]) as usize;
    if len > MAX_REQUEST {
        return Err(invalid("request too large"));
    }
    read_until(sock, &mut frame, 8 + len)?;
    let req = serde_json::from_slice(&frame[8..8 + len])?;
    Ok((req, fds))
}

pub(super) fn send_byte(sock: RawFd, byte: u8) -> io::Result<()> {
    write_all(sock, &[byte])
}

/// The next byte, or `None` when the other side has gone.
pub(super) fn read_byte(sock: RawFd) -> io::Result<Option<u8>> {
    let mut b = [0u8; 1];
    match read_some(sock, &mut b)? {
        0 => Ok(None),
        _ => Ok(Some(b[0])),
    }
}

pub(super) fn send_status(sock: RawFd, tag: u8, value: i32) -> io::Result<()> {
    let v = value.to_be_bytes();
    write_all(sock, &[tag, v[0], v[1], v[2], v[3]])
}

/// The status frame, or `None` when the connection ended without one.
pub(super) fn read_status(sock: RawFd) -> io::Result<Option<(u8, i32)>> {
    let mut frame = Vec::with_capacity(5);
    match read_until(sock, &mut frame, 5) {
        Ok(()) => Ok(Some((frame[0], i32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]])))),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(e),
    }
}

/// Limit how long a read on `sock` may block; `None` blocks for as long as it takes.
pub(super) fn set_read_timeout(sock: RawFd, limit: Option<Duration>) -> io::Result<()> {
    let tv = match limit {
        Some(d) => libc::timeval { tv_sec: d.as_secs() as _, tv_usec: d.subsec_micros() as _ },
        None => libc::timeval { tv_sec: 0, tv_usec: 0 },
    };
    // SAFETY: a valid timeval of the size passed.
    let rc = unsafe {
        libc::setsockopt(
            sock,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            &tv as *const libc::timeval as *const libc::c_void,
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    check(rc).map(|_| ())
}

/// Writing to a socket whose other end is gone must fail with an error, not
/// kill the writer: the client runs with the default SIGPIPE disposition.
pub(super) fn quiet_on_hangup(sock: RawFd) {
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    {
        let on: libc::c_int = 1;
        // SAFETY: a valid int option of the size passed; failure is harmless.
        unsafe {
            libc::setsockopt(
                sock,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                &on as *const libc::c_int as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd")))]
    let _ = sock;
}

#[cfg(any(target_os = "linux", target_os = "android"))]
const SEND_FLAGS: libc::c_int = libc::MSG_NOSIGNAL;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const SEND_FLAGS: libc::c_int = 0;

fn send_with_fds(sock: RawFd, data: &[u8], fds: &[RawFd]) -> io::Result<usize> {
    let fd_bytes = std::mem::size_of_val(fds);
    // SAFETY: CMSG_SPACE is a pure size computation.
    let space = unsafe { libc::CMSG_SPACE(fd_bytes as u32) } as usize;
    let mut control = vec![0u64; space.div_ceil(8)];
    let mut iov = libc::iovec { iov_base: data.as_ptr() as *mut libc::c_void, iov_len: data.len() };
    // SAFETY: msghdr is plain data; every pointer set below outlives the call.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = space as _;
    // SAFETY: the control buffer is CMSG_SPACE bytes, aligned, and holds
    // exactly one header followed by `fd_bytes` of descriptors.
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes as u32) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr() as *const u8, libc::CMSG_DATA(cmsg), fd_bytes);
    }
    loop {
        // SAFETY: msg is fully initialised above.
        let n = unsafe { libc::sendmsg(sock, &msg, SEND_FLAGS) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn recv_with_fds(sock: RawFd, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
    let room = FDS_PER_REQUEST * std::mem::size_of::<libc::c_int>();
    // SAFETY: CMSG_SPACE is a pure size computation.
    let space = unsafe { libc::CMSG_SPACE(room as u32) } as usize;
    let mut control = vec![0u64; space.div_ceil(8)];
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr() as *mut libc::c_void, iov_len: buf.len() };
    // SAFETY: msghdr is plain data; every pointer set below outlives the call.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = space as _;
    let n = loop {
        // SAFETY: msg points at live buffers of the sizes given.
        let n = unsafe { libc::recvmsg(sock, &mut msg, 0) };
        if n >= 0 {
            break n as usize;
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    };
    let mut fds = Vec::new();
    // SAFETY: walking the control messages the kernel just wrote, within the
    // length it reported; descriptors are read unaligned and owned at once so
    // none can leak on an early return.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(cmsg);
                let bytes = (*cmsg).cmsg_len as usize - (data as usize - cmsg as usize);
                for i in 0..bytes / std::mem::size_of::<libc::c_int>() {
                    let fd = std::ptr::read_unaligned((data as *const libc::c_int).add(i));
                    fds.push(OwnedFd::from_raw_fd(fd));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(invalid("descriptors were cut off"));
    }
    Ok((n, fds))
}

fn read_until(sock: RawFd, buf: &mut Vec<u8>, want: usize) -> io::Result<()> {
    let mut chunk = [0u8; 16 * 1024];
    while buf.len() < want {
        let room = (want - buf.len()).min(chunk.len());
        match read_some(sock, &mut chunk[..room])? {
            0 => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            n => buf.extend_from_slice(&chunk[..n]),
        }
    }
    Ok(())
}

fn read_some(sock: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        // SAFETY: buf is valid for writes of its length.
        let n = unsafe { libc::read(sock, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn write_all(sock: RawFd, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        // SAFETY: data is valid for reads of its length.
        let n = unsafe { libc::send(sock, data.as_ptr() as *const libc::c_void, data.len(), SEND_FLAGS) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        data = &data[n as usize..];
    }
    Ok(())
}

fn check(rc: libc::c_int) -> io::Result<libc::c_int> {
    if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(rc) }
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    fn request(text_len: usize) -> Request {
        Request {
            build: "0.0.0-test".into(),
            argv: vec!["aura".into(), "log-intent".into(), "x".repeat(text_len)],
            env: vec![("HOME".into(), "/home/someone".into()), ("EMPTY".into(), String::new())],
            umask: 0o022,
            cwd: "/work/repo".into(),
        }
    }

    #[test]
    fn a_request_arrives_whole_with_descriptors_that_work() {
        for text_len in [0, 100, 300 * 1024] {
            let (client, server) = UnixStream::pair().unwrap();
            let (mut pipe_read, pipe_write) = std::io::pipe().unwrap();
            let dir = std::fs::File::open(".").unwrap();
            let sent = request(text_len);
            let sent_copy = sent.clone();
            let fds = [pipe_write.as_raw_fd(), pipe_write.as_raw_fd(), pipe_write.as_raw_fd(), dir.as_raw_fd()];
            let sender = std::thread::spawn(move || {
                send_request(client.as_raw_fd(), &sent_copy, &fds).unwrap();
                (client, pipe_write, dir)
            });
            let (got, received) = recv_request(server.as_raw_fd()).unwrap();
            let kept = sender.join().unwrap();
            drop(kept);
            assert_eq!(got, sent);
            assert_eq!(received.len(), FDS_PER_REQUEST);

            let mut out = std::fs::File::from(received.into_iter().nth(1).unwrap());
            out.write_all(b"through the passed descriptor").unwrap();
            drop(out);
            let mut text = String::new();
            pipe_read.read_to_string(&mut text).unwrap();
            assert_eq!(text, "through the passed descriptor");
        }
    }

    #[test]
    fn a_request_without_its_descriptors_is_refused() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let body = serde_json::to_vec(&request(1)).unwrap();
        client.write_all(&MAGIC).unwrap();
        client.write_all(&(body.len() as u32).to_be_bytes()).unwrap();
        client.write_all(&body).unwrap();
        assert!(recv_request(server.as_raw_fd()).is_err());
    }

    #[test]
    fn status_frames_round_trip_and_a_hangup_reads_as_none() {
        let (a, b) = UnixStream::pair().unwrap();
        send_status(a.as_raw_fd(), EXITED, 2).unwrap();
        send_status(a.as_raw_fd(), SIGNALLED, 15).unwrap();
        send_status(a.as_raw_fd(), EXITED, -1).unwrap();
        assert_eq!(read_status(b.as_raw_fd()).unwrap(), Some((EXITED, 2)));
        assert_eq!(read_status(b.as_raw_fd()).unwrap(), Some((SIGNALLED, 15)));
        assert_eq!(read_status(b.as_raw_fd()).unwrap(), Some((EXITED, -1)));
        drop(a);
        assert_eq!(read_status(b.as_raw_fd()).unwrap(), None);
    }

    #[test]
    fn writing_to_a_closed_peer_is_an_error_not_a_signal() {
        let (a, b) = UnixStream::pair().unwrap();
        quiet_on_hangup(a.as_raw_fd());
        drop(b);
        assert!(send_byte(a.as_raw_fd(), GO).is_err());
    }

    #[test]
    fn a_read_timeout_ends_a_wait_for_a_silent_peer() {
        let (a, _b) = UnixStream::pair().unwrap();
        set_read_timeout(a.as_raw_fd(), Some(Duration::from_millis(50))).unwrap();
        let started = std::time::Instant::now();
        assert!(read_byte(a.as_raw_fd()).is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
