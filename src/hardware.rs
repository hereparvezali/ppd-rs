use crate::config::Config;
use crate::profile::{PerformanceDegraded, Profile};
use crate::{debug, info, warn};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SELF_WRITE_SUPPRESS_WINDOW: Duration = Duration::from_millis(300);

#[derive(Clone, Debug)]
pub struct ActionState {
    pub name: &'static str,
    pub description: &'static str,
    pub supported: bool,
    pub enabled: bool,
}

#[derive(Debug)]
pub struct HardwareBackend {
    sysfs_root: PathBuf,
    cpu_driver_name: &'static str,
    platform_driver_name: &'static str,
    policy_dirs: Vec<PathBuf>,
    platform_profile_paths: Vec<(PathBuf, Vec<String>)>,
    global_boost_path: Option<PathBuf>,
    amdgpu_dpm_paths: Vec<PathBuf>,
    amdgpu_panel_paths: Vec<PathBuf>,
    no_turbo_path: Option<PathBuf>,
    lap_mode_path: Option<PathBuf>,
    available_profiles: Vec<Profile>,
    last_platform_write: Option<Instant>,
}

impl HardwareBackend {
    pub fn detect() -> Self {
        Self::detect_at(Path::new("/sys"))
    }

    pub fn detect_at(sysfs_root: &Path) -> Self {
        let cpufreq_dir = sysfs_root.join("devices/system/cpu/cpufreq");
        let mut policy_dirs = Vec::new();
        if let Ok(entries) = fs::read_dir(&cpufreq_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().starts_with("policy") && entry.path().is_dir() {
                    policy_dirs.push(entry.path());
                }
            }
        }
        // Fallback for older kernels without cpufreq/policyN directories
        if policy_dirs.is_empty() {
            let cpu_root = sysfs_root.join("devices/system/cpu");
            if let Ok(entries) = fs::read_dir(&cpu_root) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let s = name.to_string_lossy();
                    if let Some(rest) = s.strip_prefix("cpu")
                        && !rest.is_empty()
                        && rest.chars().all(|c| c.is_ascii_digit())
                    {
                        let p = entry.path().join("cpufreq");
                        if p.is_dir() {
                            policy_dirs.push(p);
                        }
                    }
                }
            }
        }
        policy_dirs.sort();

        let cpu_driver_name = policy_dirs
            .first()
            .and_then(|p| read_trimmed(&p.join("scaling_driver")))
            .map(|drv| classify_cpu_driver(&drv))
            .unwrap_or("placeholder");

        // Discover ACPI platform_profile (legacy /sys/firmware/acpi/platform_profile
        // and Linux 6.13+ /sys/class/platform-profile/platform-profile-*/profile)
        let mut platform_profile_paths = Vec::new();
        let legacy_pp = sysfs_root.join("firmware/acpi/platform_profile");
        let legacy_choices = sysfs_root.join("firmware/acpi/platform_profile_choices");
        if legacy_pp.is_file() {
            let choices = read_words(&legacy_choices);
            platform_profile_paths.push((legacy_pp, choices));
        }
        let class_pp_dir = sysfs_root.join("class/platform-profile");
        if let Ok(entries) = fs::read_dir(&class_pp_dir) {
            for entry in entries.flatten() {
                let profile_file = entry.path().join("profile");
                let choices_file = entry.path().join("choices");
                if profile_file.is_file() {
                    let choices = read_words(&choices_file);
                    platform_profile_paths.push((profile_file, choices));
                }
            }
        }

        let platform_driver_name = if platform_profile_paths.is_empty() {
            "placeholder"
        } else {
            "platform_profile"
        };

        let global_boost = cpufreq_dir.join("boost");
        let global_boost_path = global_boost.is_file().then_some(global_boost);

        // Discover optional AMDGPU DPM & panel power saving interfaces
        let mut amdgpu_dpm_paths = Vec::new();
        let mut amdgpu_panel_paths = Vec::new();
        let drm_dir = sysfs_root.join("class/drm");
        if let Ok(entries) = fs::read_dir(&drm_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let s = name.to_string_lossy();
                if s.starts_with("card") && !s.contains('-') {
                    let dpm = entry.path().join("device/power_dpm_force_performance_level");
                    if dpm.is_file() {
                        amdgpu_dpm_paths.push(dpm);
                    }
                }
                if s.starts_with("card") {
                    let panel = entry.path().join("amdgpu/panel_power_savings");
                    if panel.is_file() {
                        amdgpu_panel_paths.push(panel);
                    }
                }
            }
        }
        amdgpu_dpm_paths.sort();
        amdgpu_panel_paths.sort();

        let no_turbo = sysfs_root.join("devices/system/cpu/intel_pstate/no_turbo");
        let no_turbo_path = no_turbo.is_file().then_some(no_turbo);

        let lap_mode = sysfs_root.join("bus/platform/devices/thinkpad_acpi/dytc_lapmode");
        let lap_mode_path = lap_mode.is_file().then_some(lap_mode);

        let available_profiles = vec![
            Profile::PowerSaver,
            Profile::Balanced,
            Profile::Performance,
        ];

        info!(
            "Detected drivers: cpu='{}' ({} policies), platform='{}'",
            cpu_driver_name,
            policy_dirs.len(),
            platform_driver_name
        );

        Self {
            sysfs_root: sysfs_root.to_path_buf(),
            cpu_driver_name,
            platform_driver_name,
            policy_dirs,
            platform_profile_paths,
            global_boost_path,
            amdgpu_dpm_paths,
            amdgpu_panel_paths,
            no_turbo_path,
            lap_mode_path,
            available_profiles,
            last_platform_write: None,
        }
    }

    pub fn cpu_driver(&self) -> &'static str {
        self.cpu_driver_name
    }

    pub fn platform_driver(&self) -> &'static str {
        self.platform_driver_name
    }

    pub fn combined_driver_label(&self) -> &'static str {
        if self.cpu_driver_name != "placeholder" && self.platform_driver_name != "placeholder" {
            "multiple"
        } else if self.platform_driver_name != "placeholder" {
            self.platform_driver_name
        } else {
            self.cpu_driver_name
        }
    }

    pub fn available_profiles(&self) -> &[Profile] {
        &self.available_profiles
    }

    pub fn no_turbo_path(&self) -> Option<&Path> {
        self.no_turbo_path.as_deref()
    }

    pub fn lap_mode_path(&self) -> Option<&Path> {
        self.lap_mode_path.as_deref()
    }

    pub fn primary_platform_profile_path(&self) -> Option<&Path> {
        self.platform_profile_paths.first().map(|(p, _)| p.as_path())
    }

    pub fn power_supply_dir(&self) -> PathBuf {
        self.sysfs_root.join("class/power_supply")
    }

    pub fn is_recent_self_platform_write(&self) -> bool {
        self.last_platform_write
            .is_some_and(|t| t.elapsed() < SELF_WRITE_SUPPRESS_WINDOW)
    }

    pub fn read_platform_profile(&self) -> Option<Profile> {
        let (path, _) = self.platform_profile_paths.first()?;
        let raw = read_trimmed(path)?;
        Profile::from_acpi_platform_profile(&raw)
    }

    pub fn read_performance_degraded(&self) -> PerformanceDegraded {
        if let Some(lap) = &self.lap_mode_path
            && read_trimmed(lap).as_deref() == Some("1")
        {
            return PerformanceDegraded::LapDetected;
        }
        if let Some(nt) = &self.no_turbo_path
            && read_trimmed(nt).as_deref() == Some("1")
        {
            return PerformanceDegraded::HighOperatingTemperature;
        }
        PerformanceDegraded::None
    }

    /// Reads `/sys/class/power_supply/*` directly so battery detection works
    /// even when UPower is not running.
    pub fn detect_on_battery_sysfs(&self) -> Option<bool> {
        let ps_dir = self.power_supply_dir();
        let entries = fs::read_dir(&ps_dir).ok()?;
        let mut saw_mains = false;
        let mut any_mains_online = false;
        let mut any_battery_discharging = false;

        for entry in entries.flatten() {
            let p = entry.path();
            let Some(ps_type) = read_trimmed(&p.join("type")) else {
                continue;
            };
            match ps_type.as_str() {
                "Mains" | "USB" => {
                    saw_mains = true;
                    if read_trimmed(&p.join("online")).as_deref() == Some("1") {
                        any_mains_online = true;
                    }
                }
                "Battery" => {
                    if let Some(status) = read_trimmed(&p.join("status"))
                        && status.eq_ignore_ascii_case("Discharging")
                    {
                        any_battery_discharging = true;
                    }
                }
                _ => {}
            }
        }

        if any_battery_discharging {
            Some(true)
        } else if saw_mains {
            Some(!any_mains_online)
        } else {
            None
        }
    }

    pub fn actions_state(&self, cfg: &Config) -> Vec<ActionState> {
        let mut out = Vec::new();
        if !self.amdgpu_dpm_paths.is_empty() {
            out.push(ActionState {
                name: "amdgpu_dpm",
                description: "AMDGPU dynamic power management level adjustment",
                supported: true,
                enabled: cfg.action_amdgpu_dpm,
            });
        }
        if !self.amdgpu_panel_paths.is_empty() {
            out.push(ActionState {
                name: "amdgpu_panel_power",
                description: "AMDGPU ABM display panel power savings on battery",
                supported: true,
                enabled: cfg.action_amdgpu_panel_power,
            });
        }
        out
    }

    /// Applies the target `Profile` directly to Linux sysfs interfaces.
    pub fn apply_profile(&mut self, profile: Profile, on_battery: bool, cfg: &Config) {
        let effective_battery = on_battery && cfg.battery_aware;
        debug!(
            "Applying profile '{}' (on_battery={}, battery_aware={})",
            profile, on_battery, cfg.battery_aware
        );

        // 1. ACPI platform_profile
        self.apply_platform_profile(profile);

        // 2. CPU policies (governor -> EPP -> EPB -> per-policy boost)
        self.apply_cpu_policies(profile, effective_battery, cfg);

        // 3. Global CPU boost (/sys/devices/system/cpu/cpufreq/boost)
        if let Some(boost_path) = &self.global_boost_path {
            let want_boost = match profile {
                Profile::PowerSaver => cfg.powersave_boost,
                Profile::Balanced | Profile::Performance => true,
            };
            write_if_changed(boost_path, if want_boost { "1" } else { "0" });
        }

        // 4. Optional AMDGPU actions
        if cfg.action_amdgpu_dpm {
            let dpm_val = match profile {
                Profile::PowerSaver if effective_battery => "low",
                _ => "auto",
            };
            for path in &self.amdgpu_dpm_paths {
                write_if_changed(path, dpm_val);
            }
        }
        if cfg.action_amdgpu_panel_power {
            let abm_level = match (profile, effective_battery) {
                (Profile::PowerSaver, _) => "3",
                (Profile::Balanced, true) => "1",
                _ => "0",
            };
            for path in &self.amdgpu_panel_paths {
                write_if_changed(path, abm_level);
            }
        }
    }

    fn apply_platform_profile(&mut self, profile: Profile) {
        if self.platform_profile_paths.is_empty() {
            return;
        }
        let candidates: &[&str] = match profile {
            Profile::PowerSaver => &["low-power", "quiet", "cool", "balanced"],
            Profile::Balanced => &["balanced", "balanced-performance"],
            Profile::Performance => &["performance", "balanced-performance", "balanced"],
        };

        let mut wrote_any = false;
        for (path, choices) in &self.platform_profile_paths {
            let chosen = if choices.is_empty() {
                Some(candidates[0])
            } else {
                candidates
                    .iter()
                    .copied()
                    .find(|c| choices.iter().any(|avail| avail == c))
            };
            if let Some(target) = chosen && write_if_changed(path, target) {
                wrote_any = true;
            }
        }
        if wrote_any {
            self.last_platform_write = Some(Instant::now());
        }
    }

    fn apply_cpu_policies(&self, profile: Profile, effective_battery: bool, cfg: &Config) {
        let want_boost = match profile {
            Profile::PowerSaver => cfg.powersave_boost,
            Profile::Balanced | Profile::Performance => true,
        };

        for policy in &self.policy_dirs {
            let avail_govs = read_words(&policy.join("scaling_available_governors"));
            let epp_path = policy.join("energy_performance_preference");
            let has_epp = epp_path.is_file();
            let avail_epps = if has_epp {
                read_words(&policy.join("energy_performance_available_preferences"))
            } else {
                Vec::new()
            };

            // Step A: Set scaling_governor FIRST!
            // On amd-pstate-epp and intel_pstate, switching away from "performance"
            // governor must happen BEFORE writing a non-"performance" EPP value.
            let gov_candidates: &[&str] = match (profile, has_epp) {
                (Profile::Performance, _) => &["performance", "schedutil", "powersave"],
                // With hardware EPP (amd-pstate-epp / intel_pstate), "powersave" governor
                // delegates frequency control to hardware CPPC/HWP using the EPP hint.
                (Profile::Balanced, true) => &["powersave", "schedutil"],
                (Profile::Balanced, false) => &["schedutil", "ondemand", "powersave"],
                (Profile::PowerSaver, true) => &["powersave", "schedutil"],
                (Profile::PowerSaver, false) => &["powersave", "conservative", "schedutil"],
            };
            if let Some(gov) = pick_choice(gov_candidates, &avail_govs) {
                write_if_changed(&policy.join("scaling_governor"), gov);
            }

            // Step B: Set energy_performance_preference (if supported)
            if has_epp {
                let epp_candidates: &[&str] = match (profile, effective_battery) {
                    (Profile::PowerSaver, _) => &["power", "balance_power", "default"],
                    (Profile::Balanced, true) => {
                        &["balance_power", "balance_performance", "default"]
                    }
                    (Profile::Balanced, false) => {
                        &["balance_performance", "default", "balance_power"]
                    }
                    (Profile::Performance, _) => &["performance", "balance_performance", "default"],
                };
                if let Some(epp) = pick_choice(epp_candidates, &avail_epps) {
                    write_if_changed(&epp_path, epp);
                }
            }

            // Step C: Intel Energy Performance Bias (EPB), if exposed in cpufreq
            let epb_path = policy.join("energy_perf_bias");
            if epb_path.is_file() {
                let epb_val = match (profile, effective_battery) {
                    (Profile::PowerSaver, _) => "15",
                    (Profile::Balanced, true) => "8",
                    (Profile::Balanced, false) => "6",
                    (Profile::Performance, _) => "0",
                };
                write_if_changed(&epb_path, epb_val);
            }

            // Step D: Per-policy boost (e.g. amd-pstate-epp exposes policyN/boost)
            if self.global_boost_path.is_none() {
                let policy_boost = policy.join("boost");
                if policy_boost.is_file() {
                    write_if_changed(&policy_boost, if want_boost { "1" } else { "0" });
                }
            }
        }
    }
}

