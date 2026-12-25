use crate::config::{Config, SavedState};
use crate::hardware::HardwareBackend;
use crate::polkit::check_authorization;
use crate::profile::{PerformanceDegraded, Profile};
use crate::{debug, info, warn};
use async_lock::Mutex;
use futures_lite::StreamExt;
use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use zbus::fdo::{DBusProxy, Error as FdoError};
use zbus::message::Header;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedValue;
use zbus::{Connection, interface};

pub const MODERN_BUS_NAME: &str = "org.freedesktop.UPower.PowerProfiles";
pub const MODERN_OBJECT_PATH: &str = "/org/freedesktop/UPower/PowerProfiles";

pub const PPD_API_VERSION: &str = "0.30";

const UPOWER_BUS_NAME: &str = "org.freedesktop.UPower";
const UPOWER_OBJECT_PATH: &str = "/org/freedesktop/UPower";
const UPOWER_INTERFACE: &str = "org.freedesktop.UPower";

#[derive(Clone, Debug)]
pub struct ProfileHold {
    pub cookie: u32,
    pub profile: Profile,
    pub reason: String,
    pub application_id: String,
    pub caller: String,
}

pub struct InnerState {
    pub config: Config,
    pub config_path: Option<PathBuf>,
    pub hw: HardwareBackend,
    pub base_profile: Profile,
    pub active_profile: Profile,
    pub on_battery: bool,
    pub degraded: PerformanceDegraded,
    pub holds: Vec<ProfileHold>,
    pub next_cookie: u32,
}

impl InnerState {
    pub fn effective_hold_profile(&self) -> Option<Profile> {
        if self.holds.is_empty() {
            return None;
        }
        // Standard PPD spec: power-saver hold takes precedence over performance holds
        if self.holds.iter().any(|h| h.profile == Profile::PowerSaver) {
            Some(Profile::PowerSaver)
        } else {
            Some(Profile::Performance)
        }
    }

    pub fn profiles_dbus_array(&self) -> Vec<HashMap<String, OwnedValue>> {
        let cpu_drv = self.hw.cpu_driver();
        let plat_drv = self.hw.platform_driver();
        let legacy_drv = self.hw.combined_driver_label();

        self.hw
            .available_profiles()
            .iter()
            .map(|p| {
                let mut map = HashMap::with_capacity(4);
                map.insert("Profile".to_string(), str_val(p.as_str()));
                map.insert("CpuDriver".to_string(), str_val(cpu_drv));
                map.insert("PlatformDriver".to_string(), str_val(plat_drv));
                map.insert("Driver".to_string(), str_val(legacy_drv));
                map
            })
            .collect()
    }

    pub fn holds_dbus_array(&self) -> Vec<HashMap<String, OwnedValue>> {
        self.holds
            .iter()
            .map(|h| {
                let mut map = HashMap::with_capacity(3);
                map.insert("ApplicationId".to_string(), str_val(&h.application_id));
                map.insert("Profile".to_string(), str_val(h.profile.as_str()));
                map.insert("Reason".to_string(), str_val(&h.reason));
                map
            })
            .collect()
    }

    pub fn actions_list(&self) -> Vec<String> {
        self.hw
            .actions_state(&self.config)
            .into_iter()
            .map(|a| a.name.to_string())
            .collect()
    }

    pub fn actions_info_dbus_array(&self) -> Vec<HashMap<String, OwnedValue>> {
        self.hw
            .actions_state(&self.config)
            .into_iter()
            .map(|a| {
                let mut map = HashMap::with_capacity(3);
                map.insert("Name".to_string(), str_val(a.name));
                map.insert("Description".to_string(), str_val(a.description));
                map.insert("Enabled".to_string(), OwnedValue::from(a.enabled));
                map
            })
            .collect()
    }

    fn allocate_cookie(&mut self) -> u32 {
        loop {
            let c = self.next_cookie;
            self.next_cookie = self.next_cookie.wrapping_add(1);
            if c != 0 && !self.holds.iter().any(|h| h.cookie == c) {
                return c;
            }
        }
    }

    fn clear_all_holds(&mut self) -> Vec<u32> {
        let cookies: Vec<u32> = self.holds.iter().map(|h| h.cookie).collect();
        self.holds.clear();
        cookies
    }

