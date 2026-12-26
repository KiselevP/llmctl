use anyhow::{anyhow, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryPressureInfo {
    pub total_bytes: u64,
    pub free_pct: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessMemoryEntry {
    pub pid: u32,
    pub name: String,
    pub command: String,
    pub footprint_bytes: u64,
    pub suspect: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RamGuardReport {
    pub low_memory: bool,
    pub free_pct: u32,
    pub min_free_pct: u32,
    pub heavy_processes: Vec<ProcessMemoryEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiskCacheInfo {
    pub fermion_total_bytes: u64,
    pub fermion_studio_bytes: u64,
    pub fermion_speech_bytes: u64,
    pub hf_fermion_bytes: u64,
}

#[cfg(target_os = "macos")]
pub fn process_phys_footprint_bytes(pid: u32) -> Option<u64> {
    let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::proc_pid_rusage(
            pid as libc::c_int,
            libc::RUSAGE_INFO_V4,
            (&mut info as *mut libc::rusage_info_v4).cast::<libc::rusage_info_t>(),
        )
    };
    if rc == 0 {
        Some(info.ri_phys_footprint)
    } else {
        None
    }
}

#[cfg(not(target_os = "macos"))]
pub fn process_phys_footprint_bytes(_pid: u32) -> Option<u64> {
    None
}

pub fn parse_memory_pressure_output(output: &str) -> Option<MemoryPressureInfo> {
    static TOTAL_RE: OnceLock<Regex> = OnceLock::new();
    static FREE_RE: OnceLock<Regex> = OnceLock::new();

    let total_re =
        TOTAL_RE.get_or_init(|| Regex::new(r"The system has\s+(\d+)").expect("valid total regex"));
    let free_re = FREE_RE.get_or_init(|| {
        Regex::new(r"System-wide memory free percentage:\s*(\d+)%").expect("valid free regex")
    });

    let total_bytes = total_re
        .captures(output)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<u64>().ok())
        .unwrap_or(0);
    let free_pct = free_re
        .captures(output)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<u32>().ok())?;

    Some(MemoryPressureInfo {
        total_bytes,
        free_pct,
    })
}

pub fn system_memory_pressure() -> Option<MemoryPressureInfo> {
    let out = Command::new("memory_pressure").arg("-Q").output().ok()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_memory_pressure_output(&stdout)
}

pub fn dir_size_bytes(path: &Path) -> u64 {
    if !path.exists() {
        return 0;
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return 0,
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    let entries = match fs::read_dir(path) {
        Ok(e) => e,
        Err(_) => return 0,
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(m) = fs::symlink_metadata(&p) {
            if m.is_file() {
                total = total.saturating_add(m.len());
            } else if m.is_dir() {
                total = total.saturating_add(dir_size_bytes(&p));
            }
        }
    }
    total
}

fn hf_fermion_cache_bytes(home: &Path) -> u64 {
    let hub = home.join(".cache").join("huggingface").join("hub");
    let Ok(entries) = fs::read_dir(hub) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.starts_with("models--")
            && (name.contains("fermion") || name.contains("neutrino") || name.contains("phonon"))
        {
            total = total.saturating_add(dir_size_bytes(&entry.path()));
        }
    }
    total
}

pub fn disk_cache_info() -> DiskCacheInfo {
    let Some(home) = dirs::home_dir() else {
        return DiskCacheInfo::default();
    };
    let fermion_dir = home.join(".fermion");
    let fermion_studio_dir = fermion_dir.join("studio");
    let fermion_speech_dir = home.join(".cache").join("fermion").join("speech");
    DiskCacheInfo {
        fermion_total_bytes: dir_size_bytes(&fermion_dir),
        fermion_studio_bytes: dir_size_bytes(&fermion_studio_dir),
        fermion_speech_bytes: dir_size_bytes(&fermion_speech_dir),
        hf_fermion_bytes: hf_fermion_cache_bytes(&home),
    }
}

/// Clears safe cache directories only. Never touches downloaded model weights.
pub fn clear_disk_cache(target: &str) -> Result<u64> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("cannot resolve home directory"))?;
    let targets: Vec<PathBuf> = match target {
        "fermion_studio" | "studio" | "fermion" => vec![home.join(".fermion").join("studio")],
        other => return Err(anyhow!("unknown cache target: {other}")),
    };

    let mut freed = 0u64;
    for dir in targets {
        if !dir.exists() {
            continue;
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            freed = freed.saturating_add(dir_size_bytes(&path));
            let meta = fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
        }
    }
    Ok(freed)
}

