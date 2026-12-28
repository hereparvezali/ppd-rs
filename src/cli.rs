use crate::dbus_service::{MODERN_BUS_NAME, MODERN_OBJECT_PATH};
use crate::profile::Profile;
use std::collections::HashMap;
use std::str::FromStr;
use zbus::{Connection, OwnedVariant, Variant};

#[derive(Debug, PartialEq, Eq)]
pub enum ClientCommand {
    Get,
    Set(String),
    Toggle,
    List,
    Version,
    ConfigureBatteryAware(bool),
    Launch {
        profile: String,
        reason: String,
        app_id: String,
        command: Vec<String>,
    },
}

pub async fn run_client(cmd: ClientCommand, use_session_bus: bool) -> Result<(), String> {
    let conn = if use_session_bus {
        Connection::session().await
    } else {
        Connection::system().await
    }
    .map_err(|e| format!("Failed to connect to D-Bus: {e}"))?;

    match cmd {
        ClientCommand::Get => {
            let active = get_string_prop(&conn, "ActiveProfile").await?;
            println!("{active}");
        }
        ClientCommand::Set(profile) => {
            // Validate locally first for clearer CLI errors
            let canonical = Profile::from_str(&profile)?;
            set_prop(&conn, "ActiveProfile", Variant::from(canonical.as_str())).await?;
        }
        ClientCommand::Toggle => {
            let active_str = get_string_prop(&conn, "ActiveProfile").await?;
            let current = Profile::from_str(&active_str).unwrap_or(Profile::Balanced);
            let profiles = get_profiles(&conn).await.unwrap_or_else(|_| Profile::ALL.to_vec());
            let next = current.next(&profiles);
            set_prop(&conn, "ActiveProfile", Variant::from(next.as_str())).await?;
            println!("{}", next.as_str());
        }
        ClientCommand::List => {
            let all = get_all_props(&conn).await?;
            let active = all
                .get("ActiveProfile")
                .and_then(|v| <&str>::try_from(v).ok())
                .unwrap_or("unknown");
            let degraded = all
                .get("PerformanceDegraded")
                .and_then(|v| <&str>::try_from(v).ok())
                .unwrap_or("");
            let battery_aware = all
                .get("BatteryAware")
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(true);

            if let Some(profiles_val) = all.get("Profiles")
                && let Ok(profiles) =
                    <Vec<HashMap<String, OwnedVariant>>>::try_from(profiles_val.clone())
            {
                for (idx, entry) in profiles.iter().enumerate() {
                    if idx > 0 {
                        println!();
                    }
                    let name = entry
                        .get("Profile")
                        .and_then(|v| <&str>::try_from(v).ok())
                        .unwrap_or("unknown");
                    let cpu_drv = entry
                        .get("CpuDriver")
                        .and_then(|v| <&str>::try_from(v).ok())
                        .unwrap_or("unknown");
                    let plat_drv = entry
                        .get("PlatformDriver")
                        .and_then(|v| <&str>::try_from(v).ok())
                        .unwrap_or("placeholder");

                    let marker = if name == active { '*' } else { ' ' };
                    println!("{marker} {name}:");
                    println!("    CpuDriver:      {cpu_drv}");
                    println!("    PlatformDriver: {plat_drv}");
                    if name == "performance" && !degraded.is_empty() {
                        println!("    Degraded:       yes ({degraded})");
                    }
                }
            }
            println!("\nBatteryAware: {battery_aware}");

            if let Some(holds_val) = all.get("ActiveProfileHolds")
                && let Ok(holds) =
                    <Vec<HashMap<String, OwnedVariant>>>::try_from(holds_val.clone())
                && !holds.is_empty()
            {
                println!("\nHolds:");
                for h in holds {
                    let app = h
                        .get("ApplicationId")
                        .and_then(|v| <&str>::try_from(v).ok())
                        .unwrap_or("unknown");
                    let prof = h
                        .get("Profile")
                        .and_then(|v| <&str>::try_from(v).ok())
                        .unwrap_or("unknown");
                    let reason = h
                        .get("Reason")
                        .and_then(|v| <&str>::try_from(v).ok())
                        .unwrap_or("");
                    println!("  - {prof} held by '{app}' ({reason})");
                }
            }
        }
        ClientCommand::Version => {
            let ver = get_string_prop(&conn, "Version").await?;
            println!(
                "ppd-rs {} (PPD D-Bus API {})",
                env!("CARGO_PKG_VERSION"),
                ver
            );
        }
        ClientCommand::ConfigureBatteryAware(enable) => {
            set_prop(&conn, "BatteryAware", Variant::from(enable)).await?;
        }
        ClientCommand::Launch {
            profile,
            reason,
            app_id,
            command,
        } => {
            if command.is_empty() {
                return Err("Usage: launch [-p PROFILE] [-r REASON] [-i APP_ID] [--] COMMAND...".to_string());
            }
            let canonical = Profile::from_str(&profile)?;
            let reply = conn
                .call_method(
                    Some(MODERN_BUS_NAME),
                    MODERN_OBJECT_PATH,
                    Some(MODERN_BUS_NAME),
                    "HoldProfile",
                    &(canonical.as_str(), reason.as_str(), app_id.as_str()),
                )
                .await
                .map_err(|e| format!("HoldProfile failed: {e}"))?;
            let cookie: u32 = reply
                .body()
                .deserialize()
                .map_err(|e| format!("Failed to decode hold cookie: {e}"))?;

            let status = std::process::Command::new(&command[0])
                .args(&command[1..])
                .status()
                .map_err(|e| format!("Failed to execute '{}': {e}", command[0]));

            let _ = conn
                .call_method(
                    Some(MODERN_BUS_NAME),
                    MODERN_OBJECT_PATH,
                    Some(MODERN_BUS_NAME),
                    "ReleaseProfile",
                    &(cookie,),
                )
                .await;

            let exit_status = status?;
            if !exit_status.success() {
                std::process::exit(exit_status.code().unwrap_or(1));
            }
        }
    }

    Ok(())
}

