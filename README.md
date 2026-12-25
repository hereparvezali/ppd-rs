# ppd-rs

An ultra-lightweight, standalone **Power Profiles Daemon** written in Rust (`~2 MB` RSS, single-threaded `epoll` event loop) that replaces **both** Python daemons (`tuned` + `tuned-ppd`, which normally consume `~65–80 MB` RAM combined) as well as `power-profiles-daemon` and Python `powerprofilesctl`.

## Features

- **Zero Python processes, single OS thread:** Built on `zbus` + `async-io` (`epoll`), `inotify`, and `signalfd` with no background worker thread pool and zero idle CPU wakeups.
- **Full Desktop & Shell Compatibility:** Serves the standard `org.freedesktop.UPower.PowerProfiles` (`/org/freedesktop/UPower/PowerProfiles`) D-Bus API, tested against the properties, signals, and methods expected by **KDE Plasma** (`powerdevil`), **GNOME**, **Waybar** (`power-profiles-daemon` module), and **Noctalia** (`PowerProfilesService`).
- **Direct Kernel `sysfs` Tuning:**
  - **CPU Drivers:** `amd-pstate-epp` (`amd_pstate`), `intel_pstate`, and generic `cpufreq` (`scaling_governor`, `energy_performance_preference`, `energy_perf_bias`, and turbo `boost`).
  - **ACPI Platform Profile:** `/sys/firmware/acpi/platform_profile` and Linux 6.13+ `/sys/class/platform-profile/*`.
  - **Hardware Hotkey Monitoring:** Watches `platform_profile` via `inotify` for laptop firmware hotkeys (`Fn+L` / `Fn+Q`) and updates desktop widgets immediately.
  - **Battery-Aware Tuning:** Reads `/sys/class/power_supply` directly and listens to `org.freedesktop.UPower` (`OnBattery`) signals. In `balanced` mode, automatically switches EPP between `balance_performance` (AC) and `balance_power` (Battery), with optional full profile auto-switching (`ac_profile` / `battery_profile`).
  - **Application Profile Holds:** Full `HoldProfile` / `ReleaseProfile` support with automatic release when the holding client disconnects from D-Bus.
  - **Polkit Authorization:** Native D-Bus `org.freedesktop.PolicyKit1` checks (`<allow_active>yes</allow_active>` for instant GUI toggling without password prompts).
- **Built-in Zero-Python CLI (`ppd-rs` & `powerprofilesctl` symlink):**
  - `ppd-rs list` / `ppd-rs get` / `ppd-rs set <power-saver|balanced|performance>`
  - `ppd-rs toggle` (cycles `power-saver -> balanced -> performance`)
  - `ppd-rs launch -- <command...>` (holds `performance` while running a game or build)

## Installation

### Arch Linux (Recommended — replaces `tuned-ppd` / `power-profiles-daemon` cleanly via `pacman`)

```bash
# Stop tuned / tuned-ppd if currently running
sudo systemctl disable --now tuned-ppd.service tuned.service 2>/dev/null || true

# Build and install package (provides power-profiles-daemon and symlinks powerprofilesctl -> ppd-rs)
makepkg -si

# Enable and start ppd-rs
sudo systemctl enable --now ppd-rs.service
```

### Manual Installation (Any Linux distro)

```bash
cargo build --release
sudo make install
sudo systemctl daemon-reload
sudo systemctl enable --now ppd-rs.service
```

## CLI Usage

```bash
ppd-rs list                  # Show available profiles, detected drivers, and holds
ppd-rs get                   # Print current active profile
ppd-rs set performance       # Switch to performance
ppd-rs toggle                # Cycle power-saver -> balanced -> performance
ppd-rs battery-aware on      # Enable battery-aware EPP tuning
ppd-rs launch -- cargo build # Hold 'performance' while command runs
```

## Configuration (`/etc/ppd-rs.conf`)

```ini
[main]
default = balanced
battery_aware = true
sysfs_acpi_monitor = true
polkit = true
powersave_boost = false
# Optional automatic profile switch on AC/Battery:
# ac_profile = balanced
# battery_profile = power-saver

[actions]
amdgpu_dpm = false
amdgpu_panel_power = false
```
