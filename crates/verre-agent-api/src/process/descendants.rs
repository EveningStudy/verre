use libc::pid_t;

const CAPACITY: usize = 8192;

#[derive(Clone, Copy, PartialEq)]
struct Identity {
    pid: pid_t,
    birth: u64,
}

pub(super) struct Tracker {
    processes: [Option<Identity>; CAPACITY],
    count: usize,
    watchdog: pid_t,
    #[cfg(target_os = "linux")]
    proc_children: bool,
}

/// Lists the live descendants of `leader`, for callers outside the watchdog.
pub(super) unsafe fn snapshot(leader: pid_t) -> Vec<(u32, u64)> {
    let mut tracker = Box::new(Tracker::new(leader));
    tracker.refresh();
    tracker.processes[..tracker.count]
        .iter()
        .flatten()
        .map(|identity| (identity.pid as u32, identity.birth))
        .collect()
}

impl Tracker {
    pub(super) unsafe fn new(leader: pid_t) -> Self {
        let mut tracker = Self {
            processes: [None; CAPACITY],
            count: 0,
            watchdog: libc::getpid(),
            #[cfg(target_os = "linux")]
            proc_children: has_proc_children(),
        };
        if let Some((identity, _)) = process(leader) {
            tracker.push(identity);
        }
        tracker
    }

    fn push(&mut self, identity: Identity) {
        if self.count < self.processes.len() {
            self.processes[self.count] = Some(identity);
            self.count += 1;
        }
    }

    pub(super) unsafe fn refresh(&mut self) {
        let mut keep = 0;
        for index in 0..self.count {
            let identity = self.processes[index].unwrap();
            if process(identity.pid).is_some_and(|(current, _)| current == identity) {
                self.processes[keep] = Some(identity);
                keep += 1;
            }
        }
        self.count = keep;
        if self.count == 0 {
            return;
        }
        #[cfg(target_os = "linux")]
        if self.proc_children && self.refresh_via_children() {
            return;
        }
        loop {
            let previous = self.count;
            visit_processes(|pid| {
                if pid == self.watchdog || self.count == CAPACITY {
                    return;
                }
                let Some((child, parent)) = process(pid) else {
                    return;
                };
                let known = &self.processes[..self.count];
                if !known.contains(&Some(child))
                    && known.iter().flatten().any(|identity| {
                        identity.pid == parent
                            && process(parent).is_some_and(|(current, _)| current == *identity)
                    })
                {
                    self.push(child);
                }
            });
            if previous == self.count || self.count == CAPACITY {
                break;
            }
        }
    }

    #[cfg(target_os = "linux")]
    unsafe fn refresh_via_children(&mut self) -> bool {
        let mut index = 0;
        while index < self.count && self.count < CAPACITY {
            let parent = self.processes[index].unwrap();
            index += 1;
            let ok = visit_children(parent.pid, |pid| {
                if pid == self.watchdog || self.count == CAPACITY {
                    return;
                }
                let Some((child, actual_parent)) = process(pid) else {
                    return;
                };
                if actual_parent != parent.pid {
                    return;
                }
                let known = &self.processes[..self.count];
                if !known.contains(&Some(child)) {
                    self.push(child);
                }
            });
            if !ok {
                return false;
            }
        }
        true
    }

