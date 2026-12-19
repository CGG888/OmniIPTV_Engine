//! Error types for web_api module

use axum::{http::StatusCode, response::IntoResponse, response::Response, Json};
use serde_json::json;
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

    #[error("Not found: {0}")]
    NotFound(String),

    #[error("Bad request: {0}")]
    BadRequest(String),

    #[error("Internal error: {0}")]
    Internal(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, message) = match &self {
            Error::Io(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            Error::Database(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.clone()),
            Error::Config(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.clone()),
            Error::NotFound(e) => (StatusCode::NOT_FOUND, e.clone()),
            Error::BadRequest(e) => (StatusCode::BAD_REQUEST, e.clone()),
            Error::Internal(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.clone()),
        };

        let body = Json(json!({
            "error": message,
        }));

        (status, body).into_response()
    }
}
