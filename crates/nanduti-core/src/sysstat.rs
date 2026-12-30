//! Host and process stats read in-process: no `ps` or `vm_stat` forks.

use serde::Serialize;

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Host {
    pub load1: f64,
    pub cpus: usize,
    pub mem_total: u64,
    pub mem_used: u64,
}

#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq)]
pub struct Proc {
    /// Total CPU time in nanoseconds, including reaped children.
    pub cpu_ns: u64,
    pub rss: u64,
}

pub fn host() -> Host {
    let mut load = [0f64; 3];
    // SAFETY: getloadavg writes at most 3 doubles into the buffer.
    let n = unsafe { libc::getloadavg(load.as_mut_ptr(), 3) };
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let memory = crate::usage::memory();
    Host {
        load1: if n > 0 { load[0] } else { 0.0 },
        cpus,
        mem_total: memory.total,
        mem_used: memory.used,
    }
}

/// Stats summed over `pid` and its descendants.
pub fn tree(pid: i32) -> Proc {
    let mut total = Proc::default();
    let mut stack = vec![pid];
    let mut seen = 0;
    while let Some(p) = stack.pop() {
        seen += 1;
        if seen > 4096 {
            break;
        }
        let s = one(p);
        total.cpu_ns += s.cpu_ns;
        total.rss += s.rss;
        stack.extend(children(p));
    }
    total
}

pub fn alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks that the process exists.
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(target_os = "macos")]
pub(crate) fn sysctl_u64(name: &str) -> u64 {
    let Ok(c) = std::ffi::CString::new(name) else { return 0 };
    let mut v: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: the buffer is a u64 and len holds its size.
    let r = unsafe {
        libc::sysctlbyname(
            c.as_ptr(),
            (&mut v as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 {
        return 0;
    }
    // 32-bit values fill only the low bytes.
    if len == 4 { v & 0xffff_ffff } else { v }
}

#[cfg(target_os = "macos")]
fn c_size<T>() -> i32 {
    i32::try_from(std::mem::size_of::<T>()).unwrap_or(i32::MAX)
}

/// The parent pid, or 0 when unknown.
#[cfg(target_os = "macos")]
pub fn ppid(pid: i32) -> i32 {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = c_size::<libc::proc_bsdinfo>();
    // SAFETY: info is a zeroed proc_bsdinfo of the size passed.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if n != size {
        0
    } else {
        i32::try_from(info.pbi_ppid).unwrap_or(0)
    }
}

/// The parent pid, or 0 when unknown.
#[cfg(target_os = "linux")]
pub fn ppid(pid: i32) -> i32 {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            s.rsplit_once(')')
                .and_then(|(_, r)| r.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

/// A running process named `name` whose executable is not `except`.
pub fn other_program(name: &str, except: &std::path::Path) -> Option<i32> {
    let except = std::fs::canonicalize(except).unwrap_or_else(|_| except.to_path_buf());
    exe_paths().into_iter().find_map(|(pid, exe)| {
        let named = exe.file_name().is_some_and(|f| f == name);
        let same = std::fs::canonicalize(&exe).unwrap_or(exe) == except;
        (named && !same).then_some(pid)
    })
}

#[cfg(target_os = "macos")]
fn exe_paths() -> Vec<(i32, std::path::PathBuf)> {
    let mut pids = vec![0i32; 8192];
    let bytes = i32::try_from(pids.len() * std::mem::size_of::<i32>()).unwrap_or(0);
    // SAFETY: pids holds `bytes` bytes of pid slots.
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    pids.truncate(usize::try_from(n).unwrap_or(0).min(pids.len()));
    pids.into_iter()
        .filter(|p| *p > 0)
        .filter_map(|pid| {
            let mut buf = vec![0u8; 4096];
            let size = u32::try_from(buf.len()).unwrap_or(0);
            // SAFETY: buf holds `size` bytes.
            let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), size) };
            let len = usize::try_from(len).ok().filter(|l| *l > 0)?;
            buf.truncate(len);
            Some((
                pid,
                std::path::PathBuf::from(String::from_utf8_lossy(&buf).into_owned()),
            ))
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn exe_paths() -> Vec<(i32, std::path::PathBuf)> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| {
            let pid: i32 = e.file_name().to_str()?.parse().ok()?;
            Some((pid, std::fs::read_link(e.path().join("exe")).ok()?))
        })
        .collect()
}

/// `pid` and its ancestors, nearest first, up to init.
pub fn ancestry(pid: i32) -> Vec<i32> {
    let mut out = Vec::new();
    let mut p = pid;
    while p > 1 && out.len() < 128 {
        out.push(p);
        p = ppid(p);
    }
    out
}

#[cfg(target_os = "macos")]
fn one(pid: i32) -> Proc {
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = c_size::<libc::proc_taskinfo>();
    // SAFETY: info is a zeroed proc_taskinfo of the size passed.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            (&mut info as *mut libc::proc_taskinfo).cast(),
            size,
        )
    };
    if n != size {
        return Proc::default();
    }
    let (numer, denom) = timebase();
    let mut usage: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    // SAFETY: usage holds the buffer required by RUSAGE_INFO_V2.
    let r = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, std::ptr::from_mut(&mut usage).cast()) };
    let child_ticks = if r == 0 {
        usage.ri_child_user_time + usage.ri_child_system_time
    } else {
        0
    };
    let ticks = info.pti_total_user + info.pti_total_system + child_ticks;
    Proc {
        cpu_ns: ticks.saturating_mul(numer) / denom.max(1),
        rss: info.pti_resident_size,
    }
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct MachTimebase {
    numer: u32,
    denom: u32,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn mach_timebase_info(info: *mut MachTimebase) -> i32;
}

