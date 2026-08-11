//! Error types for qos_engine module

use thiserror::Error;
use std::io;

#[derive(Error, Debug)]
pub enum Error {
    #[error("IO error: {0}")]
    Io(#[from] io::Error),

    #[error("Buffer overflow: {0}")]
    BufferOverflow(String),

    #[error("Invalid RTP packet: {0}")]
    InvalidRtpPacket(String),

    #[error("FEC decode error: {0}")]
    FecDecode(String),

    #[error("Configuration error: {0}")]
    Config(String),
}

pub type Result<T> = std::result::Result<T, Error>;