async fn get_all_props(conn: &Connection) -> Result<HashMap<String, OwnedVariant>, String> {
    let reply = conn
        .call_method(
            Some(MODERN_BUS_NAME),
            MODERN_OBJECT_PATH,
            Some("org.freedesktop.DBus.Properties"),
            "GetAll",
            &(MODERN_BUS_NAME,),
        )
        .await
        .map_err(|e| format!("D-Bus GetAll failed (is ppd-rs running?): {e}"))?;
    reply
        .body()
        .deserialize()
        .map_err(|e| format!("Failed to decode properties: {e}"))
}

async fn get_string_prop(conn: &Connection, prop: &str) -> Result<String, String> {
    let reply = conn
        .call_method(
            Some(MODERN_BUS_NAME),
            MODERN_OBJECT_PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(MODERN_BUS_NAME, prop),
        )
        .await
        .map_err(|e| format!("D-Bus Get('{prop}') failed (is ppd-rs running?): {e}"))?;
    let val: OwnedVariant = reply
        .body()
        .deserialize()
        .map_err(|e| format!("Failed to decode '{prop}': {e}"))?;
    <&str>::try_from(&val)
        .map(str::to_string)
        .map_err(|e| format!("Unexpected type for '{prop}': {e}"))
}

async fn get_profiles(conn: &Connection) -> Result<Vec<Profile>, String> {
    let all = get_all_props(conn).await?;
    let Some(profiles_val) = all.get("Profiles") else {
        return Ok(Profile::ALL.to_vec());
    };
    let entries = <Vec<HashMap<String, OwnedVariant>>>::try_from(profiles_val.clone())
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for entry in entries {
        if let Some(name) = entry
            .get("Profile")
            .and_then(|v| <&str>::try_from(v).ok())
            && let Ok(p) = Profile::from_str(name)
        {
            out.push(p);
        }
    }
    if out.is_empty() {
        Ok(Profile::ALL.to_vec())
    } else {
        Ok(out)
    }
}

async fn set_prop(conn: &Connection, prop: &str, val: Variant<'_>) -> Result<(), String> {
    conn.call_method(
        Some(MODERN_BUS_NAME),
        MODERN_OBJECT_PATH,
        Some("org.freedesktop.DBus.Properties"),
        "Set",
        &(MODERN_BUS_NAME, prop, val),
    )
    .await
    .map_err(|e| format!("D-Bus Set('{prop}') failed: {e}"))?;
    Ok(())
}
