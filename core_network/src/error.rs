//! Error types for core_network module

use thiserror::Error;
use std::io;

#[derive(Error, Debug)]
pub enum Error {
    #[error("IO error: {0}")]
    Io(#[from] io::Error),

    #[error("Nix syscall error: {0}")]
    Nix(#[from] nix::errno::Errno),

    #[error("Socket configuration error: {0}")]
    SocketConfig(String),

    #[error("Multicast join error: {0}")]
    MulticastJoin(String),

    #[error("Pipe creation error: {0}")]
    PipeCreation(String),

    #[error("Configuration error: {0}")]
    Config(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl From<Error> for io::Error {
    fn from(err: Error) -> Self {
        match err {
            Error::Io(e) => e,
            Error::Nix(e) => io::Error::new(io::ErrorKind::Other, e),
            Error::SocketConfig(s) => io::Error::new(io::ErrorKind::Other, s),
            Error::MulticastJoin(s) => io::Error::new(io::ErrorKind::Other, s),
            Error::PipeCreation(s) => io::Error::new(io::ErrorKind::Other, s),
            Error::Config(s) => io::Error::new(io::ErrorKind::InvalidData, s),
        }
    }
}
