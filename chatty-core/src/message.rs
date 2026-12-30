use std::io;
use serde::{Serialize, Deserialize};
use tokio::io::{AsyncReadExt, AsyncRead, AsyncWriteExt, AsyncWrite};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum ClientRequest {
    Join(String),
    SendMessage(String),
    ChangeName(String),
    ChangeColor(String),
    GetClientList
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum ServerError {
    NameAlreadyTaken,
    InvalidName(String),
    InvalidColor(String)
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum ServerWarning {
    Spam { chances_left: u8 }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum ServerResponse {
    Error(ServerError),
    Warning(ServerWarning),
    JoinAccepted { color: String },
    ClientList(Vec<(String, String)>),
    NameChanged(String),
    ColorChanged(String),
    Kicked(String),
    Banned(String)
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum ServerEvent {
    MessageBroadcast {
        name: String,
        color: String,
        text: String
    },
    ClientJoined {
        name: String,
        color: String
    },
    ClientLeft {
        name: String,
        color: String,
        reason: String
    },
    ClientNameChanged {
        old: String,
        new: String
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum Message {
    ClientRequest(ClientRequest),
    ServerResponse(ServerResponse),
    ServerEvent(ServerEvent)
}

pub async fn receive_message<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<(i64, Message)> {
    let timestamp = reader.read_i64_le().await?;
    let message_len = reader.read_u32_le().await? as usize;
    
    if message_len > 1024 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("message is too long: {message_len}B")));
    }

    let mut message_bytes = vec![0u8; message_len];
    reader.read_exact(&mut message_bytes).await?;

    let message = postcard::from_bytes(&message_bytes)
        .map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to deserialize message: {err}")
            )
        })?;

    Ok((timestamp, message))
}

pub async fn send_message<W: AsyncWrite + Unpin>(writer: &mut W, message: &Message, timestamp_secs: Option<i64>) -> io::Result<()> {
    let timestamp_to_send = timestamp_secs.unwrap_or_else(|| chrono::Local::now().timestamp());

    let encoded = postcard::to_allocvec(message)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let encoded_len = encoded.len() as u32;

    writer.write_i64_le(timestamp_to_send).await?;
    writer.write_u32_le(encoded_len).await?;
    writer.write_all(&encoded).await?;

    Ok(())
}