    pub fn save_state(&self) {
        SavedState::save(
            &self.config.state_file,
            self.base_profile,
            self.config.battery_aware,
        );
    }
}

pub struct Controller {
    pub state: Mutex<InnerState>,
}

impl Controller {
    pub fn new(mut config: Config, config_path: Option<PathBuf>, mut hw: HardwareBackend) -> Self {
        let saved = SavedState::load(&config.state_file);
        if let Some(ba) = saved.battery_aware {
            config.battery_aware = ba;
        }

        let on_battery = hw.detect_on_battery_sysfs().unwrap_or(false);
        let initial_profile = match (on_battery, config.battery_profile, config.ac_profile) {
            (true, Some(bp), _) => bp,
            (false, _, Some(ap)) => ap,
            _ => saved
                .profile
                .filter(|p| hw.available_profiles().contains(p))
                .unwrap_or(config.default_profile),
        };

        let degraded = hw.read_performance_degraded();
        hw.apply_profile(initial_profile, on_battery, &config);
        SavedState::save(&config.state_file, initial_profile, config.battery_aware);

        info!(
            "Initialized profile='{}' (on_battery={}, battery_aware={})",
            initial_profile, on_battery, config.battery_aware
        );

        Self {
            state: Mutex::new(InnerState {
                config,
                config_path,
                hw,
                base_profile: initial_profile,
                active_profile: initial_profile,
                on_battery,
                degraded,
                holds: Vec::new(),
                next_cookie: 1,
            }),
        }
    }

    pub async fn handle_set_active_profile(
        &self,
        conn: &Connection,
        header: Option<&Header<'_>>,
        profile_str: &str,
    ) -> Result<(), FdoError> {
        let sender = header.and_then(|h| h.sender()).map(|s| s.as_str());
        let polkit_enabled = self.state.lock().await.config.polkit;
        check_authorization(conn, polkit_enabled, sender, MODERN_BUS_NAME, "switch-profile").await?;

        let target = Profile::from_str(profile_str).map_err(FdoError::InvalidArgs)?;

        let released_cookies = {
            let mut st = self.state.lock().await;
            if !st.hw.available_profiles().contains(&target) {
                return Err(FdoError::InvalidArgs(format!(
                    "Unsupported profile '{profile_str}'"
                )));
            }

            let released = st.clear_all_holds();
            let on_bat = st.on_battery;
            let cfg = st.config.clone();
            st.hw.apply_profile(target, on_bat, &cfg);

            st.active_profile = target;
            st.base_profile = target;
            st.save_state();
            info!("ActiveProfile set to '{}'", target);
            released
        };

        if !released_cookies.is_empty() {
            for cookie in released_cookies {
                emit_profile_released(conn, cookie).await;
            }
            emit_holds_changed(conn).await;
        }
        Ok(())
    }

    pub async fn handle_set_battery_aware(
        &self,
        conn: &Connection,
        header: Option<&Header<'_>>,
        battery_aware: bool,
    ) -> Result<(), FdoError> {
        let sender = header.and_then(|h| h.sender()).map(|s| s.as_str());
        let polkit_enabled = self.state.lock().await.config.polkit;
        check_authorization(
            conn,
            polkit_enabled,
            sender,
            MODERN_BUS_NAME,
            "configure-battery-aware",
        )
        .await?;

        let mut st = self.state.lock().await;
        st.config.battery_aware = battery_aware;
        let active = st.active_profile;
        let on_bat = st.on_battery;
        let cfg = st.config.clone();
        st.hw.apply_profile(active, on_bat, &cfg);
        st.save_state();
        info!("BatteryAware set to {}", battery_aware);
        Ok(())
    }

