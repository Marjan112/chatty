use chrono::{format::{DelayedFormat, StrftimeItems}, Local, TimeZone};

pub const MAX_MESSAGES: usize = 200;

pub fn datetime_from_timestamp(secs: i64) -> DelayedFormat<StrftimeItems<'static>> {
    Local.timestamp_opt(secs, 0)
        .unwrap()
        .format("%Y-%m-%d %H:%M")
}

pub fn validate_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();

    if trimmed.is_empty() {
        return Err("name cannot be empty".to_string());
    }
    if trimmed.len() > 25 {
        return Err("name is too long".to_string());
    }
    if !trimmed.chars().all(|c| c.is_alphanumeric() || c == '.' || c == '_' || c == '-') {
        return Err("name must be alphanumeric, can contain dots, underscores and dashes".to_string());
    }

    Ok(trimmed.to_string())
}
