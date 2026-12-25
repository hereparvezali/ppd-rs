use crate::profile::Profile;
use crate::warn;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

pub const DEFAULT_CONFIG_PATH: &str = "/etc/ppd-rs.conf";
pub const DEFAULT_STATE_PATH: &str = "/var/lib/ppd-rs/state";
pub const DEFAULT_LOG_PATH: &str = "/var/log/ppd-rs.log";

#[derive(Clone, Debug)]
pub struct Config {
    pub default_profile: Profile,
    pub battery_aware: bool,
    pub sysfs_acpi_monitor: bool,
    pub polkit: bool,
    pub powersave_boost: bool,
    /// Optional automatic full-profile switch when plugging into AC
    pub ac_profile: Option<Profile>,
    /// Optional automatic full-profile switch when unplugging onto battery
    pub battery_profile: Option<Profile>,
    /// Optional auxiliary power actions
    pub action_amdgpu_dpm: bool,
    pub action_amdgpu_panel_power: bool,
    pub state_file: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            default_profile: Profile::Balanced,
            battery_aware: true,
            sysfs_acpi_monitor: true,
            polkit: true,
            powersave_boost: false,
            ac_profile: None,
            battery_profile: None,
            action_amdgpu_dpm: false,
            action_amdgpu_panel_power: true,
            state_file: PathBuf::from(DEFAULT_STATE_PATH),
        }
    }
}

impl Config {
    pub fn load(path: Option<&Path>) -> Result<Self, String> {
        let mut cfg = Self::default();
        let target = match path {
            Some(p) => {
                if !p.exists() {
                    return Err(format!("Configuration file '{}' does not exist", p.display()));
                }
                Some(p)
            }
            None => {
                let default_p = Path::new(DEFAULT_CONFIG_PATH);
                if default_p.is_file() {
                    Some(default_p)
                } else {
                    None
                }
            }
        };

        if let Some(file_path) = target {
            let content = fs::read_to_string(file_path)
                .map_err(|e| format!("Failed to read '{}': {e}", file_path.display()))?;
            cfg.parse_ini(&content)?;
        }

        Ok(cfg)
    }

    pub fn parse_ini(&mut self, content: &str) -> Result<(), String> {
        let mut section = String::from("main");
        for (idx, raw_line) in content.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].trim().to_ascii_lowercase();
                continue;
            }
            let Some((raw_key, raw_val)) = line.split_once('=') else {
                return Err(format!("Invalid config syntax on line {}: '{line}'", idx + 1));
            };
            let key = raw_key.trim().to_ascii_lowercase();
            let val = raw_val
                .split('#')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"')
                .trim_matches('\'');

            match section.as_str() {
                "main" => match key.as_str() {
                    "default" | "default_profile" => {
                        self.default_profile = Profile::from_str(val)?;
                    }
                    "battery_detection" | "battery_aware" => {
                        self.battery_aware = parse_bool(val, idx + 1)?;
                    }
                    "sysfs_acpi_monitor" => {
                        self.sysfs_acpi_monitor = parse_bool(val, idx + 1)?;
                    }
                    "polkit" => {
                        self.polkit = parse_bool(val, idx + 1)?;
                    }
                    "powersave_boost" => {
                        self.powersave_boost = parse_bool(val, idx + 1)?;
                    }
                    "ac_profile" => {
                        self.ac_profile = if val.is_empty() || val.eq_ignore_ascii_case("none") {
                            None
                        } else {
                            Some(Profile::from_str(val)?)
                        };
                    }
                    "battery_profile" => {
                        self.battery_profile = if val.is_empty() || val.eq_ignore_ascii_case("none")
                        {
                            None
                        } else {
                            Some(Profile::from_str(val)?)
                        };
                    }
                    "state_file" => {
                        if !val.is_empty() {
                            self.state_file = PathBuf::from(val);
                        }
                    }
                    other => {
                        warn!("Ignoring unknown config key '[main] {other}'");
                    }
                },
                "actions" => match key.as_str() {
                    "amdgpu_dpm" => {
                        self.action_amdgpu_dpm = parse_bool(val, idx + 1)?;
                    }
                    "amdgpu_panel_power" => {
                        self.action_amdgpu_panel_power = parse_bool(val, idx + 1)?;
                    }
                    other => {
                        warn!("Ignoring unknown action '[actions] {other}'");
                    }
                },
                // Gracefully tolerate legacy tuned-ppd [profiles] and [battery] sections
                "profiles" | "battery" => {}
                other => {
                    warn!("Ignoring unknown config section '[{other}]'");
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default)]
pub struct SavedState {
    pub profile: Option<Profile>,
    pub battery_aware: Option<bool>,
}

impl SavedState {
    pub fn load(path: &Path) -> Self {
        let Ok(content) = fs::read_to_string(path) else {
            return Self::default();
        };
        let trimmed = content.trim();
        // Support plain single-line profile files (like /etc/tuned/ppd_base_profile)
        // as well as key=value state files.
        if !trimmed.contains('=') {
            return Self {
                profile: Profile::from_str(trimmed).ok(),
                battery_aware: None,
            };
        }
        let mut state = Self::default();
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                match k.trim() {
                    "profile" => state.profile = Profile::from_str(v.trim()).ok(),
                    "battery_aware" => state.battery_aware = parse_bool(v.trim(), 0).ok(),
                    _ => {}
                }
            }
        }
        state
    }

    pub fn save(path: &Path, profile: Profile, battery_aware: bool) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let data = format!("profile={}\nbattery_aware={}\n", profile.as_str(), battery_aware);
        if let Err(e) = fs::write(path, data) {
            warn!("Could not persist state to '{}': {e}", path.display());
        }
    }
}

fn parse_bool(val: &str, line: usize) -> Result<bool, String> {
    match val.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(format!("Invalid boolean '{val}' on line {line}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ppd_rs_and_legacy_tuned_ppd_ini() {
        let mut cfg = Config::default();
        let sample = r#"
[main]
default = performance
battery_detection = true
sysfs_acpi_monitor = false
powersave_boost = true
ac_profile = performance
battery_profile = power-saver

[profiles]
power-saver=powersave
balanced=balanced
performance=throughput-performance

[actions]
amdgpu_dpm = true
"#;
        cfg.parse_ini(sample).expect("valid config");
        assert_eq!(cfg.default_profile, Profile::Performance);
        assert!(cfg.battery_aware);
        assert!(!cfg.sysfs_acpi_monitor);
        assert!(cfg.powersave_boost);
        assert_eq!(cfg.ac_profile, Some(Profile::Performance));
        assert_eq!(cfg.battery_profile, Some(Profile::PowerSaver));
        assert!(cfg.action_amdgpu_dpm);
    }
}