    pub async fn handle_hold_profile(
        &self,
        conn: &Connection,
        header: &Header<'_>,
        profile_str: &str,
        reason: &str,
        application_id: &str,
    ) -> Result<u32, FdoError> {
        let sender = header.sender().map(|s| s.as_str());
        let polkit_enabled = self.state.lock().await.config.polkit;
        check_authorization(conn, polkit_enabled, sender, MODERN_BUS_NAME, "hold-profile").await?;

        let profile = Profile::from_str(profile_str).map_err(FdoError::InvalidArgs)?;
        if profile != Profile::PowerSaver && profile != Profile::Performance {
            return Err(FdoError::InvalidArgs(
                "Only 'power-saver' and 'performance' profiles may be held".to_string(),
            ));
        }
        let caller = sender.unwrap_or("").to_string();

        let (cookie, profile_changed) = {
            let mut st = self.state.lock().await;
            let cookie = st.allocate_cookie();
            st.holds.push(ProfileHold {
                cookie,
                profile,
                reason: reason.to_string(),
                application_id: application_id.to_string(),
                caller,
            });
            let effective = st.effective_hold_profile().unwrap_or(st.base_profile);
            let on_bat = st.on_battery;
            let cfg = st.config.clone();
            st.hw.apply_profile(effective, on_bat, &cfg);
            let changed = st.active_profile != effective;
            st.active_profile = effective;
            info!(
                "Added hold cookie={} profile='{}' app='{}' reason='{}'",
                cookie, profile, application_id, reason
            );
            (cookie, changed)
        };

        emit_holds_changed(conn).await;
        if profile_changed {
            emit_active_profile_changed(conn).await;
        }
        Ok(cookie)
    }

    pub async fn handle_release_profile(
        &self,
        conn: &Connection,
        header: &Header<'_>,
        cookie: u32,
    ) -> Result<(), FdoError> {
        let sender = header.sender().map(|s| s.as_str());
        let polkit_enabled = self.state.lock().await.config.polkit;
        check_authorization(conn, polkit_enabled, sender, MODERN_BUS_NAME, "release-profile").await?;

        let profile_changed = {
            let mut st = self.state.lock().await;
            let Some(pos) = st.holds.iter().position(|h| h.cookie == cookie) else {
                return Err(FdoError::InvalidArgs(format!(
                    "No active hold for cookie '{cookie}'"
                )));
            };
            if let Some(caller) = sender
                && !st.holds[pos].caller.is_empty()
                && st.holds[pos].caller != caller
            {
                return Err(FdoError::AccessDenied(
                    "Cannot release a profile hold initiated by another process".to_string(),
                ));
            }
            let removed = st.holds.remove(pos);
            info!(
                "Released hold cookie={} profile='{}' app='{}'",
                cookie, removed.profile, removed.application_id
            );

            let next_profile = st.effective_hold_profile().unwrap_or(st.base_profile);
            let on_bat = st.on_battery;
            let cfg = st.config.clone();
            st.hw.apply_profile(next_profile, on_bat, &cfg);
            let changed = st.active_profile != next_profile;
            st.active_profile = next_profile;
            changed
        };

        emit_profile_released(conn, cookie).await;
        emit_holds_changed(conn).await;
        if profile_changed {
            emit_active_profile_changed(conn).await;
        }
        Ok(())
    }

    pub async fn handle_set_action_enabled(
        &self,
        conn: &Connection,
        header: &Header<'_>,
        action: &str,
        enabled: bool,
    ) -> Result<(), FdoError> {
        let sender = header.sender().map(|s| s.as_str());
        let polkit_enabled = self.state.lock().await.config.polkit;
        check_authorization(conn, polkit_enabled, sender, MODERN_BUS_NAME, "configure-action").await?;

        {
            let mut st = self.state.lock().await;
            let available = st.hw.actions_state(&st.config);
            if !available.iter().any(|a| a.name == action && a.supported) {
                return Err(FdoError::InvalidArgs(format!(
                    "Unsupported action '{action}'"
                )));
            }
            match action {
                "amdgpu_dpm" => st.config.action_amdgpu_dpm = enabled,
                "amdgpu_panel_power" => st.config.action_amdgpu_panel_power = enabled,
                _ => {
                    return Err(FdoError::InvalidArgs(format!("Unknown action '{action}'")));
                }
            }
            let active = st.active_profile;
            let on_bat = st.on_battery;
            let cfg = st.config.clone();
            st.hw.apply_profile(active, on_bat, &cfg);
            info!("Action '{}' enabled={}", action, enabled);
        }

        emit_actions_info_changed(conn).await;
        Ok(())
    }

