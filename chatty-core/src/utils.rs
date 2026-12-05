use chrono::{format::{DelayedFormat, StrftimeItems}, Local, TimeZone};

pub const MAX_MESSAGES: usize = 200;

pub fn datetime_from_timestamp(secs: i64) -> DelayedFormat<StrftimeItems<'static>> {
    Local.timestamp_opt(secs, 0)
        .unwrap()
        .format("%Y-%m-%d %H:%M")
}

pub fn validate_name(name: &str) -> std::io::Result<String> {
    let trimmed = name.trim();

    if trimmed.is_empty() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "name cannot be empty"));
    }
    if trimmed.len() > 25 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "name is too long"));
    }
    if !trimmed.chars().all(|c| c.is_alphanumeric() || c == '.' || c == '_' || c == '-') {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "name must be alphanumeric, can contain dots, underscores and dashes"));
    }

    Ok(trimmed.to_string())
}
