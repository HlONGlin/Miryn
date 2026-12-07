use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use miryn_proto::{read_frame, write_frame, FileTransferMessage};
use quinn::{RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{fs, io::AsyncWriteExt, time::timeout};
use uuid::Uuid;

#[path = "file_stream.rs"]
mod streaming;
pub use streaming::{download_remote_file, list_remote_files, send_file_from_path};
pub(crate) use streaming::{serve_download, serve_list};

pub const MAX_FILE_BYTES: usize = 64 * 1024 * 1024;
const CHUNK_BYTES: usize = 64 * 1024;
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileReceipt {
    pub ok: bool,
    pub remote_path: String,
    pub sha256: String,
    pub bytes: u64,
}

pub async fn send_file(
    mut send: SendStream,
    mut recv: RecvStream,
    file_name: &str,
    data: &[u8],
    mut progress: impl FnMut(u64, u64),
) -> Result<FileReceipt> {
    validate_name(file_name)?;
    ensure!(data.len() <= MAX_FILE_BYTES, "文件超过 64 MiB 上限");
    let id = Uuid::new_v4().to_string();
    let sha256 = hex::encode(Sha256::digest(data));
    let length = data.len() as u64;
    timeout(TRANSFER_TIMEOUT, async {
        write_frame(&mut send, &FileTransferMessage::Offer {
            transfer_id: id.clone(), file_name: file_name.into(), total_bytes: length, sha256: sha256.clone(),
        }).await?;
        let mut offset = 0u64;
        for chunk in data.chunks(CHUNK_BYTES) {
            write_frame(&mut send, &FileTransferMessage::Chunk { transfer_id: id.clone(), offset, data: chunk.to_vec() }).await?;
            offset += chunk.len() as u64;
            progress(offset, length);
        }
        write_frame(&mut send, &FileTransferMessage::Complete { transfer_id: id.clone() }).await?;
        send.finish()?;
        let receipt: Result<FileReceipt, String> = read_frame(&mut recv).await?;
        let receipt = receipt.map_err(anyhow::Error::msg)?;
        let confirmation: FileTransferMessage = read_frame(&mut recv).await?;
        ensure!(matches!(confirmation, FileTransferMessage::Complete { transfer_id } if transfer_id == id), "invalid file confirmation");
        ensure!(receipt.ok && receipt.sha256 == sha256 && receipt.bytes == length, "远端文件校验不一致");
        Ok(receipt)
    }).await.context("文件快传超时")?
}

pub(crate) async fn receive_file(
    mut send: SendStream,
    mut recv: RecvStream,
    dir: &Path,
) -> Result<()> {
    let first = timeout(TRANSFER_TIMEOUT, read_frame(&mut recv)).await??;
    if let FileTransferMessage::ResumeFrom {
        transfer_id,
        offset: 0,
    } = first
    {
        let (id, receipt) =
            streaming::receive_upload(&mut send, &mut recv, dir, transfer_id).await?;
        return streaming::confirm(&mut send, id, &receipt).await;
    }
    let received = timeout(TRANSFER_TIMEOUT, receive(&mut recv, dir, first)).await;
    match received {
        Ok(Ok((id, receipt))) => {
            write_frame(&mut send, &Ok::<_, String>(receipt)).await?;
            write_frame(
                &mut send,
                &FileTransferMessage::Complete { transfer_id: id },
            )
            .await?;
        }
        failure => {
            let message = match failure {
                Ok(Err(error)) => error.to_string(),
                _ => "file transfer timed out".into(),
            };
            write_frame(&mut send, &Err::<FileReceipt, _>(message)).await?;
        }
    }
    send.finish()?;
    Ok(())
}

async fn receive(
    recv: &mut RecvStream,
    dir: &Path,
    first: FileTransferMessage,
) -> Result<(String, FileReceipt)> {
    let FileTransferMessage::Offer {
        transfer_id,
        file_name,
        total_bytes,
        sha256,
    } = first
    else {
        bail!("file transfer must begin with an offer");
    };
    validate_name(&file_name)?;
    ensure!(
        total_bytes <= MAX_FILE_BYTES as u64,
        "file exceeds transfer limit"
    );
    ensure!(
        sha256.len() == 64 && sha256.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid file checksum"
    );
    fs::create_dir_all(dir).await?;
    let temporary = PartialFile(dir.join(format!(".miryn-{}.part", Uuid::new_v4())));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary.0)
        .await?;
    let mut hasher = Sha256::new();
    let mut written = 0u64;
    loop {
        match read_frame(recv).await? {
            FileTransferMessage::Chunk {
                transfer_id: id,
                offset,
                data,
            } => {
                ensure!(
                    id == transfer_id
                        && offset == written
                        && !data.is_empty()
                        && data.len() <= CHUNK_BYTES,
                    "invalid file chunk"
                );
                ensure!(
                    written.saturating_add(data.len() as u64) <= total_bytes,
                    "file exceeds offered size"
                );
                file.write_all(&data).await?;
                hasher.update(&data);
                written += data.len() as u64;
            }
            FileTransferMessage::Complete { transfer_id: id } if id == transfer_id => break,
            _ => bail!("unexpected file transfer message"),
        }
    }
    let checksum = hex::encode(hasher.finalize());
    ensure!(
        written == total_bytes && checksum.eq_ignore_ascii_case(&sha256),
        "file size or SHA-256 mismatch"
    );
    file.sync_all().await?;
    drop(file);
    let mut destination = dir.join(&file_name);
    match fs::hard_link(&temporary.0, &destination).await {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            destination = dir.join(format!("{}-{file_name}", Uuid::new_v4().simple()));
            fs::hard_link(&temporary.0, &destination).await?;
        }
        result => result?,
    }
    Ok((
        transfer_id,
        FileReceipt {
            ok: true,
            remote_path: destination.to_string_lossy().into_owned(),
            sha256: checksum,
            bytes: written,
        },
    ))
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 200
            && !name.starts_with('.')
            && !name.ends_with(['.', ' '])
            && !name.chars().any(|c| c.is_control()
                || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')),
        "invalid file name"
    );
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    ensure!(
        !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            && !["COM", "LPT"]
                .into_iter()
                .any(
                    |prefix| stem.strip_prefix(prefix).is_some_and(|tail| matches!(
                        tail,
                        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    ))
                ),
        "reserved file name"
    );
    Ok(())
}

struct PartialFile(PathBuf);

impl Drop for PartialFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
