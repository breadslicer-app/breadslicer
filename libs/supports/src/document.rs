/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! A set as a project saves it (the `SUPP` document): its supports, braces
//! and raft as numbers, never as a mesh. Version 4; versions 1 to 3 are the
//! engine before this one, which a project opens by generating again.

use serde::{Deserialize, Serialize};

use crate::model::{SetError, SupportSet};

/// The document version this engine writes.
pub const VERSION: u32 = 4;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Document {
    version: u32,
    set: SupportSet,
}

/// Why a document does not open.
#[derive(Debug)]
pub enum DocumentError {
    /// Another version: an older engine's, to generate again.
    Version(u32),
    Unreadable(serde_json::Error),
    Wrong(SetError),
}

impl std::fmt::Display for DocumentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Version(v) => write!(f, "supports saved as version {v}, not {VERSION}"),
            Self::Unreadable(e) => write!(f, "the supports cannot be read: {e}"),
            Self::Wrong(e) => write!(f, "the supports saved are not whole: {e}"),
        }
    }
}

impl std::error::Error for DocumentError {}

impl SupportSet {
    /// The set as saved.
    pub fn to_document(&self) -> Vec<u8> {
        serde_json::to_vec(&Document {
            version: VERSION,
            set: self.clone(),
        })
        .expect("a set always serialises")
    }

    /// A set from what [`Self::to_document`] wrote, checked.
    pub fn from_document(bytes: &[u8]) -> Result<Self, DocumentError> {
        #[derive(Deserialize)]
        struct Head {
            version: u32,
        }
        let head: Head = serde_json::from_slice(bytes).map_err(DocumentError::Unreadable)?;
        if head.version != VERSION {
            return Err(DocumentError::Version(head.version));
        }
        let doc: Document = serde_json::from_slice(bytes).map_err(DocumentError::Unreadable)?;
        doc.set.check().map_err(DocumentError::Wrong)?;
        Ok(doc.set)
    }
}
