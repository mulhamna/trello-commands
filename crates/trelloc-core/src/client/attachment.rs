use std::path::Path;

use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::Deserialize;
use serde_json::json;
use tokio::io::AsyncWriteExt;

use super::{Body, Query, TrelloClient};
use crate::{
    error::{Result, TrelloError},
    model::Attachment,
};

const ATTACHMENT_FIELDS: &str = "id,name,url,bytes,mimeType,date,isUpload";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DownloadMetadata {
    is_upload: bool,
    file_name: Option<String>,
    bytes: Option<u64>,
}

impl TrelloClient {
    pub async fn attachments(&self, card_id: &str) -> Result<Vec<Attachment>> {
        self.get(
            &format!("/cards/{card_id}/attachments"),
            &Query::new().push("fields", ATTACHMENT_FIELDS),
        )
        .await
    }

    /// Save an original Trello upload without overwriting an existing file.
    /// Partial files stay temporary and are removed on errors or cancellation.
    /// Returns the number of bytes saved.
    pub async fn download_attachment(
        &self,
        card_id: &str,
        attachment_id: &str,
        output: &Path,
    ) -> Result<u64> {
        // Keep user-supplied identifiers inside their route segments.
        if [card_id, attachment_id]
            .iter()
            .any(|id| id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()))
        {
            return Err(TrelloError::Invalid("invalid card or attachment id".into()));
        }
        match tokio::fs::symlink_metadata(output).await {
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("{} already exists", output.display()),
                )
                .into());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let temporary = tempfile::NamedTempFile::new_in(parent)?;

        let path = format!("/cards/{card_id}/attachments/{attachment_id}");
        let metadata: DownloadMetadata = self.get(&path, &Query::new()).await?;
        if !metadata.is_upload {
            return Err(TrelloError::Invalid(
                "this attachment is an external link, not a Trello upload".into(),
            ));
        }
        let name = metadata.file_name.as_deref().unwrap_or_default();
        if matches!(name, "" | "." | "..") {
            return Err(TrelloError::Invalid(
                "attachment metadata has no valid fileName".into(),
            ));
        }
        let name = utf8_percent_encode(name, NON_ALPHANUMERIC);
        let mut response = self
            .send_response(
                reqwest::Method::GET,
                &format!("{path}/download/{name}"),
                &Query::new(),
                None,
            )
            .await?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(TrelloError::Api {
                status: response.status().as_u16(),
                code: None,
                message: "expected a complete attachment response".into(),
            });
        }

        let (file, temporary) = temporary.into_parts();
        let mut file = tokio::fs::File::from_std(file);
        let mut bytes = 0;
        while let Some(chunk) = response.chunk().await? {
            file.write_all(&chunk).await?;
            bytes += chunk.len() as u64;
        }
        if let Some(expected) = metadata.bytes.filter(|&expected| expected != bytes) {
            return Err(TrelloError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("attachment size mismatch: expected {expected} bytes, received {bytes}"),
            )));
        }
        file.flush().await?;
        drop(file);
        temporary.persist_noclobber(output).map_err(|e| e.error)?;
        Ok(bytes)
    }

    /// Multipart upload of a local file (field `file`).
    pub async fn upload_attachment(
        &self,
        card_id: &str,
        path: &Path,
        name: Option<&str>,
        set_cover: bool,
    ) -> Result<Attachment> {
        if !path.is_file() {
            return Err(TrelloError::Invalid(format!(
                "{} is not a file",
                path.display()
            )));
        }
        let bytes = tokio::fs::read(path).await?;
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "upload".into());
        let mime = mime_guess::from_path(path)
            .first_or_octet_stream()
            .to_string();
        let mut fields = vec![
            ("name".to_string(), name.unwrap_or(&file_name).to_string()),
            ("mimeType".to_string(), mime.clone()),
        ];
        if set_cover {
            fields.push(("setCover".into(), "true".into()));
        }
        self.call(
            reqwest::Method::POST,
            &format!("/cards/{card_id}/attachments"),
            &Query::new(),
            Some(Body::File {
                name: file_name,
                bytes,
                mime,
                fields,
            }),
        )
        .await
    }

    pub async fn attach_url(
        &self,
        card_id: &str,
        url: &str,
        name: Option<&str>,
        set_cover: bool,
    ) -> Result<Attachment> {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(TrelloError::Invalid(
                "attachment URLs must start with http:// or https://".into(),
            ));
        }
        let mut body = json!({ "url": url, "setCover": set_cover });
        if let Some(n) = name {
            body["name"] = json!(n);
        }
        self.post(&format!("/cards/{card_id}/attachments"), body)
            .await
    }

    pub async fn delete_attachment(&self, card_id: &str, attachment_id: &str) -> Result<()> {
        self.delete(&format!("/cards/{card_id}/attachments/{attachment_id}"))
            .await
            .map(drop)
    }
}