#[cfg(target_os = "macos")]
fn timebase() -> (u64, u64) {
    // Task times are in mach absolute time units on Apple Silicon.
    let mut tb = MachTimebase { numer: 0, denom: 0 };
    // SAFETY: tb is a valid out pointer.
    let r = unsafe { mach_timebase_info(&mut tb) };
    if r != 0 || tb.denom == 0 {
        (1, 1)
    } else {
        (u64::from(tb.numer), u64::from(tb.denom))
    }
}

#[cfg(target_os = "macos")]
fn children(pid: i32) -> Vec<i32> {
    let mut buf = vec![0i32; 256];
    let bytes = i32::try_from(buf.len() * std::mem::size_of::<i32>()).unwrap_or(0);
    // SAFETY: buf holds `bytes` bytes of pid slots.
    let n = unsafe { libc::proc_listchildpids(pid, buf.as_mut_ptr().cast(), bytes) };
    if n <= 0 {
        return Vec::new();
    }
    // proc_listchildpids returns a count of pids, not bytes.
    buf.truncate(usize::try_from(n).unwrap_or(0).min(buf.len()));
    buf.retain(|p| *p > 0);
    buf
}

#[cfg(target_os = "linux")]
fn one(pid: i32) -> Proc {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return Proc::default();
    };
    let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else {
        return Proc::default();
    };
    let f: Vec<&str> = rest.split_whitespace().collect();
    // Fields after ")" start at index 3 (state), so utime=14 is f[11].
    let num = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    // SAFETY: sysconf has no preconditions.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1).unsigned_abs();
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1).unsigned_abs();
    Proc {
        cpu_ns: (num(11) + num(12) + num(13) + num(14)) * 1_000_000_000 / hz,
        rss: num(21) * page,
    }
}

