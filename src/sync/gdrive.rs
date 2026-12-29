use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use reqwest::blocking::Client;
use serde::Deserialize;

use crate::sync::auth::AuthStore;

const DRIVE_FILES_URL: &str = "https://www.googleapis.com/drive/v3/files";
const DRIVE_UPLOAD_URL: &str = "https://www.googleapis.com/upload/drive/v3/files";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const ROOT_DRIVE_FOLDER: &str = "copitask";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFile {
    pub id: String,
    pub relative_path: String,
    pub md5_checksum: String,
    pub modified_time: String,
}

pub struct DriveListing {
    pub root_id: String,
    pub files: Vec<RemoteFile>,
}

pub enum UploadTarget<'a> {
    Create(&'a str),
    Update(&'a str),
}

pub trait DriveBackend: Send {
    /// A missing root is different from an existing folder whose last file was deleted.
    fn list_files(&mut self, create_root: bool) -> Result<Option<DriveListing>>;
    fn download_file(&mut self, file_id: &str) -> Result<Vec<u8>>;
    fn reserve_file_id(&mut self) -> Result<String>;
    fn upload_file(
        &mut self,
        relative_path: &str,
        target: UploadTarget<'_>,
        content: &[u8],
    ) -> Result<RemoteFile>;
    fn delete_file(&mut self, file_id: &str) -> Result<()>;
}

#[derive(Debug, Deserialize)]
struct DriveFileListResponse {
    #[serde(default)]
    files: Vec<DriveApiFile>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DriveApiFile {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(rename = "mimeType", default)]
    mime_type: String,
    #[serde(rename = "md5Checksum", default)]
    md5_checksum: Option<String>,
    #[serde(rename = "modifiedTime", default)]
    modified_time: Option<String>,
}

fn parse_json_body<T: serde::de::DeserializeOwned>(resp: reqwest::blocking::Response) -> Result<T> {
    let raw = resp.text().context("failed to read Google Drive response body")?;
    serde_json::from_str(&raw)
        .with_context(|| format!("failed to decode Google Drive JSON: {raw}"))
}

pub struct GoogleDriveClient {
    client: Client,
    auth: AuthStore,
    folder_cache: HashMap<String, String>,
}

impl GoogleDriveClient {
    pub fn new(client: Client, auth: AuthStore) -> Self {
        Self {
            client,
            auth,
            folder_cache: HashMap::new(),
        }
    }

    fn access_token(&self) -> Result<String> {
        self.auth
            .ensure_access_token(&self.client)?
            .context("not signed in to Google Drive")
    }

    fn find_root_folder(&mut self, create_if_missing: bool) -> Result<Option<String>> {
        if let Some(id) = self.folder_cache.get("") {
            return Ok(Some(id.clone()));
        }
        let token = self.access_token()?;
        let query = format!(
            "name = '{}' and mimeType = '{FOLDER_MIME}' and 'root' in parents and trashed = false",
            escape_query(ROOT_DRIVE_FOLDER)
        );
        let found = self.query_single_id(&token, &query, ROOT_DRIVE_FOLDER)?;
        if let Some(id) = found {
            self.folder_cache.insert(String::new(), id.clone());
            return Ok(Some(id));
        }
        if !create_if_missing {
            return Ok(None);
        }
        let created_id = self.create_folder(&token, ROOT_DRIVE_FOLDER, None)?;
        self.folder_cache.insert(String::new(), created_id.clone());
        Ok(Some(created_id))
    }

    fn ensure_folder_path(&mut self, dir_rel: &str) -> Result<String> {
        let root_id = self
            .find_root_folder(true)?
            .context("failed to create Google Drive root folder")?;
        if dir_rel.is_empty() {
            return Ok(root_id);
        }
        if let Some(cached) = self.folder_cache.get(dir_rel) {
            return Ok(cached.clone());
        }

        let token = self.access_token()?;
        let mut current_id = root_id;
        let mut accum = String::new();

        for segment in dir_rel.split('/').filter(|s| !s.is_empty()) {
            if !accum.is_empty() {
                accum.push('/');
            }
            accum.push_str(segment);

            if let Some(cached) = self.folder_cache.get(&accum) {
                current_id = cached.clone();
                continue;
            }

            let query = format!(
                "name = '{}' and mimeType = '{FOLDER_MIME}' and '{}' in parents and trashed = false",
                escape_query(segment),
                escape_query(&current_id),
            );
            let next_id = match self.query_single_id(&token, &query, &accum)? {
                Some(id) => id,
                None => self.create_folder(&token, segment, Some(&current_id))?,
            };
            self.folder_cache.insert(accum.clone(), next_id.clone());
            current_id = next_id;
        }

        Ok(current_id)
    }

    fn query_single_id(&self, token: &str, query: &str, path: &str) -> Result<Option<String>> {
        let resp = self
            .client
            .get(DRIVE_FILES_URL)
            .bearer_auth(token)
            .query(&[
                ("q", query),
                ("fields", "nextPageToken,files(id)"),
                ("pageSize", "1000"),
            ])
            .send()
            .context("Google Drive name query failed")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            bail!("Google Drive API error ({status}): {body}");
        }
        let parsed: DriveFileListResponse = parse_json_body(resp)?;
        if parsed.next_page_token.is_some() {
            bail!("Sync paused: incomplete Drive lookup for {path:?}.");
        }
        if parsed.files.len() > 1 {
            bail!(
                "Sync paused: {} Drive items match {path:?}.",
                parsed.files.len()
            );
        }
        Ok(parsed.files.into_iter().next().map(|f| f.id))
    }

    fn create_folder(&self, token: &str, name: &str, parent_id: Option<&str>) -> Result<String> {
        let metadata = match parent_id {
            Some(pid) => serde_json::json!({
                "name": name,
                "mimeType": FOLDER_MIME,
                "parents": [pid],
            }),
            None => serde_json::json!({
                "name": name,
                "mimeType": FOLDER_MIME,
            }),
        };
        let resp = self
            .client
            .post(DRIVE_FILES_URL)
            .bearer_auth(token)
            .query(&[("fields", "id")])
            .json(&metadata)
            .send()
            .context("Google Drive create folder failed")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            bail!("Google Drive create folder error ({status}): {body}");
        }
        let created: DriveApiFile = parse_json_body(resp)?;
        Ok(created.id)
    }

    fn list_children_recursive(
        &mut self,
        token: &str,
        folder_id: &str,
        prefix: &str,
        out: &mut Vec<RemoteFile>,
    ) -> Result<()> {
        let mut page_token: Option<String> = None;
        loop {
            let query = format!("'{}' in parents and trashed = false", escape_query(folder_id));
            let mut req = self.client.get(DRIVE_FILES_URL).bearer_auth(token).query(&[
                ("q", query.as_str()),
                (
                    "fields",
                    "nextPageToken, files(id, name, mimeType, md5Checksum, modifiedTime)",
                ),
                ("pageSize", "1000"),
            ]);
            if let Some(pt) = page_token.as_deref() {
                req = req.query(&[("pageToken", pt)]);
            }

            let resp = req.send().context("Google Drive list files failed")?;
            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().unwrap_or_default();
                bail!("Google Drive list error ({status}): {body}");
            }

            let parsed: DriveFileListResponse = parse_json_body(resp)?;
            for item in parsed.files {
                // Each Drive name must map to exactly one local path component.
                if matches!(item.name.as_str(), "" | "." | "..") || item.name.contains(['/', '\\'])
                {
                    bail!("Sync paused: Drive item name cannot be used as a local file name.");
                }
                let rel = if prefix.is_empty() {
                    item.name.clone()
                } else {
                    format!("{prefix}/{}", item.name)
                };
                if item.mime_type == FOLDER_MIME {
                    self.folder_cache.insert(rel.clone(), item.id.clone());
                    self.list_children_recursive(token, &item.id, &rel, out)?;
                } else if rel.ends_with(".md")
                    && (rel.starts_with("events/") || rel.starts_with("projects/"))
                {
                    out.push(RemoteFile {
                        id: item.id,
                        relative_path: rel,
                        md5_checksum: item.md5_checksum.unwrap_or_default(),
                        modified_time: item.modified_time.unwrap_or_default(),
                    });
                }
            }

            match parsed.next_page_token {
                Some(next) if !next.is_empty() => page_token = Some(next),
                _ => break,
            }
        }
        Ok(())
    }
}

