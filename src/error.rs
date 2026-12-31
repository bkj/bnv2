use serde::Serialize;
use thiserror::Error;

/// A candidate item shown when a user reference is ambiguous.
#[derive(Debug, Clone, Serialize)]
pub struct Candidate {
    pub id: String,
    pub item_type: String,
    pub title: String,
    pub status: String,
    pub path: Vec<String>,
    pub mention: String,
}

/// Every user-facing error produced by `bn`.
#[derive(Debug, Error)]
pub enum BnError {
    #[error("{0}")]
    NotFound(String),

    #[error("{message}")]
    Ambiguous {
        message: String,
        candidates: Vec<Candidate>,
    },

    #[error("{0}")]
    Invalid(String),

    #[error("{0}")]
    Conflict(String),

    #[error("{0}")]
    Git(String),

    #[error("{0}")]
    Io(String),

    #[error("{0}")]
    Kb(String),
}

impl BnError {
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::NotFound(msg.into())
    }

    pub fn invalid(msg: impl Into<String>) -> Self {
        Self::Invalid(msg.into())
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::Conflict(msg.into())
    }

    pub fn git(msg: impl Into<String>) -> Self {
        Self::Git(msg.into())
    }

    pub fn io(msg: impl Into<String>) -> Self {
        Self::Io(msg.into())
    }

    pub fn kb(msg: impl Into<String>) -> Self {
        Self::Kb(msg.into())
    }

    pub fn ambiguous(message: impl Into<String>, candidates: Vec<Candidate>) -> Self {
        Self::Ambiguous {
            message: message.into(),
            candidates,
        }
    }

    pub fn candidates(&self) -> &[Candidate] {
        match self {
            Self::Ambiguous { candidates, .. } => candidates,
            _ => &[],
        }
    }
}

impl From<std::io::Error> for BnError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

pub type Result<T> = std::result::Result<T, BnError>;
