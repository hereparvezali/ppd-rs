use crate::{debug, warn};
use std::collections::HashMap;
use zbus::Connection;
use zbus::fdo::{DBusProxy, Error as FdoError};
use zbus::zvariant::Value;

const POLKIT_DEST: &str = "org.freedesktop.PolicyKit1";
const POLKIT_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";
const POLKIT_IFACE: &str = "org.freedesktop.PolicyKit1.Authority";
const ALLOW_USER_INTERACTION: u32 = 0x1;

/// Checks Polkit authorization for a D-Bus caller on the system bus.
/// - Root callers (UID 0) are always authorized immediately.
/// - If `enabled` is false (e.g. `--no-polkit` or `polkit=false` in config, or
///   running tests on a private session bus), returns `Ok(())`.
/// - If `polkitd` is not installed/running on a minimal system (`ServiceUnknown`
///   / `NameHasNoOwner`), logs a warning and permits active local calls so desktop
///   toggling is not bricked on polkit-less setups.
pub async fn check_authorization(
    conn: &Connection,
    enabled: bool,
    sender: Option<&str>,
    namespace: &str,
    action_suffix: &str,
) -> Result<(), FdoError> {
    if !enabled {
        return Ok(());
    }
    let Some(caller) = sender else {
        return Ok(());
    };

    // Fast-path: allow root (UID 0) without a round-trip to polkitd
    if let Ok(dbus_proxy) = DBusProxy::new(conn).await
        && let Ok(bus_name) = caller.try_into()
        && let Ok(uid) = dbus_proxy.get_connection_unix_user(bus_name).await
        && uid == 0
    {
        return Ok(());
    }

    let action_id = format!("{namespace}.{action_suffix}");
    let mut subject_details: HashMap<&str, Value<'_>> = HashMap::new();
    subject_details.insert("name", Value::from(caller));
    let subject = ("system-bus-name", subject_details);
    let details: HashMap<&str, &str> = HashMap::new();

    let reply = conn
        .call_method(
            Some(POLKIT_DEST),
            POLKIT_PATH,
            Some(POLKIT_IFACE),
            "CheckAuthorization",
            &(subject, action_id.as_str(), details, ALLOW_USER_INTERACTION, ""),
        )
        .await;

    match reply {
        Ok(msg) => {
            let body = msg.body();
            let (is_authorized, _is_challenge, _ret_details): (
                bool,
                bool,
                HashMap<String, String>,
            ) = body
                .deserialize()
                .map_err(|e| FdoError::Failed(format!("Invalid Polkit response: {e}")))?;

            if is_authorized {
                debug!("Polkit authorized '{}' for '{}'", caller, action_id);
                Ok(())
            } else {
                Err(FdoError::AccessDenied(format!(
                    "Not authorized for action '{action_id}'"
                )))
            }
        }
        Err(zbus::Error::MethodError(name, _, _))
            if name.as_str() == "org.freedesktop.DBus.Error.ServiceUnknown"
                || name.as_str() == "org.freedesktop.DBus.Error.NameHasNoOwner" =>
        {
            warn!("Polkit daemon unavailable on D-Bus; allowing '{action_id}' for '{caller}'");
            Ok(())
        }
        Err(e) => Err(FdoError::Failed(format!("Polkit check failed: {e}"))),
    }
}
