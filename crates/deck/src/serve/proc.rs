//! What deckd reads about another process for the pane voice link (SPEC
//! 13.8): who is on the other end of a Unix socket, when a process
//! started, its place in its terminal (parent, process group, session, the
//! terminal's front group, the terminal itself) and its program file.
//! Linux reads `/proc/<pid>/stat` and `/proc/<pid>/exe`; macOS runs
//! `/bin/ps` with an argv.

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;

use deck_proto::text::clean_line;

#[cfg(any(target_os = "linux", target_os = "android"))]
use std::io::Read;

/// A process's place in its terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Term {
    pub ppid: u32,
    /// Its process group.
    pub pgid: u32,
    /// Its session: the pid of the session's leader. None where the
    /// system does not tell (macOS's `ps` may print 0).
    pub sid: Option<u32>,
    /// The front (foreground) process group of its terminal; None without a
    /// terminal.
    pub tpgid: Option<u32>,
    /// Its controlling terminal.
    pub tty: Tty,
    /// When it started, as text to compare: a reused pid has another start.
    pub start: String,
}

impl Term {
    /// The process leads the front process group of its terminal: its pid
    /// is its group's id and the terminal's front group.
    pub fn leads_front(&self, pid: u32) -> bool {
        self.pgid == pid && self.tpgid == Some(pid)
    }
}

/// A controlling terminal as the system names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Tty {
    None,
    /// Linux: the device's major and minor numbers.
    Dev {
        major: u64,
        minor: u64,
    },
    /// macOS: the name in `/dev` (`ttys003`).
    Name(String),
}

impl Tty {
    /// The terminal is the one at `path` (a pane's `#{pane_tty}`).
    pub fn is(&self, path: &Path) -> bool {
        match self {
            Tty::None => false,
            Tty::Dev { major, minor } => {
                use std::os::unix::fs::{FileTypeExt, MetadataExt};
                // The device itself, never a link someone put in its place.
                let Ok(meta) = std::fs::symlink_metadata(path) else {
                    return false;
                };
                meta.file_type().is_char_device() && linux_dev(meta.rdev()) == (*major, *minor)
            }
            Tty::Name(name) => path
                .strip_prefix("/dev")
                .is_ok_and(|rest| rest == Path::new(name)),
        }
    }
}

/// The major and minor numbers of a Linux `st_rdev` (glibc's encoding).
pub(super) fn linux_dev(dev: u64) -> (u64, u64) {
    let major = ((dev & 0x0000_0000_000f_ff00) >> 8) | ((dev & 0xffff_f000_0000_0000) >> 32);
    let minor = (dev & 0x0000_0000_0000_00ff) | ((dev & 0x0000_0fff_fff0_0000) >> 12);
    (major, minor)
}

/// The major and minor numbers of the `tty_nr` field of `/proc/<pid>/stat`.
pub(super) fn linux_tty_nr(tty_nr: u64) -> (u64, u64) {
    let major = (tty_nr >> 8) & 0xfff;
    let minor = (tty_nr & 0xff) | ((tty_nr >> 12) & 0xfff00);
    (major, minor)
}

#[cfg_attr(
    all(not(test), not(any(target_os = "linux", target_os = "android"))),
    expect(
        dead_code,
        reason = "only Linux reads /proc; the tests check it on every system"
    )
)]
/// The fields of `/proc/<pid>/stat` after the program's name: the name in
/// parentheses may hold spaces and ')', so they start after the last ')'.
/// Field 3 (state) is the first.
pub(super) fn parse_linux_stat(stat: &str) -> Option<Term> {
    let rest = stat.get(stat.rfind(')')? + 1..)?;
    let f: Vec<&str> = rest.split_whitespace().collect();
    let num = |i: usize| f.get(i).and_then(|v| v.parse::<i64>().ok());
    let ppid = u32::try_from(num(1)?).ok()?;
    let pgid = u32::try_from(num(2)?).ok()?;
    let sid = Some(u32::try_from(num(3)?).ok()?);
    let tty_nr = u64::try_from(num(4)?).ok()?;
    let tpgid = u32::try_from(num(5)?).ok().filter(|p| *p > 0);
    let start = (*f.get(19)?).to_owned();
    let tty = if tty_nr == 0 {
        Tty::None
    } else {
        let (major, minor) = linux_tty_nr(tty_nr);
        Tty::Dev { major, minor }
    };
    Some(Term {
        ppid,
        pgid,
        sid,
        tpgid,
        tty,
        start,
    })
}

