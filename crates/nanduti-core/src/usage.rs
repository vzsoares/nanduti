//! Machine-wide CPU, memory and swap usage, read through host calls on
//! macOS and /proc on Linux; never by forking `top`, `vm_stat` or `sysctl`.

/// Cumulative CPU time of one core or of all of them, in clock ticks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ticks {
    pub user: u64,
    pub nice: u64,
    pub system: u64,
    pub idle: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cpu {
    pub total: Ticks,
    pub cores: Vec<Ticks>,
}

/// Percent of the interval a core (or the machine) was busy.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Busy {
    /// User time, niced time included.
    pub user: f64,
    pub system: f64,
}

impl Busy {
    pub fn total(&self) -> f64 {
        self.user + self.system
    }
}

/// Busy share between two readings; zero when no time passed.
pub fn busy(before: &Ticks, after: &Ticks) -> Busy {
    let user = delta(before.user, after.user) + delta(before.nice, after.nice);
    let system = delta(before.system, after.system);
    let idle = delta(before.idle, after.idle);
    let all = user + system + idle;
    if all == 0 {
        return Busy::default();
    }
    let pct = |v: u64| to_f64(v) * 100.0 / to_f64(all);
    Busy {
        user: pct(user),
        system: pct(system),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Pressure {
    Normal,
    Warning,
    Critical,
    /// Linux PSI: percent of the last 10 s some task stalled on memory.
    Stall(f64),
}

/// Bytes. Fields a platform does not report stay zero.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Memory {
    pub total: u64,
    pub used: u64,
    pub app: u64,
    pub wired: u64,
    pub compressed: u64,
    pub cached: u64,
    pub free: u64,
    pub swap_total: u64,
    pub swap_used: u64,
    pub pressure: Option<Pressure>,
}

/// Bytes of the filesystem holding a path, as `df` counts them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Disk {
    pub total: u64,
    /// Space an unprivileged user can still write (`df` Avail).
    pub free: u64,
}

pub fn disk_from(blocks: u64, avail: u64, block: u64) -> Disk {
    Disk {
        total: blocks.saturating_mul(block),
        free: avail.saturating_mul(block),
    }
}

/// statfs rather than statvfs: macOS statvfs counts blocks in 32 bits.
#[cfg(target_os = "macos")]
pub fn disk(path: &std::path::Path) -> Option<Disk> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: an all-zero statfs is a valid value.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: c is a NUL-terminated path and st a valid out pointer.
    let r = unsafe { libc::statfs(c.as_ptr(), &mut st) };
    (r == 0).then(|| disk_from(st.f_blocks, st.f_bavail, u64::from(st.f_bsize)))
}

#[cfg(target_os = "linux")]
pub fn disk(path: &std::path::Path) -> Option<Disk> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: an all-zero statvfs is a valid value.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: c is a NUL-terminated path and st a valid out pointer.
    let r = unsafe { libc::statvfs(c.as_ptr(), &mut st) };
    (r == 0).then(|| disk_from(u64::from(st.f_blocks), u64::from(st.f_bavail), u64::from(st.f_frsize)))
}

/// Counter growth. macOS per-core ticks are u32 summed into the total, so a
/// drop is read as a 32-bit wrap when small mod 2^32, and as no time otherwise.
fn delta(before: u64, after: u64) -> u64 {
    if after >= before {
        return after - before;
    }
    let d = after.wrapping_sub(before) & 0xffff_ffff;
    if d < 1 << 31 { d } else { 0 }
}

fn to_f64(v: u64) -> f64 {
    // Exact below 2^53, far beyond any tick or byte count read here.
    let hi = u32::try_from(v >> 32).unwrap_or(u32::MAX);
    let lo = u32::try_from(v & 0xffff_ffff).unwrap_or(0);
    f64::from(hi) * 4_294_967_296.0 + f64::from(lo)
}

/// 1, 5 and 15 minute load averages.
pub fn load() -> [f64; 3] {
    let mut l = [0f64; 3];
    // SAFETY: getloadavg writes at most 3 doubles into the buffer.
    let n = unsafe { libc::getloadavg(l.as_mut_ptr(), 3) };
    if n < 3 { [0.0; 3] } else { l }
}