fn classify_cpu_driver(raw: &str) -> &'static str {
    if raw.starts_with("amd-pstate") || raw.starts_with("amd_pstate") {
        "amd_pstate"
    } else if raw.starts_with("intel_pstate") || raw.starts_with("intel_cpufreq") {
        "intel_pstate"
    } else if raw.is_empty() {
        "placeholder"
    } else {
        "cpufreq"
    }
}

fn pick_choice<'a>(candidates: &[&'a str], available: &[String]) -> Option<&'a str> {
    if available.is_empty() {
        return candidates.first().copied();
    }
    candidates
        .iter()
        .copied()
        .find(|cand| available.iter().any(|a| a == cand))
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn read_words(path: &Path) -> Vec<String> {
    read_trimmed(path)
        .map(|s| s.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default()
}

/// Reads current sysfs value before writing so we avoid redundant kernel
/// writes and errors on read-only/unchanged attributes.
fn write_if_changed(path: &Path, value: &str) -> bool {
    if let Some(current) = read_trimmed(path)
        && current == value
    {
        return false;
    }
    match fs::write(path, value) {
        Ok(()) => true,
        Err(e) => {
            warn!("Failed writing '{}' to '{}': {e}", value, path.display());
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_sysfs() -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ppd_rs_test_{stamp}"));
        let p0 = dir.join("devices/system/cpu/cpufreq/policy0");
        fs::create_dir_all(&p0).unwrap();
        fs::write(p0.join("scaling_driver"), "amd-pstate-epp\n").unwrap();
        fs::write(p0.join("scaling_available_governors"), "performance powersave\n").unwrap();
        fs::write(p0.join("scaling_governor"), "powersave\n").unwrap();
        fs::write(
            p0.join("energy_performance_available_preferences"),
            "default performance balance_performance balance_power power\n",
        )
        .unwrap();
        fs::write(
            p0.join("energy_performance_preference"),
            "balance_performance\n",
        )
        .unwrap();
        fs::write(
            dir.join("devices/system/cpu/cpufreq/boost"),
            "1\n",
        )
        .unwrap();

        let acpi = dir.join("firmware/acpi");
        fs::create_dir_all(&acpi).unwrap();
        fs::write(acpi.join("platform_profile_choices"), "quiet balanced performance\n").unwrap();
        fs::write(acpi.join("platform_profile"), "balanced\n").unwrap();

        let bat = dir.join("class/power_supply/BAT0");
        let ac = dir.join("class/power_supply/ACAD");
        fs::create_dir_all(&bat).unwrap();
        fs::create_dir_all(&ac).unwrap();
        fs::write(bat.join("type"), "Battery\n").unwrap();
        fs::write(bat.join("status"), "Discharging\n").unwrap();
        fs::write(ac.join("type"), "Mains\n").unwrap();
        fs::write(ac.join("online"), "0\n").unwrap();

        dir
    }

    #[test]
    fn applies_amd_pstate_and_acpi_profiles_correctly() {
        let root = make_temp_sysfs();
        let mut hw = HardwareBackend::detect_at(&root);
        let cfg = Config::default();

        assert_eq!(hw.cpu_driver(), "amd_pstate");
        assert_eq!(hw.platform_driver(), "platform_profile");
        assert_eq!(hw.detect_on_battery_sysfs(), Some(true));

        let p0 = root.join("devices/system/cpu/cpufreq/policy0");
        let boost = root.join("devices/system/cpu/cpufreq/boost");
        let acpi_pp = root.join("firmware/acpi/platform_profile");

        // Balanced on battery -> powersave governor + balance_power EPP + boost=1
        hw.apply_profile(Profile::Balanced, true, &cfg);
        assert_eq!(read_trimmed(&p0.join("scaling_governor")).unwrap(), "powersave");
        assert_eq!(
            read_trimmed(&p0.join("energy_performance_preference")).unwrap(),
            "balance_power"
        );
        assert_eq!(read_trimmed(&boost).unwrap(), "1");
        assert_eq!(read_trimmed(&acpi_pp).unwrap(), "balanced");

        // Balanced on AC -> balance_performance EPP
        hw.apply_profile(Profile::Balanced, false, &cfg);
        assert_eq!(
            read_trimmed(&p0.join("energy_performance_preference")).unwrap(),
            "balance_performance"
        );

        // Performance -> performance governor + performance EPP + boost=1
        hw.apply_profile(Profile::Performance, false, &cfg);
        assert_eq!(
            read_trimmed(&p0.join("scaling_governor")).unwrap(),
            "performance"
        );
        assert_eq!(
            read_trimmed(&p0.join("energy_performance_preference")).unwrap(),
            "performance"
        );
        assert_eq!(read_trimmed(&acpi_pp).unwrap(), "performance");

        // PowerSaver -> powersave governor + power EPP + boost=0 + quiet platform_profile
        hw.apply_profile(Profile::PowerSaver, true, &cfg);
        assert_eq!(read_trimmed(&p0.join("scaling_governor")).unwrap(), "powersave");
        assert_eq!(
            read_trimmed(&p0.join("energy_performance_preference")).unwrap(),
            "power"
        );
        assert_eq!(read_trimmed(&boost).unwrap(), "0");
        assert_eq!(read_trimmed(&acpi_pp).unwrap(), "quiet");

        let _ = fs::remove_dir_all(&root);
    }
}