impl DriveBackend for GoogleDriveClient {
    fn list_files(&mut self, create_root: bool) -> Result<Option<DriveListing>> {
        self.folder_cache.clear();
        let Some(root_id) = self.find_root_folder(create_root)? else {
            return Ok(None);
        };
        let token = self.access_token()?;
        let mut files = Vec::new();
        self.list_children_recursive(&token, &root_id, "", &mut files)?;
        Ok(Some(DriveListing { root_id, files }))
    }

    fn download_file(&mut self, file_id: &str) -> Result<Vec<u8>> {
        let token = self.access_token()?;
        let url = format!("{DRIVE_FILES_URL}/{file_id}");
        let resp = self
            .client
            .get(&url)
            .bearer_auth(token)
            .query(&[("alt", "media")])
            .send()
            .context("Google Drive download failed")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            bail!("Google Drive download error ({status}): {body}");
        }
        Ok(resp.bytes()?.to_vec())
    }

    fn reserve_file_id(&mut self) -> Result<String> {
        #[derive(Deserialize)]
        struct Generated {
            ids: Vec<String>,
        }
        let generated = self
            .client
            .get(format!("{DRIVE_FILES_URL}/generateIds"))
            .bearer_auth(self.access_token()?)
            .query(&[("count", "1")])
            .send()
            .and_then(|r| r.error_for_status())
            .context("Google Drive could not reserve an upload ID")?
            .json::<Generated>()?;
        generated
            .ids
            .into_iter()
            .next()
            .filter(|id| !id.is_empty())
            .context("Drive returned no upload ID")
    }

    fn upload_file(
        &mut self,
        relative_path: &str,
        target: UploadTarget<'_>,
        content: &[u8],
    ) -> Result<RemoteFile> {
        let token = self.access_token()?;
        let new_id = match target {
            UploadTarget::Create(id) => id,
            UploadTarget::Update(id) => {
                let url = format!("{DRIVE_UPLOAD_URL}/{id}");
                let resp = self
                    .client
                    .patch(&url)
                    .bearer_auth(token)
                    .query(&[
                        ("uploadType", "media"),
                        ("fields", "id, name, md5Checksum, modifiedTime"),
                    ])
                    .header(
                        reqwest::header::CONTENT_TYPE,
                        "text/markdown; charset=utf-8",
                    )
                    .body(content.to_vec())
                    .send()
                    .context("Google Drive file update failed")?;
                if !resp.status().is_success() {
                    let status = resp.status();
                    let body = resp.text().unwrap_or_default();
                    bail!("Google Drive update error ({status}): {body}");
                }
                let updated: DriveApiFile = parse_json_body(resp)?;
                return Ok(RemoteFile {
                    id: updated.id,
                    relative_path: relative_path.to_string(),
                    md5_checksum: updated.md5_checksum.unwrap_or_default(),
                    modified_time: updated.modified_time.unwrap_or_default(),
                });
            }
        };

        let (dir_rel, filename) = match relative_path.rsplit_once('/') {
            Some((d, f)) => (d, f),
            None => ("", relative_path),
        };
        let parent_id = self.ensure_folder_path(dir_rel)?;

        // Another device may have uploaded this path since the directory scan.
        let query = format!(
            "name = '{}' and '{}' in parents and trashed = false",
            escape_query(filename),
            escape_query(&parent_id),
        );
        if self
            .query_single_id(&token, &query, relative_path)?
            .is_some()
        {
            bail!(
                "Sync paused: {relative_path:?} appeared on Drive during sync. Retry to reconcile it."
            );
        }
        let metadata_json = serde_json::json!({
            "id": new_id,
            "name": filename,
            "parents": [parent_id],
        })
        .to_string();

        let boundary = "copitask_gdrive_boundary_7f9a3d21";
        let mut body: Vec<u8> = Vec::new();
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata_json}\r\n--{boundary}\r\nContent-Type: text/markdown; charset=UTF-8\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(content);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let resp = self
            .client
            .post(DRIVE_UPLOAD_URL)
            .bearer_auth(token)
            .query(&[
                ("uploadType", "multipart"),
                ("fields", "id, name, md5Checksum, modifiedTime"),
            ])
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/related; boundary={boundary}"),
            )
            .body(body)
            .send()
            .context("Google Drive file upload failed")?;
        if resp.status() == reqwest::StatusCode::CONFLICT {
            bail!(
                "Sync paused: Drive already used the reserved ID for {relative_path:?}. Retry to reconcile it."
            );
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            bail!("Google Drive upload error ({status}): {body}");
        }
        let created: DriveApiFile = parse_json_body(resp)?;
        if created.id != new_id {
            bail!("Sync paused: unexpected Drive file ID after creating {relative_path:?}.");
        }
        Ok(RemoteFile {
            id: created.id,
            relative_path: relative_path.to_string(),
            md5_checksum: created.md5_checksum.unwrap_or_default(),
            modified_time: created.modified_time.unwrap_or_default(),
        })
    }

    fn delete_file(&mut self, file_id: &str) -> Result<()> {
        let token = self.access_token()?;
        let url = format!("{DRIVE_FILES_URL}/{file_id}");
        let resp = self
            .client
            .patch(&url)
            .bearer_auth(token)
            .json(&serde_json::json!({ "trashed": true }))
            .send()
            .context("Google Drive trash file failed")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            bail!("Google Drive delete error ({status}): {body}");
        }
        Ok(())
    }
}

fn escape_query(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_drive_api_responses_with_minimal_or_null_fields() {
        let folder_only_id: DriveApiFile = serde_json::from_str(r#"{"id":"folder_123"}"#).unwrap();
        assert_eq!(folder_only_id.id, "folder_123");
        assert_eq!(folder_only_id.name, "");

        let list_with_nulls: DriveFileListResponse = serde_json::from_str(
            r#"{"files":[{"id":"f1","name":"a.md","mimeType":"text/markdown","md5Checksum":null,"modifiedTime":null}]}"#,
        )
        .unwrap();
        assert_eq!(list_with_nulls.files.len(), 1);
        assert_eq!(list_with_nulls.files[0].md5_checksum, None);
    }
}