#[cfg_attr(
    all(not(test), any(target_os = "linux", target_os = "android")),
    expect(
        dead_code,
        reason = "only macOS runs ps; the tests check it on every system"
    )
)]
/// One line of `ps -o ppid=,pgid=,sess=,tpgid=,tty=,lstart=` on macOS.
pub(super) fn parse_ps(line: &str) -> Option<Term> {
    let mut f = line.split_whitespace();
    let ppid = f.next()?.parse().ok()?;
    let pgid = f.next()?.parse().ok()?;
    let sid = f.next()?.parse::<u32>().ok().filter(|s| *s > 0);
    let tpgid = f.next()?.parse::<i64>().ok()?;
    let tty = f.next()?;
    let start = f.collect::<Vec<_>>().join(" ");
    if start.is_empty() {
        return None;
    }
    let named = tty.starts_with("tty") && tty.bytes().all(|b| b.is_ascii_alphanumeric());
    Some(Term {
        ppid,
        pgid,
        sid,
        tpgid: u32::try_from(tpgid).ok().filter(|p| *p > 0),
        tty: if named {
            Tty::Name(tty.to_owned())
        } else {
            Tty::None
        },
        start,
    })
}

/// The largest `/proc/<pid>/stat` read.
#[cfg(any(target_os = "linux", target_os = "android"))]
const MAX_STAT: u64 = 4096;

/// Process `pid`'s place in its terminal; None when it is gone.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn term(pid: u32) -> Option<Term> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
        .open(format!("/proc/{pid}/stat"))
        .ok()?;
    let mut stat = String::new();
    file.take(MAX_STAT).read_to_string(&mut stat).ok()?;
    parse_linux_stat(&stat)
}

/// Process `pid`'s place in its terminal; None when it is gone.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(super) fn term(pid: u32) -> Option<Term> {
    let out = std::process::Command::new("/bin/ps")
        .args([
            "-o",
            "ppid=,pgid=,sess=,tpgid=,tty=,lstart=",
            "-p",
            &pid.to_string(),
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_ps(String::from_utf8_lossy(&out.stdout).trim())
}

/// The longest program path shown in an ask.
const MAX_PROGRAM: usize = 200;

/// The file process `pid` runs, cleaned and cut, for the ask you click
/// (SPEC 13.8). Linux: the link `/proc/<pid>/exe`; macOS: `ps -o comm=`.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn program(pid: u32) -> Option<String> {
    let path = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    Some(clean_line(&path.to_string_lossy(), MAX_PROGRAM)).filter(|p| !p.is_empty())
}

