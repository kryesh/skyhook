//! What a peer reads of its host's totals, which its connector tells the server.

use std::io;

use futures_util::FutureExt;
use skyhook_base::host::{Cpu, HostTotals, Permille, Storage};
use tokio::task::JoinHandle;

/// How busy every core has been, counted from boot in whatever ticks the system counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Counters {
    busy: u64,
    total: u64,
}

impl Counters {
    fn share_since(self, before: Self) -> Permille {
        let busy = self.busy.saturating_sub(before.busy);
        Permille::of(busy, self.total.saturating_sub(before.total))
    }
}

/// Reads this host's totals. Each processor share is over the time since the reading
/// before, the first over the time since the sampler was made. The storage is read off
/// the async workers, as a home directory on a network filesystem can block whoever asks
/// of it for as long as its server is gone: a reading shows it as it was last read, and
/// no read is begun while one is still out, so one that never ends holds back only the
/// storage figure, and holds one thread.
pub(crate) struct Sampler {
    /// The counters as last read: as the sampler was made, or as they stood at boot
    /// where that reading failed.
    before: Counters,
    storage: Option<Storage>,
    reading: Option<JoinHandle<io::Result<Storage>>>,
}

impl Sampler {
    /// A sampler whose first share is since now, its first read of the storage begun.
    pub(crate) fn new() -> Self {
        let before = system::counters().map(|(counters, _)| counters);
        let mut sampler = Self {
            before: before.unwrap_or_default(),
            storage: None,
            reading: None,
        };
        sampler.storage();
        sampler
    }

    /// The totals now.
    pub(crate) fn sample(&mut self) -> io::Result<HostTotals> {
        let (counters, cores) = system::counters()?;
        let cpu = Cpu {
            share: self.share(counters),
            cores,
            load: system::load()?,
        };
        Ok(HostTotals {
            cpu,
            memory: system::memory()?,
            storage: self.storage(),
        })
    }

    /// The share of `now` since the counters as last read, which `now` then is.
    fn share(&mut self, now: Counters) -> Permille {
        let share = now.share_since(self.before);
        self.before = now;
        share
    }

    /// The storage as last read, a read of it begun where none is out.
    fn storage(&mut self) -> Option<Storage> {
        let finished = self.reading.take_if(|reading| reading.is_finished());
        if let Some(Ok(Ok(storage))) = finished.and_then(FutureExt::now_or_never) {
            self.storage = Some(storage);
        }
        if self.reading.is_none()
            && let Some(home) = std::env::home_dir()
        {
            let read = move || system::storage(&home);
            self.reading = Some(skyhook_base::spawn_blocking(read));
        }
        self.storage.clone()
    }
}

#[cfg(unix)]
mod system {
    use std::{ffi::CString, io, os::unix::ffi::OsStrExt as _, path::Path};

    use skyhook_base::host::{Load, Memory, Storage};

    use super::Counters;

    pub(super) fn counters() -> io::Result<(Counters, u16)> {
        stat(&std::fs::read_to_string("/proc/stat")?)
    }

    pub(super) fn load() -> io::Result<Option<Load>> {
        let text = std::fs::read_to_string("/proc/loadavg")?;
        let first = text.split_whitespace().next().unwrap_or_default();
        let average: f64 = first.parse().map_err(|_| unreadable("loadavg"))?;
        let hundredths = (average * 100.0).round() as u32;
        Ok(Some(Load(hundredths)))
    }

    pub(super) fn memory() -> io::Result<Memory> {
        meminfo(&std::fs::read_to_string("/proc/meminfo")?)
    }

    pub(super) fn storage(path: &Path) -> io::Result<Storage> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: an all-zero `statvfs` is a valid value of it, and `stat` is written whole.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `path` is a valid C string and `stat` a writable `statvfs`.
        if unsafe { libc::statvfs(path.as_ptr(), &raw mut stat) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let (blocks, free, size): (u64, u64, u64) = (stat.f_blocks, stat.f_bfree, stat.f_frsize);
        Ok(Storage {
            used: blocks.saturating_sub(free) * size,
            total: blocks * size,
        })
    }

    pub(super) fn unreadable(file: &str) -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("/proc/{file} is unreadable"),
        )
    }

    /// The counters of every core together, and how many cores there are, as Linux's
    /// `/proc/stat` gives them. A guest's time is counted in its user time already.
    pub(super) fn stat(text: &str) -> io::Result<(Counters, u16)> {
        let mut lines = text.lines();
        let first = lines.next().and_then(|line| line.strip_prefix("cpu "));
        let fields: Option<Vec<u64>> = first.map(|line| {
            let fields = line.split_whitespace().take(8);
            fields.map_while(|field| field.parse().ok()).collect()
        });
        let Some([user, nice, system, idle, iowait, irq, softirq, steal]) =
            fields.and_then(|fields| <[u64; 8]>::try_from(fields).ok())
        else {
            return Err(unreadable("stat"));
        };
        let total = user + nice + system + idle + iowait + irq + softirq + steal;
        let core = |line: &&str| {
            let number = line.strip_prefix("cpu");
            number.is_some_and(|number| number.starts_with(|first: char| first.is_ascii_digit()))
        };
        let cores = u16::try_from(lines.filter(core).count()).unwrap_or(u16::MAX);
        let busy = total - idle - iowait;
        Ok((Counters { busy, total }, cores))
    }

    /// The memory and swap in use, as Linux's `/proc/meminfo` gives them: what is not
    /// available of the memory, and what is not free of the swap.
    pub(super) fn meminfo(text: &str) -> io::Result<Memory> {
        let field = |name: &str| {
            let line = text
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'));
            let kib =
                line.and_then(|line| line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok());
            kib.map(|kib| kib * 1024)
                .ok_or_else(|| unreadable("meminfo"))
        };
        let total = field("MemTotal")?;
        let swap = field("SwapTotal")?.saturating_sub(field("SwapFree")?);
        Ok(Memory {
            used: total.saturating_sub(field("MemAvailable")?),
            total,
            swap: Some(swap),
        })
    }
}

