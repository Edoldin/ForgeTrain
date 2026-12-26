//! Resources of the machine the server runs on: CPU, memory, disks and process trees.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use sysinfo::{
    DiskRefreshKind, Disks, MINIMUM_CPU_UPDATE_INTERVAL, Pid, ProcessRefreshKind, ProcessesToUpdate, System,
};

/// An older CPU sample would average the usage over too long a period.
const STALE_SAMPLE: Duration = Duration::from_secs(15);

/// How long a measured folder size is reused.
const SIZE_TTL: Duration = Duration::from_secs(60);

/// CPU usage is the difference between two samples, so one `System` is kept between requests.
pub struct Monitor {
    sys: System,
    sampled: Option<Instant>,
}

impl Default for Monitor {
    fn default() -> Self {
        // Do not keep a file open per process between samples.
        sysinfo::set_open_files_limit(0);
        Self { sys: System::new(), sampled: None }
    }
}

#[derive(Debug, Default)]
pub struct TreeUsage {
    pub processes: usize,
    /// Share of the whole machine (all CPUs).
    pub cpu_percent: f32,
    pub memory: u64,
}

impl Monitor {
    /// Bring the figures up to date. Blocks for a moment when there is no recent sample to compare with.
    pub fn refresh(&mut self) {
        self.sys.refresh_memory();
        match self.sampled.map(|t| t.elapsed()) {
            Some(age) if age < MINIMUM_CPU_UPDATE_INTERVAL => return,
            Some(age) if age <= STALE_SAMPLE => {}
            _ => {
                self.sample();
                std::thread::sleep(MINIMUM_CPU_UPDATE_INTERVAL);
            }
        }
        self.sample();
    }

    /// Like `refresh`, but for `machine_json` alone. The first figure of the CPU is no good before the
    /// second call.
    pub fn refresh_machine(&mut self) {
        self.sys.refresh_memory();
        self.sys.refresh_cpu_usage();
    }

    fn sample(&mut self) {
        self.sys.refresh_cpu_usage();
        let what = ProcessRefreshKind::nothing().with_cpu().with_memory().without_tasks();
        self.sys.refresh_processes_specifics(ProcessesToUpdate::All, true, what);
        self.sampled = Some(Instant::now());
    }

    /// Host, CPU, memory and swap as of the last `refresh`. Sizes are in bytes.
    pub fn machine_json(&self) -> Value {
        let s = &self.sys;
        let load = (!cfg!(windows)).then(|| {
            let l = System::load_average();
            [l.one, l.five, l.fifteen]
        });
        json!({
            "hostname": System::host_name(),
            "os": System::long_os_version(),
            "cpu": { "count": s.cpus().len(), "usage_percent": s.global_cpu_usage(), "load_average": load },
            "memory": { "total": s.total_memory(), "used": s.used_memory(), "available": s.available_memory() },
            "swap": { "total": s.total_swap(), "used": s.used_swap() },
        })
    }

    pub fn process_memory(&self, pid: u32) -> Option<u64> {
        self.sys.process(Pid::from_u32(pid)).map(|p| p.memory())
    }

    /// Combined usage of the processes `roots` and all their descendants.
    pub fn tree_usage(&self, roots: &[u32]) -> TreeUsage {
        let all = self.sys.processes();
        let in_tree = |mut pid: Pid| {
            // Bounded: reused PIDs could otherwise form a cycle.
            for _ in 0..64 {
                if roots.contains(&pid.as_u32()) {
                    return true;
                }
                match all.get(&pid).and_then(|p| p.parent()) {
                    Some(parent) => pid = parent,
                    None => break,
                }
            }
            false
        };
        let mut total = TreeUsage::default();
        if roots.is_empty() {
            return total;
        }
        let cpus = self.sys.cpus().len().max(1) as f32;
        for (_, p) in all.iter().filter(|(pid, _)| in_tree(**pid)) {
            total.processes += 1;
            total.cpu_percent += p.cpu_usage() / cpus;
            total.memory += p.memory();
        }
        total
    }
}

/// The mounted volumes with their current free space.
pub fn disks() -> Disks {
    Disks::new_with_refreshed_list_specifics(DiskRefreshKind::nothing().with_storage())
}

/// Space of the volume holding `path`: the one with the longest mount point containing it.
pub fn disk_of(disks: &Disks, path: &Path) -> Option<Value> {
    // Windows canonical paths are verbatim (`\\?\C:\...`), mount points are not (`C:\`).
    let text = path.to_string_lossy();
    let path = match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => Path::new(rest),
        _ => path,
    };
    disks
        .list()
        .iter()
        .filter(|d| path.starts_with(d.mount_point()))
        .max_by_key(|d| d.mount_point().as_os_str().len())
        .map(|d| {
            json!({
                "mount": d.mount_point().to_string_lossy(),
                "total": d.total_space(),
                "free": d.available_space(),
            })
        })
}

/// Size of a folder, measured in the background at most once per `SIZE_TTL` because it can be large.
#[derive(Default)]
pub struct DirSize(Arc<Mutex<SizeState>>);

#[derive(Default)]
struct SizeState {
    bytes: Option<u64>,
    measured: Option<Instant>,
    measuring: bool,
}

impl DirSize {
    /// The last measured size (None until the first measurement ends), starting a new one when due.
    pub fn get(&self, dir: PathBuf) -> Option<u64> {
        let mut state = self.0.lock().unwrap();
        if !state.measuring && state.measured.is_none_or(|t| t.elapsed() >= SIZE_TTL) {
            state.measuring = true;
            let shared = Arc::clone(&self.0);
            std::thread::spawn(move || {
                let bytes = dir_size(&dir);
                *shared.lock().unwrap() =
                    SizeState { bytes: Some(bytes), measured: Some(Instant::now()), measuring: false };
            });
        }
        state.bytes
    }
}

/// Total length of the files under `dir`. Links are not followed; unreadable entries count as empty.
fn dir_size(dir: &Path) -> u64 {
    let mut total = 0;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(d) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(d) else { continue };
        for entry in entries.flatten() {
            // Does not traverse symlinks.
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                pending.push(entry.path());
            } else if meta.is_file() {
                total += meta.len();
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_for_size(size: &DirSize, dir: &Path) -> u64 {
        let start = Instant::now();
        loop {
            if let Some(n) = size.get(dir.to_path_buf()) {
                return n;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "folder size never measured");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn folder_size_is_recursive_and_cached() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("a/b")).unwrap();
        std::fs::write(d.path().join("a/one"), [0u8; 10]).unwrap();
        std::fs::write(d.path().join("a/b/two"), [0u8; 32]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(d.path().join("a"), d.path().join("link")).unwrap();
        let size = DirSize::default();
        assert_eq!(wait_for_size(&size, d.path()), 42);
        std::fs::write(d.path().join("three"), [0u8; 5]).unwrap();
        assert_eq!(size.get(d.path().to_path_buf()), Some(42), "reused within the TTL");
        assert_eq!(dir_size(&d.path().join("missing")), 0);
    }

    #[test]
    fn measures_the_machine_and_a_process_tree() {
        let mut m = Monitor::default();
        m.refresh();
        let v = m.machine_json();
        assert!(v["cpu"]["count"].as_u64().unwrap() >= 1, "{v}");
        let me = std::process::id();
        assert!(m.process_memory(me).unwrap() > 0);
        let tree = m.tree_usage(&[me]);
        assert!(tree.processes >= 1 && tree.memory > 0, "{tree:?}");
        assert_eq!(m.tree_usage(&[]).processes, 0);
    }
}