/// The file process `pid` runs, cleaned and cut, for the ask you click
/// (SPEC 13.8). Linux: the link `/proc/<pid>/exe`; macOS: `ps -o comm=`.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(super) fn program(pid: u32) -> Option<String> {
    let out = std::process::Command::new("/bin/ps")
        .args(["-o", "comm=", "-p", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    out.status
        .success()
        .then(|| clean_line(text.trim(), MAX_PROGRAM))
        .filter(|p| !p.is_empty())
}

/// The process on the other end of a socket, read right after `accept`:
/// its pid, its start, and on Linux 6.5 or newer a pidfd, which keeps
/// naming that exact process even when its pid is used again.
pub(super) struct Pin {
    pub pid: u32,
    pub start: String,
    pidfd: Option<OwnedFd>,
}

impl Pin {
    /// Read the peer of a socket just accepted.
    pub fn read(stream: &UnixStream) -> Result<Self, String> {
        let pid = peer_pid(stream)?;
        let pidfd = peer_pidfd(stream);
        let start = start(pid).ok_or_else(|| format!("process {pid} is gone"))?;
        Ok(Self { pid, start, pidfd })
    }

    /// `term` (read now) is still the pinned process: the same start, and
    /// the pidfd, when there is one, still names this pid.
    pub fn holds(&self, term: &Term) -> bool {
        term.start == self.start
            && self
                .pidfd
                .as_ref()
                .is_none_or(|fd| pidfd_pid(fd) == Some(self.pid))
    }
}

/// The peer's pidfd (`SO_PEERPIDFD`, Linux 6.5 or newer).
#[cfg(target_os = "linux")]
fn peer_pidfd(stream: &UnixStream) -> Option<OwnedFd> {
    nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerPidfd).ok()
}

#[cfg(not(target_os = "linux"))]
fn peer_pidfd(_stream: &UnixStream) -> Option<OwnedFd> {
    None
}

/// The pid a pidfd names now, from `/proc/self/fdinfo`; None once that
/// process is gone.
#[cfg(target_os = "linux")]
fn pidfd_pid(fd: &OwnedFd) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd())).ok()?;
    info.lines()
        .find_map(|l| l.strip_prefix("Pid:"))
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|p| *p > 0)
}

#[cfg(not(target_os = "linux"))]
fn pidfd_pid(_fd: &OwnedFd) -> Option<u32> {
    None
}

/// When process `pid` started, as text to compare: a reused pid has
/// another start. Linux: field 22 of `/proc/<pid>/stat` (clock ticks since
/// boot). macOS: `ps -o lstart=` (to the second). None when it is gone.
pub(super) fn start(pid: u32) -> Option<String> {
    term(pid).map(|t| t.start)
}

/// The process on the other end of a Unix socket.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn peer_pid(stream: &UnixStream) -> Result<u32, String> {
    use nix::sys::socket::{getsockopt, sockopt};
    let cred = getsockopt(stream, sockopt::PeerCredentials)
        .map_err(|e| format!("cannot read the peer's process: {e}"))?;
    u32::try_from(cred.pid()).map_err(|_| "the peer has no process id".to_owned())
}

