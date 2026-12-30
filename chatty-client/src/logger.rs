use std::{fmt, sync::{OnceLock, Mutex}};

static LOGGER: OnceLock<Mutex<Vec<(&str, String)>>> = OnceLock::new();

pub struct Logger;

impl Logger {
    pub fn init() -> Self {
        LOGGER
            .set(Mutex::default())
            .expect("init_logger mustn't be called more than once");
        Self
    }
}

impl Drop for Logger {
    fn drop(&mut self) {
        let buffer = LOGGER
            .get()
            .unwrap()
            .lock()
            .unwrap();

        for (level, msg) in buffer.iter() {
            match *level {
                "ERROR" => eprintln!("{level}: {msg}"),
                _ => println!("{level}: {msg}")
            }
        }
    }
}

pub fn log_impl(level: &'static str, args: fmt::Arguments) {
    LOGGER
        .get()
        .expect("logger must be initialized when calling log_impl")
        .lock()
        .unwrap()
        .push((level, fmt::format(args)))
}
