use std::time::Duration;

const MARKER: &str = "OPENMAX_RUN";

// Must run before spawning threads (env::set_var).
pub(crate) fn mark_run() {
    let start = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::set_var(MARKER, format!("{}-{start}", std::process::id()));
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Left {
    pub pid: u32,
    pub name: String,
    pub ports: Vec<u16>,
}

pub(crate) fn still_running() -> Vec<Left> {
    let Some(tag) = std::env::var_os(MARKER) else {
        return Vec::new();
    };
    let entry = [
        MARKER.as_bytes(),
        b"=",
        std::os::unix::ffi::OsStrExt::as_bytes(tag.as_os_str()),
    ]
    .concat();
    let mut left = platform::scan(&entry, std::process::id());
    for p in &mut left {
        p.name = open_max_core::text::one_line(&p.name);
    }
    left.sort_by_key(|p| p.pid);
    left
}

pub(crate) fn left_after_exit(settle: Duration) -> Vec<Left> {
    let first = still_running();
    if first.is_empty() {
        return first;
    }
    std::thread::sleep(settle);
    still_running()
        .into_iter()
        .filter(|p| first.iter().any(|f| f.pid == p.pid))
        .collect()
}

pub(crate) fn describe(p: &Left) -> String {
    if p.ports.is_empty() {
        return p.name.clone();
    }
    let ports: Vec<String> = p.ports.iter().map(u16::to_string).collect();
    format!("{}, listening on TCP {}", p.name, ports.join(", "))
}

pub(crate) fn stop_command(left: &[Left]) -> String {
    let pids: Vec<String> = left.iter().map(|p| p.pid.to_string()).collect();
    format!("kill {}", pids.join(" "))
}

pub(crate) fn exit_report(left: &[Left]) -> Vec<String> {
    if left.is_empty() {
        return Vec::new();
    }
    let mut lines = vec!["openmax: still running, started by this run's commands:".to_string()];
    lines.extend(
        left.iter()
            .map(|p| format!("  pid {}  {}", p.pid, describe(p))),
    );
    lines.push(format!("openmax: to stop them: {}", stop_command(left)));
    lines
}

#[cfg(target_os = "linux")]
mod platform {
    use super::Left;
    use std::path::Path;

    pub(super) fn scan(entry: &[u8], own: u32) -> Vec<Left> {
        std::fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let pid: u32 = e.file_name().to_str()?.parse().ok()?;
                let dir = e.path();
                let environ = std::fs::read(dir.join("environ")).ok()?;
                if pid == own || !environ.split(|&b| b == 0).any(|var| var == entry) {
                    return None;
                }
                let stat =
                    String::from_utf8_lossy(&std::fs::read(dir.join("stat")).ok()?).into_owned();
                let (head, rest) = stat.rsplit_once(')')?;
                let name = head.split_once(" (")?.1.to_string();
                if matches!(rest.split_whitespace().next(), Some("Z" | "X" | "x")) {
                    return None;
                }
                Some(Left {
                    pid,
                    name,
                    ports: listening_ports(&dir),
                })
            })
            .collect()
    }

    fn listening_ports(dir: &Path) -> Vec<u16> {
        let mut listening = std::collections::HashMap::new();
        for table in ["net/tcp", "net/tcp6"] {
            let text = std::fs::read_to_string(dir.join(table)).unwrap_or_default();
            for line in text.lines().skip(1) {
                let mut f = line.split_whitespace();
                let (Some(local), Some("0A"), Some(inode)) = (f.nth(1), f.nth(1), f.nth(5)) else {
                    continue;
                };
                let port = local
                    .rsplit(':')
                    .next()
                    .and_then(|p| u16::from_str_radix(p, 16).ok());
                if let (Some(port), Ok(inode)) = (port, inode.parse::<u64>()) {
                    listening.insert(inode, port);
                }
            }
        }
        let mut ports: Vec<u16> = std::fs::read_dir(dir.join("fd"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|fd| {
                let link = std::fs::read_link(fd.path()).ok()?;
                let inode = link
                    .to_str()?
                    .strip_prefix("socket:[")?
                    .strip_suffix(']')?
                    .parse::<u64>()
                    .ok()?;
                listening.get(&inode).copied()
            })
            .collect();
        ports.sort_unstable();
        ports.dedup();
        ports
    }
}