/// The process on the other end of a Unix socket.
#[cfg(target_os = "macos")]
pub(super) fn peer_pid(stream: &UnixStream) -> Result<u32, String> {
    use nix::sys::socket::{getsockopt, sockopt};
    let pid = getsockopt(stream, sockopt::LocalPeerPid)
        .map_err(|e| format!("cannot read the peer's process: {e}"))?;
    u32::try_from(pid).map_err(|_| "the peer has no process id".to_owned())
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
pub(super) fn peer_pid(_stream: &UnixStream) -> Result<u32, String> {
    Err("this system cannot tell the peer's process".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::process::{Command, Stdio};

    #[test]
    fn linux_terminal_numbers_decode_the_same_from_stat_and_from_the_device() {
        // /dev/pts/3: major 136, minor 3.
        assert_eq!(linux_tty_nr(34819), (136, 3));
        assert_eq!(linux_dev(34819), (136, 3));
        // /dev/pts/300: the minor's high bits sit above the major.
        let tty_nr = (300 & 0xff) | (136 << 8) | ((300 & 0xfff00) << 12);
        assert_eq!(linux_tty_nr(tty_nr), (136, 300));
        assert_eq!(linux_dev(tty_nr), (136, 300));
        // A major above 4095 exists only in st_rdev's upper bits.
        let big = (5000u64 & 0xfff) << 8 | ((5000u64 & !0xfff) << 32) | 7;
        assert_eq!(linux_dev(big), (5000, 7));
        // A minor above 1048575 too: glibc's masks keep the two apart.
        let wide = (5000u64 & 0xfff) << 8
            | ((5000u64 & !0xfff) << 32)
            | (2_000_000u64 & 0xff)
            | ((2_000_000u64 & !0xff) << 12);
        assert_eq!(linux_dev(wide), (5000, 2_000_000));
        assert_ne!(linux_dev(34819), (136, 4));
    }

    #[test]
    fn a_linux_stat_line_reads_after_the_last_parenthesis() {
        // The name holds spaces and ')' to fool a split on spaces.
        let stat = "4242 (evil) 1 2 3 4) S 100 4242 4242 34819 4242 4194560 \
                    1 0 0 0 0 0 0 0 20 0 1 0 987654 1000 100";
        let t = parse_linux_stat(stat).unwrap();
        assert_eq!((t.ppid, t.pgid, t.tpgid), (100, 4242, Some(4242)));
        assert_eq!(t.sid, Some(4242), "field 6, the session");
        assert_eq!(
            t.tty,
            Tty::Dev {
                major: 136,
                minor: 3
            }
        );
        assert_eq!(t.start, "987654");
        assert!(t.leads_front(4242));
        assert!(!t.leads_front(4243));
        let detached = "7 (d) S 1 7 7 0 -1 0 1 0 0 0 0 0 0 0 20 0 1 0 55 1 1";
        let t = parse_linux_stat(detached).unwrap();
        assert_eq!((t.tty.clone(), t.tpgid), (Tty::None, None));
        assert!(!t.leads_front(7), "no terminal, no front group");
        assert!(parse_linux_stat("7 (short) S 1").is_none());
    }

    #[test]
    fn a_macos_ps_line_parses_and_a_terminal_name_must_be_a_tty() {
        let t = parse_ps("38756 38757 38756 38757 ttys022 Sat Dec 12 00:28:06 2026").unwrap();
        assert_eq!((t.ppid, t.pgid, t.tpgid), (38756, 38757, Some(38757)));
        assert_eq!(t.sid, Some(38756));
        let blind = parse_ps("1 2 0 2 ttys1 Sat Dec 12 00:28:06 2026").unwrap();
        assert_eq!(blind.sid, None, "macOS's ps may print 0 for the session");
        assert!(t.tty.is(Path::new("/dev/ttys022")));
        assert!(!t.tty.is(Path::new("/dev/ttys023")));
        assert!(!t.tty.is(Path::new("/tmp/ttys022")));
        assert_eq!(t.start, "Sat Dec 12 00:28:06 2026");
        let none = parse_ps("1 50 50 0 ?? Sat Dec 12 00:28:06 2026").unwrap();
        assert_eq!((none.tty, none.tpgid), (Tty::None, None));
        assert!(parse_ps("1 2 2 3 ttys1").is_none(), "no start");
    }

    #[test]
    fn a_process_start_is_stable_and_tells_processes_apart() {
        let me = std::process::id();
        let mine = start(me).expect("this process has a start");
        assert_eq!(start(me), Some(mine.clone()));
        let mut child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let t = term(child.id()).unwrap();
        assert_eq!(t.ppid, me);
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(start(child.id()), None, "a process that is gone");
    }

    #[test]
    fn the_peer_of_a_unix_socket_is_pinned_right_after_accept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s");
        let listener = UnixListener::bind(&path).unwrap();
        let _client = UnixStream::connect(&path).unwrap();
        let (server, _) = listener.accept().unwrap();
        let pin = Pin::read(&server).unwrap();
        assert_eq!(pin.pid, std::process::id());
        let now = term(pin.pid).unwrap();
        assert!(pin.holds(&now));
        let later = Term {
            start: "another start".into(),
            ..now
        };
        assert!(!pin.holds(&later), "a reused pid has another start");
    }

    #[test]
    fn a_program_is_named_by_its_file() {
        let me = program(std::process::id()).unwrap();
        let exe = std::env::current_exe().unwrap();
        let name = exe.file_name().unwrap().to_string_lossy().into_owned();
        assert!(me.ends_with(&name), "{me} vs {name}");
    }
}