    pub async fn handle_caller_disconnected(&self, conn: &Connection, vanished_name: &str) {
        let (released_cookies, profile_changed) = {
            let mut st = self.state.lock().await;
            if !st.holds.iter().any(|h| h.caller == vanished_name) {
                return;
            }
            let mut released = Vec::new();
            st.holds.retain(|h| {
                if h.caller == vanished_name {
                    info!(
                        "Application '{}' ({}) disconnected; releasing hold cookie={}",
                        h.application_id, vanished_name, h.cookie
                    );
                    released.push(h.cookie);
                    false
                } else {
                    true
                }
            });
            let next_profile = st.effective_hold_profile().unwrap_or(st.base_profile);
            let on_bat = st.on_battery;
            let cfg = st.config.clone();
            st.hw.apply_profile(next_profile, on_bat, &cfg);
            let changed = st.active_profile != next_profile;
            st.active_profile = next_profile;
            (released, changed)
        };

        for cookie in released_cookies {
            emit_profile_released(conn, cookie).await;
        }
        emit_holds_changed(conn).await;
        if profile_changed {
            emit_active_profile_changed(conn).await;
        }
    }

    pub async fn handle_battery_change(&self, conn: &Connection, new_on_battery: bool) {
        let profile_changed = {
            let mut st = self.state.lock().await;
            if st.on_battery == new_on_battery {
                return;
            }
            st.on_battery = new_on_battery;
            info!(
                "Power source changed: {}",
                if new_on_battery {
                    "DC (battery)"
                } else {
                    "AC (plugged in)"
                }
            );

            let auto_target = if st.holds.is_empty() {
                if new_on_battery {
                    st.config.battery_profile
                } else {
                    st.config.ac_profile
                }
            } else {
                None
            };

            let target = auto_target.unwrap_or(st.active_profile);
            let cfg = st.config.clone();
            st.hw.apply_profile(target, new_on_battery, &cfg);
            let changed = st.active_profile != target;
            if auto_target.is_some() {
                st.base_profile = target;
                st.active_profile = target;
                st.save_state();
            }
            changed
        };

        if profile_changed {
            emit_active_profile_changed(conn).await;
        }
    }

    pub async fn handle_platform_hotkey(&self, conn: &Connection) {
        let (released_cookies, profile_changed) = {
            let mut st = self.state.lock().await;
            if !st.config.sysfs_acpi_monitor || st.hw.is_recent_self_platform_write() {
                return;
            }
            let Some(new_profile) = st.hw.read_platform_profile() else {
                return;
            };
            if new_profile == st.active_profile && st.holds.is_empty() {
                return;
            }
            info!("Hardware ACPI hotkey changed platform profile to '{}'", new_profile);
            let released = st.clear_all_holds();
            let on_bat = st.on_battery;
            let cfg = st.config.clone();
            st.hw.apply_profile(new_profile, on_bat, &cfg);
            let changed = st.active_profile != new_profile;
            st.active_profile = new_profile;
            st.base_profile = new_profile;
            st.save_state();
            (released, changed)
        };

        if !released_cookies.is_empty() {
            for cookie in released_cookies {
                emit_profile_released(conn, cookie).await;
            }
            emit_holds_changed(conn).await;
        }
        if profile_changed {
            emit_active_profile_changed(conn).await;
        }
    }

    pub async fn handle_degraded_check(&self, conn: &Connection) {
        let changed = {
            let mut st = self.state.lock().await;
            let current = st.hw.read_performance_degraded();
            if current == st.degraded {
                false
            } else {
                info!("PerformanceDegraded changed to '{}'", current.as_str());
                st.degraded = current;
                true
            }
        };

        if changed {
            emit_degraded_changed(conn).await;
        }
    }

    pub async fn reload_config(&self, conn: &Connection) {
        let (released_cookies, profile_changed) = {
            let mut st = self.state.lock().await;
            let cfg_path = st.config_path.clone();
            let new_cfg = match Config::load(cfg_path.as_deref()) {
                Ok(c) => c,
                Err(e) => {
                    warn!("SIGHUP config reload failed: {e}");
                    return;
                }
            };
            info!("Reloading configuration on SIGHUP");
            let released = st.clear_all_holds();
            st.config = new_cfg;
            st.hw = HardwareBackend::detect();
            if let Some(sys_bat) = st.hw.detect_on_battery_sysfs() {
                st.on_battery = sys_bat;
            }
            let target = st.base_profile;
            let on_bat = st.on_battery;
            let cfg = st.config.clone();
            st.hw.apply_profile(target, on_bat, &cfg);
            let changed = st.active_profile != target;
            st.active_profile = target;
            (released, changed)
        };

        for cookie in released_cookies {
            emit_profile_released(conn, cookie).await;
        }
        emit_holds_changed(conn).await;
        if profile_changed {
            emit_active_profile_changed(conn).await;
        }
    }
}