/// Parses `/proc/stat`: the `cpu` line and each `cpuN` line.
pub fn parse_proc_stat(text: &str) -> Cpu {
    let mut cpu = Cpu::default();
    for line in text.lines() {
        let mut f = line.split_whitespace();
        let Some(name) = f.next() else { continue };
        if !name.starts_with("cpu") {
            continue;
        }
        let v: Vec<u64> = f.map(|x| x.parse().unwrap_or(0)).collect();
        let at = |i: usize| v.get(i).copied().unwrap_or(0);
        // user nice system idle iowait irq softirq steal; guest time is already in user.
        let t = Ticks {
            user: at(0),
            nice: at(1),
            system: at(2) + at(5) + at(6) + at(7),
            idle: at(3) + at(4),
        };
        if name == "cpu" {
            cpu.total = t;
        } else {
            cpu.cores.push(t);
        }
    }
    cpu
}

/// Parses `/proc/meminfo`; swap and pressure included, no wired or compressed.
pub fn parse_meminfo(text: &str) -> Memory {
    let field = |k: &str| -> u64 {
        text.lines()
            .find_map(|l| l.strip_prefix(k)?.strip_prefix(':'))
            .and_then(|r| r.split_whitespace().next()?.parse::<u64>().ok())
            .unwrap_or(0)
            * 1024
    };
    let total = field("MemTotal");
    let free = field("MemFree");
    let cached = (field("Buffers") + field("Cached") + field("SReclaimable")).saturating_sub(field("Shmem"));
    let swap_total = field("SwapTotal");
    Memory {
        total,
        used: total.saturating_sub(field("MemAvailable")),
        app: total.saturating_sub(free).saturating_sub(cached),
        cached,
        free,
        swap_total,
        swap_used: swap_total.saturating_sub(field("SwapFree")),
        ..Memory::default()
    }
}

/// The `some avg10` value of `/proc/pressure/memory`.
pub fn parse_psi(text: &str) -> Option<f64> {
    text.lines()
        .find_map(|l| l.strip_prefix("some "))?
        .split_whitespace()
        .find_map(|kv| kv.strip_prefix("avg10="))?
        .parse()
        .ok()
}

/// Page counts from `host_statistics64`, split the way Activity Monitor does.
#[derive(Debug, Clone, Copy, Default)]
pub struct VmPages {
    pub free: u64,
    pub speculative: u64,
    pub wired: u64,
    pub compressor: u64,
    pub internal: u64,
    pub external: u64,
    pub purgeable: u64,
}

pub fn memory_from_pages(total: u64, page: u64, p: &VmPages) -> Memory {
    let app = p.internal.saturating_sub(p.purgeable) * page;
    let wired = p.wired * page;
    let compressed = p.compressor * page;
    Memory {
        total,
        used: (app + wired + compressed).min(total),
        app,
        wired,
        compressed,
        cached: (p.external + p.purgeable) * page,
        free: (p.free + p.speculative) * page,
        ..Memory::default()
    }
}

