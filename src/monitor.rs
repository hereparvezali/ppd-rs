use async_io::Async;
use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const CLOSE_MODIFY_BUFFER: Duration = Duration::from_millis(120);

#[derive(Debug, PartialEq, Eq)]
pub enum SysfsEvent {
    PlatformProfileChanged,
    PerformanceDegradedChanged,
}

struct WatchTarget {
    wd: libc::c_int,
    file_name: Vec<u8>,
    kind: WatchKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WatchKind {
    PlatformProfile,
    Degraded,
}

/// Zero-thread async inotify watcher using `async-io`'s epoll reactor.
/// Pins virtual sysfs files open (just like `tuned-ppd` / `power-profiles-daemon`)
/// so the kernel emits inotify notifications on virtual sysfs attributes.
pub struct SysfsMonitor {
    async_fd: Async<OwnedFd>,
    _pinned_files: Vec<File>,
    watches: Vec<WatchTarget>,
    platform_file_open: bool,
    platform_last_close: Option<Instant>,
}

impl SysfsMonitor {
    pub fn new(
        platform_profile_path: Option<&Path>,
        degraded_paths: &[&Path],
    ) -> io::Result<Option<Self>> {
        if platform_profile_path.is_none() && degraded_paths.is_empty() {
            return Ok(None);
        }

        let raw_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        let mut pinned_files = Vec::new();
        let mut watches = Vec::new();

        if let Some(pp_path) = platform_profile_path
            && let Ok(file) = File::open(pp_path)
        {
            pinned_files.push(file);
            if let Some(wt) = add_watch(
                owned_fd.as_raw_fd(),
                pp_path,
                libc::IN_OPEN | libc::IN_MODIFY | libc::IN_CLOSE_WRITE | libc::IN_CLOSE_NOWRITE,
                WatchKind::PlatformProfile,
            ) {
                watches.push(wt);
            }
        }

        for &deg_path in degraded_paths {
            if let Ok(file) = File::open(deg_path) {
                pinned_files.push(file);
                if let Some(wt) =
                    add_watch(owned_fd.as_raw_fd(), deg_path, libc::IN_MODIFY, WatchKind::Degraded)
                {
                    watches.push(wt);
                }
            }
        }

        if watches.is_empty() {
            return Ok(None);
        }

        let async_fd = Async::new_nonblocking(owned_fd)?;
        Ok(Some(Self {
            async_fd,
            _pinned_files: pinned_files,
            watches,
            platform_file_open: false,
            platform_last_close: None,
        }))
    }

    pub async fn next_events(&mut self) -> io::Result<Vec<SysfsEvent>> {
        let mut buf = [0u8; 1024];
        loop {
            self.async_fd.readable().await?;
            let n = unsafe {
                libc::read(
                    self.async_fd.as_raw_fd(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock
                    || err.kind() == io::ErrorKind::Interrupted
                {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                continue;
            }

            let events = self.parse_buffer(&buf[..n as usize]);
            if !events.is_empty() {
                return Ok(events);
            }
        }
    }

    fn parse_buffer(&mut self, bytes: &[u8]) -> Vec<SysfsEvent> {
        let mut out = Vec::new();
        let hdr_size = std::mem::size_of::<libc::inotify_event>();
        let mut offset = 0usize;

        while offset + hdr_size <= bytes.len() {
            let hdr = unsafe {
                std::ptr::read_unaligned(bytes[offset..].as_ptr().cast::<libc::inotify_event>())
            };
            let name_start = offset + hdr_size;
            let name_end = (name_start + hdr.len as usize).min(bytes.len());
            let raw_name = &bytes[name_start..name_end];
            let nul_pos = raw_name
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(raw_name.len());
            let event_name = &raw_name[..nul_pos];
            offset = name_end;

            for target in &self.watches {
                if target.wd != hdr.wd || target.file_name.as_slice() != event_name {
                    continue;
                }
                match target.kind {
                    WatchKind::Degraded => {
                        if (hdr.mask & libc::IN_MODIFY) != 0
                            && !out.contains(&SysfsEvent::PerformanceDegradedChanged)
                        {
                            out.push(SysfsEvent::PerformanceDegradedChanged);
                        }
                    }
                    WatchKind::PlatformProfile => {
                        if (hdr.mask & libc::IN_OPEN) != 0 {
                            self.platform_file_open = true;
                            self.platform_last_close = None;
                        }
                        if (hdr.mask & libc::IN_CLOSE_WRITE) != 0 {
                            self.platform_file_open = false;
                            self.platform_last_close = Some(Instant::now());
                        }
                        if (hdr.mask & libc::IN_CLOSE_NOWRITE) != 0 {
                            self.platform_file_open = false;
                        }
                        if (hdr.mask & libc::IN_MODIFY) != 0 {
                            // Kernel/firmware hotkey changes modify platform_profile without
                            // userspace opening it for write.
                            let recently_closed = self
                                .platform_last_close
                                .is_some_and(|t| t.elapsed() < CLOSE_MODIFY_BUFFER);
                            if !self.platform_file_open
                                && !recently_closed
                                && !out.contains(&SysfsEvent::PlatformProfileChanged)
                            {
                                out.push(SysfsEvent::PlatformProfileChanged);
                            }
                        }
                    }
                }
            }
        }
        out
    }
}

fn add_watch(
    inotify_fd: libc::c_int,
    file_path: &Path,
    mask: u32,
    kind: WatchKind,
) -> Option<WatchTarget> {
    let parent: PathBuf = file_path.parent()?.to_path_buf();
    let file_name: &OsStr = file_path.file_name()?;
    let c_parent = CString::new(parent.as_os_str().as_bytes()).ok()?;
    let wd = unsafe { libc::inotify_add_watch(inotify_fd, c_parent.as_ptr(), mask) };
    if wd < 0 {
        return None;
    }
    Some(WatchTarget {
        wd,
        file_name: file_name.as_bytes().to_vec(),
        kind,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PosixSignal {
    Terminate,
    Reload,
}

/// Zero-thread async POSIX signal receiver via Linux `signalfd`.
pub struct SignalMonitor {
    async_fd: Async<OwnedFd>,
}

impl SignalMonitor {
    pub fn new() -> io::Result<Self> {
        unsafe {
            let mut mask: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, libc::SIGINT);
            libc::sigaddset(&mut mask, libc::SIGTERM);
            libc::sigaddset(&mut mask, libc::SIGHUP);

            if libc::sigprocmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut()) < 0 {
                return Err(io::Error::last_os_error());
            }

            let sfd = libc::signalfd(-1, &mask, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC);
            if sfd < 0 {
                return Err(io::Error::last_os_error());
            }
            let owned = OwnedFd::from_raw_fd(sfd);
            Ok(Self {
                async_fd: Async::new_nonblocking(owned)?,
            })
        }
    }

    pub async fn next_signal(&self) -> io::Result<PosixSignal> {
        let info_size = std::mem::size_of::<libc::signalfd_siginfo>();
        let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
        loop {
            self.async_fd.readable().await?;
            let n = unsafe {
                libc::read(
                    self.async_fd.as_raw_fd(),
                    (&raw mut info).cast::<libc::c_void>(),
                    info_size,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock
                    || err.kind() == io::ErrorKind::Interrupted
                {
                    continue;
                }
                return Err(err);
            }
            if n as usize == info_size {
                match info.ssi_signo as libc::c_int {
                    libc::SIGHUP => return Ok(PosixSignal::Reload),
                    _ => return Ok(PosixSignal::Terminate),
                }
            }
        }
    }
}
