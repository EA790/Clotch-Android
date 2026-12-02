use serde::{Deserialize, Serialize};
use sysinfo::System;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SystemHardwareProfile {
    pub logical_cores: usize,
    pub total_ram_mb: u64,
    pub available_ram_mb: u64,
}

impl SystemHardwareProfile {
    pub fn detect() -> Self {
        let logical_cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let mut sys = System::new();
        sys.refresh_memory();
        let total_ram_mb = sys.total_memory() / (1024 * 1024);
        let available_ram_mb = sys.available_memory() / (1024 * 1024);
        Self {
            logical_cores,
            total_ram_mb,
            available_ram_mb,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_system_hardware_profile_detect_bounds() {
        let hw = SystemHardwareProfile::detect();
        assert!(hw.logical_cores >= 1);
        assert!(hw.available_ram_mb <= hw.total_ram_mb || hw.total_ram_mb == 0);
    }
}