pub struct ModernPowerProfiles {
    pub ctrl: Arc<Controller>,
}

#[interface(name = "org.freedesktop.UPower.PowerProfiles")]
impl ModernPowerProfiles {
    async fn hold_profile(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        profile: &str,
        reason: &str,
        application_id: &str,
    ) -> Result<u32, FdoError> {
        self.ctrl
            .handle_hold_profile(conn, &header, profile, reason, application_id)
            .await
    }

    async fn release_profile(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        cookie: u32,
    ) -> Result<(), FdoError> {
        self.ctrl.handle_release_profile(conn, &header, cookie).await
    }

    async fn set_action_enabled(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        action: &str,
        enabled: bool,
    ) -> Result<(), FdoError> {
        self.ctrl
            .handle_set_action_enabled(conn, &header, action, enabled)
            .await
    }

    #[zbus(signal)]
    pub async fn profile_released(emitter: &SignalEmitter<'_>, cookie: u32) -> zbus::Result<()>;

    #[zbus(property)]
    async fn active_profile(&self) -> String {
        self.ctrl.state.lock().await.active_profile.as_str().to_string()
    }

    #[zbus(property)]
    async fn set_active_profile(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Option<Header<'_>>,
        profile: &str,
    ) -> Result<(), FdoError> {
        self.ctrl
            .handle_set_active_profile(conn, header.as_ref(), profile)
            .await
    }

    #[zbus(property)]
    async fn performance_inhibited(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    async fn performance_degraded(&self) -> String {
        self.ctrl.state.lock().await.degraded.as_str().to_string()
    }

    #[zbus(property)]
    async fn profiles(&self) -> Vec<HashMap<String, OwnedValue>> {
        self.ctrl.state.lock().await.profiles_dbus_array()
    }

    #[zbus(property)]
    async fn actions(&self) -> Vec<String> {
        self.ctrl.state.lock().await.actions_list()
    }

    #[zbus(property)]
    async fn actions_info(&self) -> Vec<HashMap<String, OwnedValue>> {
        self.ctrl.state.lock().await.actions_info_dbus_array()
    }

    #[zbus(property)]
    async fn active_profile_holds(&self) -> Vec<HashMap<String, OwnedValue>> {
        self.ctrl.state.lock().await.holds_dbus_array()
    }

    #[zbus(property)]
    async fn battery_aware(&self) -> bool {
        self.ctrl.state.lock().await.config.battery_aware
    }

    #[zbus(property)]
    async fn set_battery_aware(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Option<Header<'_>>,
        battery_aware: bool,
    ) -> Result<(), FdoError> {
        self.ctrl
            .handle_set_battery_aware(conn, header.as_ref(), battery_aware)
            .await
    }

    #[zbus(property)]
    async fn version(&self) -> String {
        PPD_API_VERSION.to_string()
    }
}

/// Listens to `org.freedesktop.DBus.NameOwnerChanged` to auto-release profile holds
/// when the holding client process exits, and listens to `org.freedesktop.UPower`
/// `PropertiesChanged` for `OnBattery` transitions.
pub async fn watch_dbus_events(conn: Connection, ctrl: Arc<Controller>) {
    // Query initial UPower OnBattery state if UPower is running
    if let Ok(val) = query_upower_on_battery(&conn).await {
        ctrl.handle_battery_change(&conn, val).await;
    }

    let Ok(dbus_proxy) = DBusProxy::new(&conn).await else {
        return;
    };

    // Subscribe to UPower PropertiesChanged via a lightweight match rule
    let upower_rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(UPOWER_BUS_NAME)
        .and_then(|b| b.path(UPOWER_OBJECT_PATH))
        .and_then(|b| b.interface("org.freedesktop.DBus.Properties"))
        .and_then(|b| b.member("PropertiesChanged"))
        .ok()
        .map(|b| b.build());

    let mut msg_stream = if let Some(rule) = upower_rule {
        let _ = dbus_proxy.add_match_rule(rule).await;
        Some(zbus::MessageStream::from(&conn))
    } else {
        None
    };

    let mut name_changes = dbus_proxy.receive_name_owner_changed().await.ok();

    loop {
        let next_event = async {
            futures_lite::future::or(
                async {
                    if let Some(stream) = &mut name_changes
                        && let Some(sig) = stream.next().await
                    {
                        return EventItem::NameOwner(sig);
                    }
                    futures_lite::future::pending().await
                },
                async {
                    if let Some(stream) = &mut msg_stream
                        && let Some(Ok(msg)) = stream.next().await
                    {
                        return EventItem::Message(msg);
                    }
                    futures_lite::future::pending().await
                },
            )
            .await
        };

        match next_event.await {
            EventItem::NameOwner(sig) => {
                if let Ok(args) = sig.args()
                    && args.new_owner().is_none()
                    && args.name().starts_with(':')
                {
                    ctrl.handle_caller_disconnected(&conn, args.name().as_str())
                        .await;
                }
            }
            EventItem::Message(msg) => {
                let hdr = msg.header();
                if hdr.path().map(|p| p.as_str()) == Some(UPOWER_OBJECT_PATH)
                    && hdr.member().map(|m| m.as_str()) == Some("PropertiesChanged")
                    && let Ok((iface, changed, _invalidated)) = msg
                        .body()
                        .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
                    && iface == UPOWER_INTERFACE
                {
                    if let Some(val) = changed.get("OnBattery") {
                        if let Ok(on_bat) = bool::try_from(val) {
                            debug!("UPower OnBattery signal: {}", on_bat);
                            ctrl.handle_battery_change(&conn, on_bat).await;
                        }
                    } else if let Ok(on_bat) = query_upower_on_battery(&conn).await {
                        ctrl.handle_battery_change(&conn, on_bat).await;
                    }
                }
            }
        }
    }
}

enum EventItem {
    NameOwner(zbus::fdo::NameOwnerChanged),
    Message(zbus::Message),
}

async fn query_upower_on_battery(conn: &Connection) -> Result<bool, zbus::Error> {
    let reply = conn
        .call_method(
            Some(UPOWER_BUS_NAME),
            UPOWER_OBJECT_PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(UPOWER_INTERFACE, "OnBattery"),
        )
        .await?;
    let val: OwnedValue = reply.body().deserialize()?;
    bool::try_from(&val).map_err(|e| zbus::Error::Failure(e.to_string()))
}

fn str_val(s: &str) -> OwnedValue {
    OwnedValue::try_from(zbus::zvariant::Value::from(s)).expect("valid D-Bus string")
}

async fn emit_active_profile_changed(conn: &Connection) {
    if let Ok(iface) = conn
        .object_server()
        .interface::<_, ModernPowerProfiles>(MODERN_OBJECT_PATH)
        .await
    {
        let _ = iface
            .get()
            .await
            .active_profile_changed(iface.signal_emitter())
            .await;
    }
}

async fn emit_holds_changed(conn: &Connection) {
    if let Ok(iface) = conn
        .object_server()
        .interface::<_, ModernPowerProfiles>(MODERN_OBJECT_PATH)
        .await
    {
        let _ = iface
            .get()
            .await
            .active_profile_holds_changed(iface.signal_emitter())
            .await;
    }
}

async fn emit_degraded_changed(conn: &Connection) {
    if let Ok(iface) = conn
        .object_server()
        .interface::<_, ModernPowerProfiles>(MODERN_OBJECT_PATH)
        .await
    {
        let _ = iface
            .get()
            .await
            .performance_degraded_changed(iface.signal_emitter())
            .await;
    }
}

async fn emit_actions_info_changed(conn: &Connection) {
    if let Ok(iface) = conn
        .object_server()
        .interface::<_, ModernPowerProfiles>(MODERN_OBJECT_PATH)
        .await
    {
        let _ = iface
            .get()
            .await
            .actions_info_changed(iface.signal_emitter())
            .await;
    }
}

async fn emit_profile_released(conn: &Connection, cookie: u32) {
    if let Ok(iface) = conn
        .object_server()
        .interface::<_, ModernPowerProfiles>(MODERN_OBJECT_PATH)
        .await
    {
        let _ = ModernPowerProfiles::profile_released(iface.signal_emitter(), cookie).await;
    }
}