#[cfg(windows)]
mod system {
    use std::{io, os::windows::ffi::OsStrExt as _, path::Path};

    use windows_sys::Win32::{
        Foundation::FILETIME,
        Storage::FileSystem::GetDiskFreeSpaceExW,
        System::{
            SystemInformation::{GetSystemInfo, GlobalMemoryStatusEx, MEMORYSTATUSEX, SYSTEM_INFO},
            Threading::GetSystemTimes,
        },
    };

    use skyhook_base::host::{Load, Memory, Storage};

    use super::Counters;

    fn ticks(time: FILETIME) -> u64 {
        (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
    }

    pub(super) fn counters() -> io::Result<(Counters, u16)> {
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut idle, mut kernel, mut user) = (zero, zero, zero);
        // SAFETY: each pointer is to a writable `FILETIME`.
        if unsafe { GetSystemTimes(&raw mut idle, &raw mut kernel, &raw mut user) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // The kernel's time counts its idle time.
        let total = ticks(kernel) + ticks(user);
        let busy = total.saturating_sub(ticks(idle));
        // SAFETY: an all-zero `SYSTEM_INFO` is a valid value of it, written whole.
        let mut info: SYSTEM_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a writable `SYSTEM_INFO`.
        unsafe { GetSystemInfo(&raw mut info) };
        let cores = u16::try_from(info.dwNumberOfProcessors).unwrap_or(u16::MAX);
        Ok((Counters { busy, total }, cores))
    }

    pub(super) fn load() -> io::Result<Option<Load>> {
        Ok(None)
    }

    pub(super) fn memory() -> io::Result<Memory> {
        // SAFETY: an all-zero `MEMORYSTATUSEX` is a valid value of it.
        let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        status.dwLength = u32::try_from(size_of::<MEMORYSTATUSEX>()).expect("a small struct");
        // SAFETY: `status` is a writable `MEMORYSTATUSEX` whose length is set.
        if unsafe { GlobalMemoryStatusEx(&raw mut status) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Memory {
            used: status.ullTotalPhys.saturating_sub(status.ullAvailPhys),
            total: status.ullTotalPhys,
            swap: None,
        })
    }

    pub(super) fn storage(path: &Path) -> io::Result<Storage> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let (mut available, mut total, mut free) = (0, 0, 0);
        // SAFETY: `wide` is NUL-terminated, and each other pointer is to a writable u64.
        let read = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &raw mut available,
                &raw mut total,
                &raw mut free,
            )
        };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Storage {
            used: total.saturating_sub(free),
            total,
        })
    }
}

#[cfg(test)]
mod tests {
    use skyhook_base::host::Memory;

    use super::{system::*, *};

    /// Each share is the busy time over all the time that passed since the reading
    /// before, idle and waiting for I/O counting as not busy, as two readings of
    /// `/proc/stat` give them; every numbered line counts a core.
    #[test]
    fn each_share_is_busy_time_over_the_time_since_the_reading_before() {
        let first = "cpu  100 0 100 700 100 0 0 0 0 0\ncpu0 50 0 50 350 50 0 0 0 0 0\n\
                     cpu1 50 0 50 350 50 0 0 0 0 0\nintr 1 2 3\n";
        let second = "cpu  250 0 150 1450 150 0 0 0 0 0\ncpu0 1 0 0 0 0 0 0 0 0 0\n\
                      cpu1 1 0 0 0 0 0 0 0 0 0\nintr 1 2 3\n";
        let mut sampler = Sampler {
            before: Counters::default(),
            storage: None,
            reading: None,
        };
        let (first, cores) = stat(first).unwrap();
        let (second, _) = stat(second).unwrap();
        assert_eq!(cores, 2);
        let share = |thousandths| Permille::try_from(thousandths).unwrap();
        // 200 busy of 1000 since boot, then 200 of 1000 since the first.
        assert_eq!(sampler.share(first), share(200));
        assert_eq!(sampler.share(second), share(200));
        assert_eq!(sampler.share(second), share(0));
        assert!(stat("cpu  1 2 3\n").is_err());
    }

    #[test]
    fn meminfo_gives_used_memory_and_swap_in_use() {
        let text = "MemTotal:       1000 kB\nMemFree:          100 kB\n\
                    MemAvailable:    400 kB\nSwapTotal:       300 kB\nSwapFree:        200 kB\n";
        let memory = meminfo(text).unwrap();
        assert_eq!(
            memory,
            Memory {
                used: 600 * 1024,
                total: 1000 * 1024,
                swap: Some(100 * 1024),
            }
        );
        assert!(meminfo("MemTotal: 1000 kB\n").is_err());
    }
}