pub fn find_heavy_and_suspect_processes(limit: usize) -> Vec<ProcessMemoryEntry> {
    let Ok(out) = Command::new("ps")
        .args(["-axo", "pid=,rss=,args="])
        .output()
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let my_pid = std::process::id();
    let mut entries = Vec::new();

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(pid_str) = parts.next() else {
            continue;
        };
        let Some(rss_str) = parts.next() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == my_pid {
            continue;
        }
        let rss_kb = rss_str.parse::<u64>().unwrap_or(0);
        let cmd_rest: Vec<&str> = parts.collect();
        let full_cmd = cmd_rest.join(" ");
        let lower = full_cmd.to_ascii_lowercase();
        let suspect = lower.contains("opencode") || lower.contains("antigravity");

        if !suspect && rss_kb < 200_000 {
            continue;
        }
        let footprint_bytes =
            process_phys_footprint_bytes(pid).unwrap_or_else(|| rss_kb.saturating_mul(1024));
        if !suspect && footprint_bytes < 250 * 1024 * 1024 {
            continue;
        }

        let name = cmd_rest
            .first()
            .and_then(|p| Path::new(p).file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("unknown")
            .to_string();
        let short_cmd: String = full_cmd.chars().take(120).collect();

        entries.push(ProcessMemoryEntry {
            pid,
            name,
            command: short_cmd,
            footprint_bytes,
            suspect,
        });
    }

    entries.sort_by(|a, b| {
        b.suspect
            .cmp(&a.suspect)
            .then_with(|| b.footprint_bytes.cmp(&a.footprint_bytes))
    });
    entries.truncate(limit);
    entries
}

pub fn preflight_ram_guard(min_free_pct: u32) -> RamGuardReport {
    let free_pct = system_memory_pressure().map(|m| m.free_pct).unwrap_or(100);
    let low_memory = free_pct < min_free_pct;
    let heavy_processes = if low_memory {
        find_heavy_and_suspect_processes(8)
    } else {
        Vec::new()
    };

    RamGuardReport {
        low_memory,
        free_pct,
        min_free_pct,
        heavy_processes,
    }
}

pub fn send_macos_notification(title: &str, message: &str) {
    let esc_title = title.replace('\\', "\\\\").replace('"', "\\\"");
    let esc_msg = message.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!("display notification \"{esc_msg}\" with title \"{esc_title}\"");
    let _ = Command::new("osascript").args(["-e", &script]).spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_memory_pressure_output() {
        let sample = "\
The system has 17179869184 (1048576 pages with a page size of 16384).
System-wide memory free percentage: 71%
";
        let info = parse_memory_pressure_output(sample).expect("should parse output");
        assert_eq!(info.total_bytes, 17179869184);
        assert_eq!(info.free_pct, 71);
    }

    #[test]
    fn test_process_phys_footprint_current_process() {
        let bytes = process_phys_footprint_bytes(std::process::id());
        #[cfg(target_os = "macos")]
        {
            let v = bytes.expect("proc_pid_rusage should succeed on macOS");
            assert!(v > 0, "footprint should be positive, got {v}");
        }
        #[cfg(not(target_os = "macos"))]
        assert!(bytes.is_none());
    }
}