// Symbols resolved lazily via dlsym to stay under the launch import cap.
#[cfg(target_os = "macos")]
mod platform {
    use super::Left;
    use libc::{c_int, c_uint, c_void, size_t};

    type ListAllPids = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
    type Sysctl = unsafe extern "C" fn(
        *mut c_int,
        c_uint,
        *mut c_void,
        *mut size_t,
        *mut c_void,
        size_t,
    ) -> c_int;
    type PidFdInfo = unsafe extern "C" fn(c_int, c_int, c_int, *mut c_void, c_int) -> c_int;

    const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;
    const PROC_PIDFDSOCKETINFO: c_int = 3;
    // macOS `<sys/proc_info.h>` layout for `struct socket_fdinfo`.
    const SOCKET_FDINFO: usize = 792;
    const SOI_FAMILY: usize = 184;
    const SOI_KIND: usize = 256;
    const TCPSI_LPORT: usize = 268;
    const TCPSI_STATE: usize = 344;
    const SOCKINFO_TCP: i32 = 2;
    const TSI_S_LISTEN: i32 = 1;

    fn symbol<T>(name: &std::ffi::CStr) -> Option<T> {
        // SAFETY: `name` is NUL-terminated; null result means symbol absent.
        let found = unsafe { libc::dlsym(RTLD_DEFAULT, name.as_ptr()) };
        // SAFETY: callers supply the matching libSystem fn pointer type `T`.
        (!found.is_null()).then(|| unsafe { std::mem::transmute_copy::<*mut c_void, T>(&found) })
    }

    pub(super) fn scan(entry: &[u8], own: u32) -> Vec<Left> {
        let (Some(list), Some(sysctl)) = (
            symbol::<ListAllPids>(c"proc_listallpids"),
            symbol::<Sysctl>(c"sysctl"),
        ) else {
            return Vec::new();
        };
        let fdinfo = symbol::<PidFdInfo>(c"proc_pidfdinfo");
        // SAFETY: null buffer queries PID count only.
        let count = unsafe { list(std::ptr::null_mut(), 0) }.max(0) as usize;
        let mut pids = vec![0 as c_int; count + 64];
        let bytes = (pids.len() * std::mem::size_of::<c_int>()) as c_int;
        // SAFETY: buffer holds `bytes` bytes.
        let listed = unsafe { list(pids.as_mut_ptr().cast(), bytes) }.max(0) as usize;
        pids.truncate(listed.min(pids.len()));
        let argmax = arg_max(sysctl);
        pids.into_iter()
            .filter_map(|pid| u32::try_from(pid).ok().filter(|&p| p != 0 && p != own))
            .filter_map(|pid| {
                if !environment(sysctl, pid, argmax)?
                    .iter()
                    .any(|var| var.as_slice() == entry)
                {
                    return None;
                }
                let name = running_name(pid)?;
                let ports = fdinfo
                    .map(|info| listening_ports(info, pid))
                    .unwrap_or_default();
                Some(Left { pid, name, ports })
            })
            .collect()
    }