/// `kern.memorystatus_vm_pressure_level`: 1 normal, 2 warning, 4 critical.
pub fn pressure_level(level: u64) -> Option<Pressure> {
    match level {
        1 => Some(Pressure::Normal),
        2 => Some(Pressure::Warning),
        4 => Some(Pressure::Critical),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
pub fn cpu() -> Cpu {
    std::fs::read_to_string("/proc/stat")
        .map(|s| parse_proc_stat(&s))
        .unwrap_or_default()
}

#[cfg(target_os = "linux")]
pub fn memory() -> Memory {
    let mut m = std::fs::read_to_string("/proc/meminfo")
        .map(|s| parse_meminfo(&s))
        .unwrap_or_default();
    m.pressure = std::fs::read_to_string("/proc/pressure/memory")
        .ok()
        .and_then(|s| parse_psi(&s))
        .map(Pressure::Stall);
    m
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn mach_host_self() -> libc::mach_port_t;
    static mach_task_self_: libc::mach_port_t;
}

/// Each `mach_host_self` call adds a reference to the port, so take it once.
#[cfg(target_os = "macos")]
fn host_port() -> libc::mach_port_t {
    static PORT: std::sync::OnceLock<libc::mach_port_t> = std::sync::OnceLock::new();
    // SAFETY: mach_host_self has no preconditions.
    *PORT.get_or_init(|| unsafe { mach_host_self() })
}

#[cfg(target_os = "macos")]
pub fn cpu() -> Cpu {
    let mut ncpu: libc::natural_t = 0;
    let mut info: libc::processor_info_array_t = std::ptr::null_mut();
    let mut count: libc::mach_msg_type_number_t = 0;
    // SAFETY: all three are valid out pointers; the kernel allocates `info`.
    let r = unsafe {
        libc::host_processor_info(
            host_port(),
            libc::PROCESSOR_CPU_LOAD_INFO,
            &mut ncpu,
            &mut info,
            &mut count,
        )
    };
    if r != libc::KERN_SUCCESS || info.is_null() {
        return Cpu::default();
    }
    let len = usize::try_from(count).unwrap_or(0);
    // SAFETY: the kernel returned `count` integers at `info`.
    let raw = unsafe { std::slice::from_raw_parts(info, len) };
    let states = usize::try_from(libc::CPU_STATE_MAX).unwrap_or(4);
    let n = usize::try_from(ncpu).unwrap_or(0).min(len / states.max(1));
    let tick = |c: usize, s: libc::c_int| -> u64 {
        let i = c * states + usize::try_from(s).unwrap_or(0);
        u64::from(raw.get(i).map_or(0, |v| u32::from_ne_bytes(v.to_ne_bytes())))
    };
    let cores: Vec<Ticks> = (0..n)
        .map(|c| Ticks {
            user: tick(c, libc::CPU_STATE_USER),
            nice: tick(c, libc::CPU_STATE_NICE),
            system: tick(c, libc::CPU_STATE_SYSTEM),
            idle: tick(c, libc::CPU_STATE_IDLE),
        })
        .collect();
    let bytes = len * std::mem::size_of::<libc::integer_t>();
    // SAFETY: `info` is the kernel's allocation of `bytes` bytes, freed once.
    unsafe {
        libc::vm_deallocate(mach_task_self_, info.addr(), bytes);
    }
    let total = cores.iter().fold(Ticks::default(), |a, c| Ticks {
        user: a.user + c.user,
        nice: a.nice + c.nice,
        system: a.system + c.system,
        idle: a.idle + c.idle,
    });
    Cpu { total, cores }
}

#[cfg(target_os = "macos")]
pub fn memory() -> Memory {
    let total = crate::sysstat::sysctl_u64("hw.memsize");
    let page = crate::sysstat::sysctl_u64("hw.pagesize").max(1);
    // SAFETY: an all-zero vm_statistics64 is a valid value.
    let mut vm: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: vm holds HOST_VM_INFO64_COUNT integers; the kernel writes at most `count`.
    let r = unsafe {
        libc::host_statistics64(
            host_port(),
            libc::HOST_VM_INFO64,
            std::ptr::from_mut(&mut vm).cast(),
            &mut count,
        )
    };
    let mut m = if r == libc::KERN_SUCCESS {
        let p = VmPages {
            free: u64::from(vm.free_count),
            speculative: u64::from(vm.speculative_count),
            wired: u64::from(vm.wire_count),
            compressor: u64::from(vm.compressor_page_count),
            internal: u64::from(vm.internal_page_count),
            external: u64::from(vm.external_page_count),
            purgeable: u64::from(vm.purgeable_count),
        };
        memory_from_pages(total, page, &p)
    } else {
        Memory {
            total,
            ..Memory::default()
        }
    };
    let (swap_total, swap_used) = swap();
    m.swap_total = swap_total;
    m.swap_used = swap_used;
    m.pressure = pressure_level(crate::sysstat::sysctl_u64("kern.memorystatus_vm_pressure_level"));
    m
}

#[cfg(target_os = "macos")]
fn swap() -> (u64, u64) {
    let Ok(name) = std::ffi::CString::new("vm.swapusage") else {
        return (0, 0);
    };
    // SAFETY: an all-zero xsw_usage is a valid value.
    let mut x: libc::xsw_usage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::xsw_usage>();
    // SAFETY: the buffer is an xsw_usage and len holds its size.
    let r = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            std::ptr::from_mut(&mut x).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 { (0, 0) } else { (x.xsu_total, x.xsu_used) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAT: &str = "cpu  100 20 30 800 50 5 5 0 0 0\n\
cpu0 60 10 20 400 25 3 2 0 0 0\n\
cpu1 40 10 10 400 25 2 3 0 0 0\n\
intr 12345\nctxt 999\n";

    #[test]
    fn proc_stat_folds_irq_into_system_and_iowait_into_idle() {
        let c = parse_proc_stat(STAT);
        assert_eq!(
            c.total,
            Ticks {
                user: 100,
                nice: 20,
                system: 40,
                idle: 850
            }
        );
        assert_eq!(c.cores.len(), 2);
        assert_eq!(c.cores[1].system, 15);
    }

    #[test]
    fn busy_splits_user_and_system_over_the_interval() {
        let a = Ticks {
            user: 100,
            nice: 0,
            system: 50,
            idle: 850,
        };
        let b = Ticks {
            user: 130,
            nice: 10,
            system: 60,
            idle: 900,
        };
        let u = busy(&a, &b);
        assert!((u.user - 40.0).abs() < 1e-9);
        assert!((u.system - 10.0).abs() < 1e-9);
        assert!((u.total() - 50.0).abs() < 1e-9);
        assert_eq!(busy(&b, &b), Busy::default());
        // A counter that went backwards reads as no time, not a huge one.
        assert_eq!(busy(&b, &a), Busy::default());
        // One core's u32 idle counter wrapped inside a summed total.
        let before = Ticks {
            idle: (1 << 32) + 850,
            ..a
        };
        let after = Ticks { idle: 900, ..b };
        let w = busy(&before, &after);
        assert!((w.total() - 50.0).abs() < 1e-9);
    }

    #[test]
    fn meminfo_reads_used_cached_and_swap() {
        let text = "MemTotal:       16000000 kB\nMemFree:         2000000 kB\n\
MemAvailable:    9000000 kB\nBuffers:          500000 kB\nCached:          5000000 kB\n\
SwapCached:        10000 kB\nShmem:            300000 kB\nSReclaimable:     800000 kB\n\
SwapTotal:       4000000 kB\nSwapFree:        3000000 kB\n";
        let m = parse_meminfo(text);
        let k = 1024;
        assert_eq!(m.total, 16_000_000 * k);
        assert_eq!(m.used, 7_000_000 * k);
        assert_eq!(m.cached, 6_000_000 * k);
        assert_eq!(m.app, 8_000_000 * k);
        assert_eq!(m.free, 2_000_000 * k);
        assert_eq!(m.swap_total, 4_000_000 * k);
        assert_eq!(m.swap_used, 1_000_000 * k);
        assert_eq!(parse_meminfo(""), Memory::default());
    }

    #[test]
    fn psi_reads_some_avg10() {
        let text = "some avg10=2.50 avg60=1.00 avg300=0.20 total=123\n\
full avg10=0.75 avg60=0.10 avg300=0.00 total=45\n";
        assert_eq!(parse_psi(text), Some(2.5));
        assert_eq!(parse_psi("full avg10=1.00"), None);
    }

    #[test]
    fn pages_split_like_activity_monitor() {
        let p = VmPages {
            free: 100,
            speculative: 20,
            wired: 300,
            compressor: 200,
            internal: 1000,
            external: 400,
            purgeable: 50,
        };
        let m = memory_from_pages(1_000_000, 16, &p);
        assert_eq!(m.app, 950 * 16);
        assert_eq!(m.wired, 300 * 16);
        assert_eq!(m.compressed, 200 * 16);
        assert_eq!(m.cached, 450 * 16);
        assert_eq!(m.free, 120 * 16);
        assert_eq!(m.used, (950 + 300 + 200) * 16);
        assert_eq!(memory_from_pages(100, 16, &p).used, 100);
    }

    #[test]
    fn disk_multiplies_blocks_and_saturates() {
        assert_eq!(
            disk_from(1000, 250, 4096),
            Disk {
                total: 4_096_000,
                free: 1_024_000
            }
        );
        assert_eq!(disk_from(u64::MAX, 1, 4096).total, u64::MAX);
        assert_eq!(disk(std::path::Path::new("/nonexistent/nanduti")), None);
        assert_eq!(disk(std::path::Path::new("bad\0path")), None);
    }

    #[test]
    fn pressure_levels() {
        assert_eq!(pressure_level(1), Some(Pressure::Normal));
        assert_eq!(pressure_level(2), Some(Pressure::Warning));
        assert_eq!(pressure_level(4), Some(Pressure::Critical));
        assert_eq!(pressure_level(0), None);
    }

    #[test]
    fn live_readings_are_sane() {
        let c = cpu();
        assert!(!c.cores.is_empty());
        assert!(c.total.idle > 0);
        let m = memory();
        assert!(m.total > 0);
        assert!(m.used > 0 && m.used <= m.total);
        assert!(m.swap_used <= m.swap_total || m.swap_total == 0);
        assert!(load()[0] >= 0.0);
        let d = disk(&std::env::temp_dir()).expect("statfs of the temp dir");
        assert!(d.total > 0 && d.free <= d.total);
    }
}
