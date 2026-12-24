//! Refuses to start one more Unity editor when the machine has no memory left for it. The editors
//! already open are the ones that pay for that: the system kills them, or their allocations fail.

use std::path::Path;

use crate::discovery;

/// Free memory (GB) an additional editor needs; `0` switches the check off.
const FLOOR_VARIABLE: &str = "UCP_MIN_FREE_MEMORY_GB";
const DEFAULT_FLOOR_GB: f64 = 12.0;

/// Fails when other projects' editors are open and less than the floor is free. The only editor
/// on a machine always starts, however little memory there is.
pub fn check(project: &Path) -> anyhow::Result<()> {
    let project = discovery::normalize_path(project);
    let mut others: Vec<_> = discovery::list_running_unity_editors()
        .into_iter()
        .map(|editor| discovery::normalize_path(&editor.project_path))
        .collect();
    if others.contains(&project) {
        return Ok(()); // Nothing is launched: the caller adopts that editor.
    }
    others.sort();
    others.dedup();
    let floor = floor_gb(std::env::var(FLOOR_VARIABLE).ok().as_deref());
    match refusal(others.len(), available_gb(), floor) {
        Some(reason) => anyhow::bail!(reason),
        None => Ok(()),
    }
}

fn floor_gb(setting: Option<&str>) -> f64 {
    setting
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(DEFAULT_FLOOR_GB)
}

fn refusal(other_editors: usize, available_gb: f64, floor_gb: f64) -> Option<String> {
    (other_editors > 0 && available_gb < floor_gb).then(|| {
        format!(
            "Not launching another Unity editor: {other_editors} other project(s) are open and only {available_gb:.1} GB \
             of memory can still be allocated (an additional editor needs {floor_gb:.0} GB). Close one with `ucp close`, \
             or set {FLOOR_VARIABLE} to a lower number (0 turns this check off)."
        )
    })
}

/// What a new process can still allocate. On Windows that is often far less than the free RAM:
/// allocations count against the commit limit (RAM plus page file) whether they are used or not.
#[cfg(windows)]
fn available_gb() -> f64 {
    #[repr(C)]
    #[derive(Default)]
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(status: *mut MemoryStatusEx) -> i32;
    }

    let mut status = MemoryStatusEx {
        length: std::mem::size_of::<MemoryStatusEx>() as u32,
        ..Default::default()
    };
    // SAFETY: `status` is a correctly sized MEMORYSTATUSEX with its length set, as the call requires.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return f64::INFINITY; // Unknown is not a reason to refuse.
    }
    to_gb(status.avail_phys.min(status.avail_page_file))
}

#[cfg(not(windows))]
fn available_gb() -> f64 {
    let mut system = sysinfo::System::new();
    system.refresh_memory();
    match system.available_memory() {
        0 => f64::INFINITY, // Unknown is not a reason to refuse.
        bytes => to_gb(bytes),
    }
}

fn to_gb(bytes: u64) -> f64 {
    bytes as f64 / 1024f64.powi(3)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_only_an_additional_editor_without_room() {
        assert!(refusal(1, 9.3, 12.0).is_some());
        assert!(refusal(1, 12.0, 12.0).is_none());
        assert!(
            refusal(0, 1.0, 12.0).is_none(),
            "the only editor always starts"
        );
        assert!(refusal(3, 0.5, 0.0).is_none(), "0 turns the check off");
    }

    #[test]
    fn the_floor_falls_back_to_the_default() {
        assert_eq!(floor_gb(Some("6.5")), 6.5);
        assert_eq!(floor_gb(Some("0")), 0.0);
        for invalid in [None, Some(""), Some("lots"), Some("-1"), Some("NaN")] {
            assert_eq!(floor_gb(invalid), DEFAULT_FLOOR_GB, "{invalid:?}");
        }
    }

    #[test]
    fn reads_this_machines_memory() {
        let available = available_gb();
        assert!(available > 0.0 && available.is_finite());
    }
}