    pub(super) unsafe fn terminate(&mut self) {
        self.refresh();
        for identity in self.processes[..self.count].iter().flatten().rev() {
            if process(identity.pid).is_some_and(|(current, _)| current == *identity) {
                libc::kill(identity.pid, libc::SIGKILL);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn number(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    bytes.iter().try_fold(0u64, |value, digit| {
        digit
            .is_ascii_digit()
            .then(|| value.checked_mul(10)?.checked_add(u64::from(*digit - b'0')))
            .flatten()
    })
}

#[cfg(target_os = "linux")]
fn format_u32(mut value: u32, buffer: &mut [u8; 10]) -> &[u8] {
    let mut start = buffer.len();
    loop {
        start -= 1;
        buffer[start] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    &buffer[start..]
}

#[cfg(target_os = "linux")]
fn last_errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

#[cfg(target_os = "linux")]
unsafe fn has_proc_children() -> bool {
    let fd = libc::open(
        c"/proc/thread-self/children".as_ptr(),
        libc::O_RDONLY | libc::O_CLOEXEC,
    );
    if fd < 0 {
        return false;
    }
    libc::close(fd);
    true
}

#[cfg(target_os = "linux")]
unsafe fn visit_children(pid: pid_t, mut visit: impl FnMut(pid_t)) -> bool {
    if pid <= 0 {
        return true;
    }
    let mut digits_buf = [0u8; 10];
    let digits = format_u32(pid as u32, &mut digits_buf);
    let mut path = [0u8; 32];
    path[..6].copy_from_slice(b"/proc/");
    path[6..6 + digits.len()].copy_from_slice(digits);
    path[6 + digits.len()..12 + digits.len()].copy_from_slice(b"/task\0");
    let dir_fd = libc::open(
        path.as_ptr().cast(),
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
    );
    if dir_fd < 0 {
        let err = last_errno();
        return err == libc::ENOENT || err == libc::ESRCH;
    }
    let mut ok = true;
    let mut dir_buf = [0u8; 4096];
    let mut read_buf = [0u8; 1024];
    loop {
        let read = libc::syscall(
            libc::SYS_getdents64,
            dir_fd,
            dir_buf.as_mut_ptr(),
            dir_buf.len(),
        );
        if read <= 0 {
            if read < 0 && last_errno() == libc::EINTR {
                continue;
            }
            break;
        }
        let mut offset = 0;
        while offset + 19 < read as usize {
            let len = u16::from_ne_bytes([dir_buf[offset + 16], dir_buf[offset + 17]]) as usize;
            if len <= 19 || offset + len > read as usize {
                break;
            }
            let raw = &dir_buf[offset + 19..offset + len];
            offset += len;
            let Some(end) = raw.iter().position(|byte| *byte == 0) else {
                continue;
            };
            let tid_bytes = &raw[..end];
            if tid_bytes.is_empty()
                || tid_bytes.len() > 10
                || !tid_bytes.iter().all(u8::is_ascii_digit)
            {
                continue;
            }
            let mut rel = [0u8; 24];
            rel[..tid_bytes.len()].copy_from_slice(tid_bytes);
            rel[tid_bytes.len()..tid_bytes.len() + 10].copy_from_slice(b"/children\0");
            let child_fd = libc::openat(
                dir_fd,
                rel.as_ptr().cast(),
                libc::O_RDONLY | libc::O_CLOEXEC,
            );
            if child_fd < 0 {
                let err = last_errno();
                if err == libc::ENOENT || err == libc::ESRCH {
                    continue;
                }
                ok = false;
                break;
            }
            let mut value: u64 = 0;
            let mut has_digit = false;
            loop {
                let n = libc::read(child_fd, read_buf.as_mut_ptr().cast(), read_buf.len());
                if n < 0 {
                    if last_errno() == libc::EINTR {
                        continue;
                    }
                    break;
                }
                if n == 0 {
                    break;
                }
                for &byte in &read_buf[..n as usize] {
                    if byte.is_ascii_digit() {
                        value = value
                            .saturating_mul(10)
                            .saturating_add(u64::from(byte - b'0'));
                        has_digit = true;
                    } else if has_digit {
                        if let Ok(child) = pid_t::try_from(value) {
                            if child > 0 {
                                visit(child);
                            }
                        }
                        value = 0;
                        has_digit = false;
                    }
                }
            }
            if has_digit {
                if let Ok(child) = pid_t::try_from(value) {
                    if child > 0 {
                        visit(child);
                    }
                }
            }
            libc::close(child_fd);
        }
        if !ok {
            break;
        }
    }
    libc::close(dir_fd);
    ok
}

#[cfg(target_os = "linux")]
unsafe fn process(pid: pid_t) -> Option<(Identity, pid_t)> {
    if pid <= 0 {
        return None;
    }
    let mut digits_buf = [0u8; 10];
    let digits = format_u32(pid as u32, &mut digits_buf);
    let mut path = *b"/proc/0000000000/stat\0";
    path[6..6 + digits.len()].copy_from_slice(digits);
    path[6 + digits.len()..12 + digits.len()].copy_from_slice(b"/stat\0");
    let fd = libc::open(path.as_ptr().cast(), libc::O_RDONLY | libc::O_CLOEXEC);
    if fd < 0 {
        return None;
    }
    let mut buffer = [0; 1024];
    let read = libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len());
    libc::close(fd);
    let bytes = buffer.get(..usize::try_from(read).ok()?)?;
    let end = bytes.iter().rposition(|byte| *byte == b')')?;
    let mut fields = bytes.get(end + 2..)?.split(|byte| *byte == b' ');
    fields.next()?;
    let parent = number(fields.next()?)? as pid_t;
    let birth = number(fields.nth(17)?)?;
    Some((Identity { pid, birth }, parent))
}

#[cfg(target_os = "linux")]
unsafe fn visit_processes(mut visit: impl FnMut(pid_t)) {
    let fd = libc::open(
        c"/proc".as_ptr(),
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
    );
    if fd < 0 {
        return;
    }
    let mut buffer = [0u8; 8192];
    loop {
        let read = libc::syscall(libc::SYS_getdents64, fd, buffer.as_mut_ptr(), buffer.len());
        if read <= 0 {
            break;
        }
        let mut offset = 0;
        while offset + 19 < read as usize {
            let len = u16::from_ne_bytes([buffer[offset + 16], buffer[offset + 17]]) as usize;
            if len <= 19 || offset + len > read as usize {
                break;
            }
            let name = &buffer[offset + 19..offset + len];
            if let Some(pid) = name
                .iter()
                .position(|byte| *byte == 0)
                .and_then(|end| number(&name[..end]))
                .and_then(|pid| pid_t::try_from(pid).ok())
            {
                visit(pid);
            }
            offset += len;
        }
    }
    libc::close(fd);
}

#[cfg(target_os = "macos")]
unsafe fn process(pid: pid_t) -> Option<(Identity, pid_t)> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    if libc::proc_pidinfo(
        pid,
        libc::PROC_PIDTBSDINFO,
        0,
        info.as_mut_ptr().cast(),
        size,
    ) != size
    {
        return None;
    }
    let info = info.assume_init();
    let birth = info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec;
    Some((Identity { pid, birth }, info.pbi_ppid as pid_t))
}

#[cfg(target_os = "macos")]
unsafe fn visit_processes(mut visit: impl FnMut(pid_t)) {
    let mut pids = [0; CAPACITY];
    let size = std::mem::size_of_val(&pids) as libc::c_int;
    let count = libc::proc_listallpids(pids.as_mut_ptr().cast(), size).max(0) as usize;
    for pid in pids.into_iter().take(count).filter(|pid| *pid > 0) {
        visit(pid);
    }
}
