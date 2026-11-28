use std::fmt;

#[derive(Debug)]
pub struct AuthError {
    pub value: AuthErrorValue,
}

#[derive(Debug)]
pub enum AuthErrorValue {
    TokenIsNotCorrect,
    NoTokenFound,
    InvalidTokenFormat,
}

impl fmt::Display for AuthErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TokenIsNotCorrect => f.write_str("token is not correct."),
            Self::NoTokenFound => f.write_str("no token found."),
            Self::InvalidTokenFormat => f.write_str("invalid token format."),
        }
    }
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for AuthError {}
