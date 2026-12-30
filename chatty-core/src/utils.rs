use chrono::{format::{DelayedFormat, StrftimeItems}, Local, TimeZone};

pub const MAX_MESSAGES: usize = 200;

pub const DEFAULT_COLORS: &[&str] = &[
    "red",
    "green",
    "yellow",
    "blue",
    "magenta",
    "cyan",
    "lightred",
    "lightgreen",
    "lightyellow",
    "lightblue",
    "lightmagenta"
];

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

pub fn validate_color(color: &str) -> Result<String, String> {
    let trimmed = color.trim();

    if let Some(hex) = trimmed.strip_prefix('#') {
        if hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Ok(trimmed.to_lowercase());
        }
        return Err("hex color must be in the form #rrggbb".to_string());
    }

    let lowercase = trimmed.to_lowercase();
    DEFAULT_COLORS.iter()
        .find(|name| **name == lowercase)
        .map(|name| name.to_string())
        .ok_or_else(|| format!("color must be a hex code (#rrggbb) or one of these: {DEFAULT_COLORS:?}"))
}
