use std::fmt;
use std::str::FromStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Profile {
    PowerSaver,
    Balanced,
    Performance,
}

impl Profile {
    pub const ALL: [Profile; 3] = [Profile::PowerSaver, Profile::Balanced, Profile::Performance];

    pub const fn as_str(self) -> &'static str {
        match self {
            Profile::PowerSaver => "power-saver",
            Profile::Balanced => "balanced",
            Profile::Performance => "performance",
        }
    }

    /// Cycles through available profiles in standard UI toggle order:
    /// power-saver -> balanced -> performance -> power-saver
    pub fn next(self, available: &[Profile]) -> Profile {
        if available.is_empty() {
            return self;
        }
        if let Some(pos) = available.iter().position(|&p| p == self) {
            available[(pos + 1) % available.len()]
        } else {
            available[0]
        }
    }

    pub fn from_acpi_platform_profile(s: &str) -> Option<Self> {
        match s.trim() {
            "low-power" | "quiet" | "cool" => Some(Profile::PowerSaver),
            "balanced" | "balanced-performance" => Some(Profile::Balanced),
            "performance" => Some(Profile::Performance),
            _ => None,
        }
    }
}

impl fmt::Display for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Profile {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "power-saver" | "powersave" => Ok(Profile::PowerSaver),
            "balanced" => Ok(Profile::Balanced),
            "performance" => Ok(Profile::Performance),
            other => Err(format!("Invalid profile '{other}'")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PerformanceDegraded {
    None,
    LapDetected,
    HighOperatingTemperature,
}

impl PerformanceDegraded {
    pub const fn as_str(self) -> &'static str {
        match self {
            PerformanceDegraded::None => "",
            PerformanceDegraded::LapDetected => "lap-detected",
            PerformanceDegraded::HighOperatingTemperature => "high-operating-temperature",
        }
    }
}
