macro_rules! chat_error {
    ($messages:expr, $($arg:tt)*) => {
        $messages.add_message(Line::styled(format!("ERROR: {}", format!($($arg)*)), Style::default().fg(Color::LightRed)))
    }
}

macro_rules! chat_warn {
    ($messages:expr, $($arg:tt)*) => {
        $messages.add_message(Line::styled(format!("WARNING: {}", format!($($arg)*)), Style::default().fg(Color::Yellow)))
    }
}

macro_rules! log_warn {
    ($($arg:tt)*) => {
        logger::log_impl("WARNING", format_args!($($arg)*))
    }
}

pub(crate) use chat_error;
pub(crate) use chat_warn;

pub(crate) use log_warn;
