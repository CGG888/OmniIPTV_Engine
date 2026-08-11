//! Web API configuration
//!
//! Manages server settings, CORS, rate limiting, and security headers.

use serde::{Deserialize, Serialize};

/// Web API server configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiConfig {
    /// Server binding address
    pub bind_address: String,
    /// Server port
    pub port: u16,
    /// Enable CORS
    pub cors_enabled: bool,
    /// Allowed origins (comma-separated)
    pub allowed_origins: Vec<String>,
    /// Rate limit: requests per minute per IP
    pub rate_limit_rpm: u32,
    /// Enable request logging
    pub log_requests: bool,
    /// API key for admin endpoints (optional)
    pub api_key: Option<String>,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            bind_address: "0.0.0.0".to_string(),
            port: 8080,
            cors_enabled: true,
            allowed_origins: vec!["*".to_string()],
            rate_limit_rpm: 100,
            log_requests: true,
            api_key: None,
        }
    }
}

/// Security headers applied to all responses
pub fn security_headers() -> [( &'static str, &'static str); 4] {
    [
        ("X-Content-Type-Options", "nosniff"),
        ("X-Frame-Options", "DENY"),
        ("X-XSS-Protection", "1; mode=block"),
        ("Referrer-Policy", "strict-origin-when-cross-origin"),
    ]
}
