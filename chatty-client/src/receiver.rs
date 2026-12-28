use std::{
    io,
    sync::{atomic::Ordering, Arc}
};
use ratatui::{
    text::{Span, Line},
    style::{Style, Color}
};
use tokio::io::AsyncRead;

use chatty_core::message::*;
use chatty_core::utils::datetime_from_timestamp;

use crate::{
    shared::Shared,
    ui::ActivePopup,
    macros::{chat_error, chat_warn}
};

fn handle_incoming_event(timestamp_secs: i64, event: ServerEvent, shared: &Shared) {
    let datetime = datetime_from_timestamp(timestamp_secs).to_string();

    match event {
        ServerEvent::ClientJoined {name, color} =>
            shared.add_message(Line::from(vec![
                datetime.into(),
                Span::from(" "),
                Span::styled(name, Style::default().fg(color.parse().unwrap_or_default())),
                Span::from(" connected"),
            ])),
        ServerEvent::ClientLeft {name, color, reason} =>
            shared.add_message(Line::from(vec![
                datetime.into(),
                Span::from(" "),
                Span::styled(name, Style::default().fg(color.parse().unwrap_or_default())),
                format!(" disconnected | {reason}").into()
            ])),
        ServerEvent::MessageBroadcast {name, color, text} =>
            shared.add_message(Line::from(vec![
                datetime.into(),
                Span::from(" "),
                Span::styled(name, Style::default().fg(color.parse().unwrap_or_default())),
                format!(": {text}").into()
            ])),
        ServerEvent::ClientList(clients) => {
            *shared.clients.lock().unwrap() = clients
                .into_iter()
                .map(|(name, color)| (name, color.parse().unwrap_or_default()))
                .collect();
        }
        ServerEvent::ClientKicked {name, reason} if name == *shared.name.lock().unwrap() => {
            *shared.popup.lock().unwrap() = Some(ActivePopup::Info(format!("You have been kicked (reason: {reason})")));
            shared.connection.store(false, Ordering::Relaxed);
            shared.messages.lock().unwrap().clear();
            shared.clients.lock().unwrap().clear();
        }
        ServerEvent::ClientNameChanged {old, new} => shared.add_message(format!("{datetime} {old} changed their name to {new}").into()),
        ServerEvent::ClientColorAssigned(color) => *shared.color.lock().unwrap() = color.parse().unwrap_or_default(),
        ServerEvent::Error(ServerError::NameAlreadyTaken { old_name }) => {
            shared.add_message("name: new name that you requested is already taken by someone else".into());
            *shared.name.lock().unwrap() = old_name;
        },
        ServerEvent::Warning(ServerWarning::Spam { chances_left }) => {
            if chances_left == 1 {
                chat_warn!(shared, "Please stop spamming! You've got 1 chance left before you get banned.");
            } else {
                chat_warn!(shared, "Please stop spamming! You've got {chances_left} chances left before you get banned.");
            }
        }
        ServerEvent::ClientBanned { name, color, reason } => {
            if name == *shared.name.lock().unwrap() {
                *shared.popup.lock().unwrap() = Some(ActivePopup::Info(format!("You have been banned (reason: {reason})")));
                shared.connection.store(false, Ordering::Relaxed);
                shared.messages.lock().unwrap().clear();
                shared.clients.lock().unwrap().clear();
            } else {
                shared.add_message(Line::from(vec![
                    datetime.into(),
                    Span::from(" "),
                    Span::styled(name, Style::default().fg(color.parse().unwrap_or_default())),
                    format!(" has been banned | {reason}").into()
                ]));
            }
        }
        _ => {}
    }
}

fn handle_receive_error(err: io::Error, shared: &Shared) {
    match err.kind() {
        io::ErrorKind::ConnectionReset | io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe => {
            shared.connection.store(false, Ordering::Relaxed);

            shared.messages.lock().unwrap().clear();
            shared.clients.lock().unwrap().clear();

            let mut popup = shared.popup.lock().unwrap();
            if popup.is_none() {
                *popup = Some(ActivePopup::Info(String::from("Disconnected from the server")));
            }
        }
        io::ErrorKind::InvalidData => {
            chat_error!(shared, "Received invalid data. A new message kind was probably implemented and your client can't deserialize it. You should try updating your client.");
            chat_error!(shared, "{err}");
        }
        _ => {
            shared.connection.store(false, Ordering::Relaxed);

            shared.messages.lock().unwrap().clear();
            shared.clients.lock().unwrap().clear();

            *shared.popup.lock().unwrap() = Some(ActivePopup::Error(err.to_string()));
        }
    }
}

pub fn spawn_receiver<R: AsyncRead + Unpin + Send + 'static>(mut reader: R, shared: Arc<Shared>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while shared.connection.load(Ordering::Relaxed) {
            match receive_message(&mut reader).await {
                Ok((timestamp_secs, Message::ServerEvent(event))) => handle_incoming_event(timestamp_secs, event, &shared),
                Ok(..) => {/* Something fishy is going on */}
                Err(err) => handle_receive_error(err, &shared)
            }
        }
    })
}
