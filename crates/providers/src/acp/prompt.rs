//! ACP v1 prompt content. Attachment bytes are never part of the saved ACP state.
use super::{Acp, Phase, Turn, request};
use base64::{Engine, engine::general_purpose::STANDARD};
use imagesize::ImageType;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Capabilities {
    pub image: bool,
    pub embedded: bool,
}

pub struct PromptFile {
    pub uid: Uuid,
    pub data: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PromptError {
    NotReady,
    BillingMismatch,
    ImageUnsupported,
    EmbeddedContextUnsupported,
    InvalidAttachment,
    TooLarge,
}

impl std::fmt::Display for PromptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::BillingMismatch => {
                "the provider profile must authenticate with the selected billing method"
            }
            Self::NotReady => "the agent is not ready",
            Self::ImageUnsupported => "the agent does not accept images",
            Self::EmbeddedContextUnsupported => "the agent does not accept embedded files",
            Self::InvalidAttachment => "invalid or unsupported attachment content",
            Self::TooLarge => "the encoded prompt exceeds the agent input limit",
        })
    }
}

impl std::error::Error for PromptError {}

impl Acp {
    /// Build the complete line before claiming a turn. In particular a rejected
    /// image must not send the text alone, even if it is the last attachment.
    pub fn prompt_with_attachments(
        &mut self,
        message: &str,
        files: &[PromptFile],
        max_bytes: usize,
    ) -> Result<String, PromptError> {
        self.prompt_with_note_and_attachments(message, None, files, max_bytes)
    }

    /// Like [`Self::prompt_with_attachments`], with an optional second text block
    /// (for example the role and skills pointer on a new ACP session).
    pub fn prompt_with_note_and_attachments(
        &mut self,
        message: &str,
        note: Option<&str>,
        files: &[PromptFile],
        max_bytes: usize,
    ) -> Result<String, PromptError> {
        if !self.ready() {
            return Err(PromptError::NotReady);
        }
        if self.billing.is_some() && !self.billing_confirmed {
            return Err(PromptError::BillingMismatch);
        }
        let mut budget = max_bytes
            .checked_sub(message.len())
            .ok_or(PromptError::TooLarge)?;
        let mut prompt = vec![json!({"type": "text", "text": message})];
        if let Some(note) = note {
            budget = budget
                .checked_sub(note.len())
                .ok_or(PromptError::TooLarge)?;
            prompt.push(json!({"type": "text", "text": note}));
        }
        for file in files {
            budget = budget
                .checked_sub(file.data.len())
                .ok_or(PromptError::TooLarge)?;
            prompt.push(file.block(&self.attachments)?);
        }
        let params = json!({"sessionId": self.session, "prompt": prompt});
        let line = request(self.last + 1, "session/prompt", params);
        if line.len() > max_bytes {
            return Err(PromptError::TooLarge);
        }
        self.last += 1;
        self.request = self.last;
        self.phase = Phase::Prompt { cancelled: false };
        self.turn = Turn::default();
        self.limit_resets_ms = None;
        Ok(line)
    }
}

impl PromptFile {
    fn block(&self, caps: &Capabilities) -> Result<Value, PromptError> {
        let bytes = self.data.as_slice();
        if let Ok(kind) = imagesize::image_type(bytes) {
            let mime = image_mime(kind, bytes)?;
            if !caps.image {
                return Err(PromptError::ImageUnsupported);
            }
            return Ok(json!({"type":"image", "mimeType":mime, "data":STANDARD.encode(bytes)}));
        }
        let text = std::str::from_utf8(bytes).map_err(|_| PromptError::InvalidAttachment)?;
        if text.is_empty()
            || text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n'))
        {
            return Err(PromptError::InvalidAttachment);
        }
        if !caps.embedded {
            return Err(PromptError::EmbeddedContextUnsupported);
        }
        Ok(json!({"type":"resource", "resource":{
            "uri":format!("urn:uuid:{}",self.uid), "mimeType":"text/plain", "text":text
        }}))
    }
}

// Detect the format without decoding or allocating pixels in the daemon.
// A magic prefix alone does not establish a complete image container.
fn image_mime(kind: ImageType, data: &[u8]) -> Result<&'static str, PromptError> {
    let mime = match kind {
        ImageType::Png
            if data.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
                && data.ends_with(b"\0\0\0\0IEND\xaeB\x60\x82") =>
        {
            "image/png"
        }
        ImageType::Jpeg if data.ends_with(&[0xff, 0xd9]) => "image/jpeg",
        ImageType::Gif
            if (data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a"))
                && data.ends_with(b";") =>
        {
            "image/gif"
        }
        ImageType::Webp
            if data.get(12..15) == Some(b"VP8")
                && data.get(4..8) == Some(&((data.len() - 8) as u32).to_le_bytes()[..]) =>
        {
            "image/webp"
        }
        _ => return Err(PromptError::InvalidAttachment),
    };
    let size = imagesize::blob_size(data).map_err(|_| PromptError::InvalidAttachment)?;
    if size.width == 0 || size.height == 0 {
        return Err(PromptError::InvalidAttachment);
    }
    Ok(mime)
}

#[cfg(test)]
mod tests;