#[cfg(target_os = "linux")]
fn children(pid: i32) -> Vec<i32> {
    let mut out = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return out;
    };
    for e in dir.flatten() {
        let Some(p) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{p}/stat")) else {
            continue;
        };
        let ppid = stat
            .rsplit_once(')')
            .and_then(|(_, r)| r.split_whitespace().nth(1))
            .and_then(|v| v.parse::<i32>().ok());
        if ppid == Some(pid) {
            out.push(p);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn other_program_finds_a_named_binary_but_not_the_excepted_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Unique per run: a concurrent run of this test elsewhere spawns its own probe.
        let suffix = dir.path().file_name().expect("tempdir name").to_string_lossy();
        let name = format!("nanduti-probe{suffix}");
        let named = dir.path().join(&name);
        // Not coreutils: uutils (Ubuntu 26.04) is multicall and exits under an unknown name.
        // Copied by a child: a write handle here could be inherited by another
        // test's fork, and Linux will not run a file that is open for writing.
        assert!(
            std::process::Command::new("cp")
                .arg("/bin/bash")
                .arg(&named)
                .status()
                .is_ok_and(|s| s.success())
        );
        // macOS kills a copied system binary that keeps its platform signature.
        #[cfg(target_os = "macos")]
        assert!(
            std::process::Command::new("codesign")
                .args(["-f", "-s", "-"])
                .arg(&named)
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        );
        let mut child = std::process::Command::new(&named)
            .args(["-c", "read -r _"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn");
        let pid = i32::try_from(child.id()).expect("pid");
        // The child shows up under its own name only once it has exec'd.
        let start = std::time::Instant::now();
        let mut found = None;
        while found.is_none() && start.elapsed() < std::time::Duration::from_secs(10) {
            assert_eq!(child.try_wait().expect("wait"), None, "the probe exited");
            std::thread::sleep(std::time::Duration::from_millis(20));
            found = other_program(&name, std::path::Path::new("/nonexistent"));
        }
        let excepted = other_program(&name, &named);
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(found, Some(pid));
        assert_eq!(excepted, None);
    }

    #[test]
    fn own_process_has_stats() {
        let me = i32::try_from(std::process::id()).expect("pid");
        assert!(alive(me));
        let p = tree(me);
        assert!(p.rss > 0);
        let h = host();
        assert!(h.cpus >= 1);
        assert!(h.mem_total > 0);
    }

    #[test]
    fn host_memory_matches_monitor() {
        let h = host();
        let m = crate::usage::memory();
        assert_eq!(h.mem_total, m.total);
        assert!(h.mem_used <= h.mem_total);
        assert!(
            h.mem_used.abs_diff(m.used) <= m.total / 20,
            "header used {}, monitor used {}",
            h.mem_used,
            m.used
        );
    }

    #[test]
    fn tree_counts_reaped_children_cpu_time() {
        use std::io::BufRead;
        use std::process::{Command, Stdio};

        let mut child = Command::new("sh")
            .args([
                "-c",
                "(i=0; while [ $i -lt 200000 ]; do i=$((i + 1)); done); echo ready; read -r _ || :",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn shell");
        let pid = i32::try_from(child.id()).expect("pid");
        let mut stdout = std::io::BufReader::new(child.stdout.take().expect("stdout"));
        let mut line = String::new();
        let read = stdout.read_line(&mut line);
        let cpu_ns = tree(pid).cpu_ns;
        drop(child.stdin.take());
        let status = child.wait().expect("wait");
        assert!(status.success());
        assert!(read.is_ok());
        assert_eq!(line.trim(), "ready");
        assert!(cpu_ns >= 50_000_000, "tree CPU time {cpu_ns} ns");
    }

    #[test]
    fn ancestry_reaches_parent() {
        let me = i32::try_from(std::process::id()).unwrap();
        let chain = ancestry(me);
        assert_eq!(chain[0], me);
        assert_eq!(
            chain.get(1).copied(),
            Some(i32::try_from(std::os::unix::process::parent_id()).unwrap())
        );
    }

    #[test]
    fn dead_pid_is_not_alive() {
        assert!(!alive(0));
        assert!(!alive(-5));
    }
}
