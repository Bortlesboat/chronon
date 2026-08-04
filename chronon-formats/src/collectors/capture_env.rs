//! Capture host and user helpers.

fn first_nonempty_env(names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
}

#[must_use]
pub fn current_host() -> String {
    hostname::get()
        .ok()
        .and_then(|name| name.into_string().ok())
        .filter(|name| !name.is_empty())
        .or_else(|| first_nonempty_env(&["HOSTNAME"]))
        .unwrap_or_else(|| "unknown".to_string())
}

#[must_use]
#[cfg(feature = "pyroscope")]
pub(crate) fn current_user() -> String {
    first_nonempty_env(&["USER", "LOGNAME", "USERNAME"]).unwrap_or_else(|| "unknown".to_string())
}
