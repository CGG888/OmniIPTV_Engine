//! Error types for core_logic module

use std::io;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum Error {
    #[error("IO error: {0}")]
    Io(#[from] io::Error),

    #[error("Database error: {0}")]
    Database(String),

    #[error("Configuration error: {0}")]
    Config(String),

    #[error("Channel not found: {0}")]
    ChannelNotFound(u32),

    #[error("Source unavailable: {0}")]
    SourceUnavailable(String),

    #[error("EPG matching error: {0}")]
    EpgMatching(String),

    #[error("Timeshift error: {0}")]
    Timeshift(String),
}

pub type Result<T> = std::result::Result<T, Error>;