    fn arg_max(sysctl: Sysctl) -> usize {
        let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
        let (mut value, mut size) = (0 as c_int, std::mem::size_of::<c_int>());
        // SAFETY: `value` holds `size` bytes.
        let read = unsafe {
            sysctl(
                mib.as_mut_ptr(),
                2,
                (&raw mut value).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if read == 0 && value > 0 {
            value as usize
        } else {
            1 << 20
        }
    }

    fn environment(sysctl: Sysctl, pid: u32, argmax: usize) -> Option<Vec<Vec<u8>>> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as c_int];
        let (mut buf, mut size) = (vec![0u8; argmax], argmax);
        // SAFETY: `buf` holds `size` bytes.
        let read = unsafe {
            sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if read != 0 || size < 4 {
            return None;
        }
        let argc = i32::from_ne_bytes(buf[..4].try_into().ok()?).max(0) as usize;
        let mut strings = buf[4..size.min(buf.len())].split(|&b| b == 0);
        strings.next()?;
        let mut strings = strings.skip_while(|s| s.is_empty()).skip(argc);
        Some(
            strings
                .by_ref()
                .take_while(|s| !s.is_empty())
                .map(<[u8]>::to_vec)
                .collect(),
        )
    }

    fn running_name(pid: u32) -> Option<String> {
        // SAFETY: proc_bsdinfo is POD and valid zeroed.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as c_int;
        // SAFETY: `info` holds `size` bytes.
        let read = unsafe {
            libc::proc_pidinfo(
                pid as c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                (&raw mut info).cast(),
                size,
            )
        };
        if read != size || info.pbi_status == libc::SZOMB {
            return None;
        }
        let text = |chars: &[libc::c_char]| {
            let bytes: Vec<u8> = chars
                .iter()
                .take_while(|&&c| c != 0)
                .map(|&c| c as u8)
                .collect();
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let name = text(&info.pbi_name);
        Some(if name.is_empty() {
            text(&info.pbi_comm)
        } else {
            name
        })
    }

    fn listening_ports(fdinfo: PidFdInfo, pid: u32) -> Vec<u16> {
        // SAFETY: null buffer queries required byte count.
        let need = unsafe {
            libc::proc_pidinfo(
                pid as c_int,
                libc::PROC_PIDLISTFDS,
                0,
                std::ptr::null_mut(),
                0,
            )
        };
        let mut fds = vec![
            libc::proc_fdinfo {
                proc_fd: 0,
                proc_fdtype: 0
            };
            need.max(0) as usize / 8 + 16
        ];
        let bytes = (fds.len() * std::mem::size_of::<libc::proc_fdinfo>()) as c_int;
        // SAFETY: buffer holds `bytes` bytes.
        let read = unsafe {
            libc::proc_pidinfo(
                pid as c_int,
                libc::PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast(),
                bytes,
            )
        };
        fds.truncate(
            (read.max(0) as usize / std::mem::size_of::<libc::proc_fdinfo>()).min(fds.len()),
        );
        let mut ports: Vec<u16> = fds
            .iter()
            .filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_SOCKET as u32)
            .filter_map(|fd| {
                let mut info = [0u64; SOCKET_FDINFO / 8];
                // SAFETY: `info` holds SOCKET_FDINFO bytes.
                let read = unsafe {
                    fdinfo(
                        pid as c_int,
                        fd.proc_fd,
                        PROC_PIDFDSOCKETINFO,
                        info.as_mut_ptr().cast(),
                        SOCKET_FDINFO as c_int,
                    )
                };
                let bytes: Vec<u8> = info.iter().flat_map(|w| w.to_ne_bytes()).collect();
                let int = |at: usize| i32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap());
                let tcp = matches!(int(SOI_FAMILY), libc::AF_INET | libc::AF_INET6)
                    && int(SOI_KIND) == SOCKINFO_TCP;
                (read as usize == SOCKET_FDINFO && tcp && int(TCPSI_STATE) == TSI_S_LISTEN)
                    .then(|| u16::from_be(int(TCPSI_LPORT) as u16))
            })
            .collect();
        ports.sort_unstable();
        ports.dedup();
        ports
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    pub(super) fn scan(_: &[u8], _: u32) -> Vec<super::Left> {
        Vec::new()
    }
}
