use std::{
    collections::HashMap,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, SystemTime},
};

use anyhow::{bail, ensure, Context, Result};
use miryn_proto::{read_frame, write_frame, FileTransferMessage};
use quinn::{RecvStream, SendStream};
use sha2::{Digest, Sha256};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    time::timeout,
};
use uuid::Uuid;

use crate::protocol::{FileDownloadRequest, FileListRequest, FileListResponse, RemoteFileEntry};

use super::{validate_name, FileReceipt, CHUNK_BYTES, TRANSFER_TIMEOUT};

type Message = FileTransferMessage;

const PART_SUFFIX: &str = ".miryn.part";
const PART_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const DEFAULT_PART_QUOTA: u64 = 2 * 1024 * 1024 * 1024;

fn is_partial_name(name: &str) -> bool {
    name.get(name.len().saturating_sub(PART_SUFFIX.len())..)
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(PART_SUFFIX))
}

fn part_quota() -> u64 {
    std::env::var("MIRYN_PARTIAL_QUOTA_BYTES")
        .ok()
        .and_then(|quota| quota.parse().ok())
        .filter(|quota| *quota > 0)
        .unwrap_or(DEFAULT_PART_QUOTA)
}

pub async fn send_file_from_path(
    mut send: SendStream,
    recv: RecvStream,
    path: &Path,
    progress: impl FnMut(u64, u64),
) -> Result<FileReceipt> {
    let (offer, file) = open_source(path).await?;
    // An initial ResumeFrom opts into the streaming handshake. Legacy uploads start with Offer.
    write_frame(
        &mut send,
        &Message::ResumeFrom {
            transfer_id: offer.id.clone(),
            offset: 0,
        },
    )
    .await?;
    write_frame(&mut send, &offer.message()).await?;
    send_contents(send, recv, offer, file, progress).await
}

pub(super) async fn receive_upload(
    send: &mut SendStream,
    recv: &mut RecvStream,
    dir: &Path,
    id: String,
) -> Result<(String, FileReceipt)> {
    let result = async {
        let offer = Offer::parse(timeout(TRANSFER_TIMEOUT, read_frame(recv)).await??)?;
        ensure!(offer.id == id, "invalid streaming upload ID");
        let target = Destination::prepare(dir, &offer.name, &offer, Some(part_quota())).await?;
        receive_contents(send, recv, offer, target, true, |_, _| {}).await
    }
    .await;
    match result {
        Ok(receipt) => Ok(receipt),
        Err(error) => {
            write_frame(send, &Err::<Message, _>(error.to_string())).await?;
            send.finish()?;
            Err(error)
        }
    }
}

pub async fn list_remote_files(
    mut send: SendStream,
    mut recv: RecvStream,
    dir: Option<&str>,
) -> Result<FileListResponse> {
    write_frame(
        &mut send,
        &FileListRequest {
            dir: dir.map(str::to_owned),
        },
    )
    .await?;
    send.finish()?;
    let response: Result<FileListResponse, String> =
        timeout(TRANSFER_TIMEOUT, read_frame(&mut recv)).await??;
    response.map_err(anyhow::Error::msg)
}

pub(crate) async fn serve_list(
    mut send: SendStream,
    mut recv: RecvStream,
    root: &Path,
) -> Result<()> {
    let request: FileListRequest = timeout(TRANSFER_TIMEOUT, read_frame(&mut recv)).await??;
    let response = list(root, request.dir.as_deref().unwrap_or(""))
        .await
        .map_err(|err| err.to_string());
    write_frame(&mut send, &response).await?;
    send.finish()?;
    Ok(())
}

async fn list(root: &Path, relative: &str) -> Result<FileListResponse> {
    fs::create_dir_all(root).await?;
    let dir = safe_path(root, relative).await?;
    let mut reader = fs::read_dir(dir).await?;
    let mut entries = Vec::new();
    while let Some(entry) = reader.next_entry().await? {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if is_partial_name(&name) || validate_name(&name).is_err() {
            continue;
        }
        let meta = fs::symlink_metadata(entry.path()).await?;
        if is_link(&meta) || !(meta.is_dir() || meta.is_file()) {
            continue;
        }
        let path = if relative.is_empty() {
            name.clone()
        } else {
            format!("{relative}/{name}")
        };
        entries.push(RemoteFileEntry {
            name,
            path,
            is_dir: meta.is_dir(),
            size: if meta.is_file() { meta.len() } else { 0 },
        });
    }
    entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Ok(FileListResponse {
        dir: relative.into(),
        entries,
    })
}

pub async fn download_remote_file(
    mut send: SendStream,
    mut recv: RecvStream,
    remote_path: &str,
    local_path: &Path,
    progress: impl FnMut(u64, u64),
) -> Result<FileReceipt> {
    let name = file_name(local_path)?;
    let dir = local_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    write_frame(
        &mut send,
        &FileDownloadRequest {
            path: remote_path.into(),
        },
    )
    .await?;
    let response: Result<Message, String> =
        timeout(TRANSFER_TIMEOUT, read_frame(&mut recv)).await??;
    let offer = Offer::parse(response.map_err(anyhow::Error::msg)?)?;
    let target = Destination::prepare(dir, name, &offer, None).await?;
    let (id, receipt) =
        receive_contents(&mut send, &mut recv, offer, target, false, progress).await?;
    confirm(&mut send, id, &receipt).await?;
    Ok(receipt)
}

pub(crate) async fn serve_download(
    mut send: SendStream,
    mut recv: RecvStream,
    root: &Path,
) -> Result<()> {
    let request: FileDownloadRequest = timeout(TRANSFER_TIMEOUT, read_frame(&mut recv)).await??;
    let source = async {
        let path = safe_path(root, &request.path).await?;
        open_source(&path).await
    }
    .await;
    match source {
        Ok((offer, file)) => {
            write_frame(&mut send, &Ok::<_, String>(offer.message())).await?;
            send_contents(send, recv, offer, file, |_, _| {}).await?;
        }
        Err(error) => {
            write_frame(&mut send, &Err::<Message, _>(error.to_string())).await?;
            send.finish()?;
        }
    }
    Ok(())
}

async fn safe_path(root: &Path, relative: &str) -> Result<PathBuf> {
    let root = fs::canonicalize(root).await?;
    let mut path = root.clone();
    if !relative.is_empty() {
        for part in relative.split('/') {
            validate_name(part)?;
            ensure!(!is_partial_name(part), "partial files are not shared");
            path.push(part);
            ensure!(
                !is_link(&fs::symlink_metadata(&path).await?),
                "links are not shared"
            );
        }
    }
    let path = fs::canonicalize(path).await?;
    ensure!(path.starts_with(root), "path is outside shared directory");
    Ok(path)
}

fn is_link(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

struct Offer {
    id: String,
    name: String,
    bytes: u64,
    sha256: String,
}

impl Offer {
    fn parse(message: Message) -> Result<Self> {
        let Message::Offer {
            transfer_id,
            file_name,
            total_bytes,
            sha256,
        } = message
        else {
            bail!("file transfer must begin with an offer");
        };
        validate_name(&file_name)?;
        ensure!(Uuid::parse_str(&transfer_id).is_ok(), "invalid transfer ID");
        ensure!(
            sha256.len() == 64 && sha256.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "invalid SHA-256"
        );
        Ok(Self {
            id: transfer_id,
            name: file_name,
            bytes: total_bytes,
            sha256: sha256.to_ascii_lowercase(),
        })
    }

    fn message(&self) -> Message {
        Message::Offer {
            transfer_id: self.id.clone(),
            file_name: self.name.clone(),
            total_bytes: self.bytes,
            sha256: self.sha256.clone(),
        }
    }
}

fn file_name(path: &Path) -> Result<&str> {
    let Some(Component::Normal(name)) = path.components().next_back() else {
        bail!("missing file name");
    };
    let name = name.to_str().context("file name must be UTF-8")?;
    validate_name(name)?;
    Ok(name)
}

async fn open_source(path: &Path) -> Result<(Offer, fs::File)> {
    let name = file_name(path)?.into();
    ensure!(
        fs::metadata(path).await?.is_file(),
        "source must be a regular file"
    );
    let mut file = fs::File::open(path).await?;
    let bytes = file.metadata().await?.len();
    let mut hasher = Sha256::new();
    let length = hash(&mut file, &mut hasher, bytes).await?;
    ensure!(
        length == bytes && file.metadata().await?.len() == bytes,
        "source changed while hashing"
    );
    let offer = Offer {
        id: Uuid::new_v4().to_string(),
        name,
        bytes,
        sha256: hex::encode(hasher.finalize()),
    };
    Ok((offer, file))
}

async fn hash(file: &mut fs::File, hasher: &mut Sha256, limit: u64) -> Result<u64> {
    let mut total = 0;
    let mut buffer = vec![0; CHUNK_BYTES];
    let mut reader = file.take(limit);
    loop {
        let n = reader.read(&mut buffer).await?;
        if n == 0 {
            return Ok(total);
        }
        hasher.update(&buffer[..n]);
        total += n as u64;
    }
}

async fn send_contents(
    mut send: SendStream,
    mut recv: RecvStream,
    offer: Offer,
    mut file: fs::File,
    mut progress: impl FnMut(u64, u64),
) -> Result<FileReceipt> {
    let response: Result<Message, String> =
        timeout(TRANSFER_TIMEOUT, read_frame(&mut recv)).await??;
    let Message::ResumeFrom {
        transfer_id,
        mut offset,
    } = response.map_err(anyhow::Error::msg)?
    else {
        bail!("expected resume offset");
    };
    ensure!(
        transfer_id == offer.id && offset <= offer.bytes,
        "invalid resume offset"
    );
    file.seek(std::io::SeekFrom::Start(offset)).await?;
    progress(offset, offer.bytes);
    let mut buffer = vec![0; CHUNK_BYTES];
    while offset < offer.bytes {
        let count = (offer.bytes - offset).min(CHUNK_BYTES as u64) as usize;
        file.read_exact(&mut buffer[..count]).await?;
        timeout(
            TRANSFER_TIMEOUT,
            write_frame(
                &mut send,
                &Message::Chunk {
                    transfer_id: offer.id.clone(),
                    offset,
                    data: buffer[..count].to_vec(),
                },
            ),
        )
        .await??;
        offset += count as u64;
        progress(offset, offer.bytes);
    }
    write_frame(
        &mut send,
        &Message::Complete {
            transfer_id: offer.id.clone(),
        },
    )
    .await?;
    send.finish()?;
    let receipt: Result<FileReceipt, String> =
        timeout(TRANSFER_TIMEOUT, read_frame(&mut recv)).await??;
    let receipt = receipt.map_err(anyhow::Error::msg)?;
    let confirmation: Message = timeout(TRANSFER_TIMEOUT, read_frame(&mut recv)).await??;
    ensure!(
        matches!(confirmation, Message::Complete { transfer_id } if transfer_id == offer.id),
        "invalid file confirmation"
    );
    ensure!(
        receipt.ok && receipt.sha256 == offer.sha256 && receipt.bytes == offer.bytes,
        "file receipt failed integrity check"
    );
    Ok(receipt)
}

pub(super) async fn confirm(
    send: &mut SendStream,
    id: String,
    receipt: &FileReceipt,
) -> Result<()> {
    write_frame(send, &Ok::<_, String>(receipt)).await?;
    write_frame(send, &Message::Complete { transfer_id: id }).await?;
    send.finish()?;
    Ok(())
}

struct Destination {
    path: PathBuf,
    _lease: PartialLease,
    partial: PathBuf,
    file: fs::File,
}

impl Destination {
    async fn prepare(dir: &Path, name: &str, offer: &Offer, quota: Option<u64>) -> Result<Self> {
        ensure!(
            !is_partial_name(name),
            "file name is reserved for partial transfers"
        );
        fs::create_dir_all(dir).await?;
        let dir = fs::canonicalize(dir).await?;
        let path = dir.join(name);
        let key = Sha256::digest(format!("{name}\0{}\0{}", offer.sha256, offer.bytes).as_bytes());
        let partial = dir.join(format!(".{}{PART_SUFFIX}", hex::encode(key)));
        let lease = match quota {
            Some(quota) => reserve_upload(&dir, &partial, offer.bytes, quota).await?,
            None => PartialLease::acquire(partial.clone(), 0)?,
        };
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true);
        let file = match options.clone().create_new(true).open(&partial).await {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                let metadata = fs::symlink_metadata(&partial).await?;
                ensure!(
                    metadata.is_file() && !is_link(&metadata),
                    "unsafe partial file"
                );
                options.open(&partial).await?
            }
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            path,
            _lease: lease,
            partial,
            file,
        })
    }
}

static ACTIVE_PARTIALS: LazyLock<Mutex<HashMap<PathBuf, u64>>> = LazyLock::new(Default::default);
static UPLOAD_ADMISSION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn reserve_upload(
    dir: &Path,
    partial: &Path,
    bytes: u64,
    quota: u64,
) -> Result<PartialLease> {
    let _admission = UPLOAD_ADMISSION.lock().await;
    let active = ACTIVE_PARTIALS.lock().unwrap().clone();
    ensure!(!active.contains_key(partial), "transfer is already active");
    let mut used = active
        .iter()
        .filter(|(path, _)| path.parent() == Some(dir))
        .fold(bytes, |total, (_, reserved)| {
            total.saturating_add(*reserved)
        });
    let now = SystemTime::now();
    let mut entries = fs::read_dir(dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        if !entry.file_name().to_str().is_some_and(is_partial_name) {
            continue;
        }
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_file() || is_link(&metadata) {
            continue;
        }
        if let Some(reserved) = active.get(&path) {
            // Upload reservations already cover the bytes written so far.
            used = used.saturating_add(metadata.len().saturating_sub(*reserved));
            continue;
        }
        if metadata
            .modified()
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age >= PART_TTL)
        {
            // Claim the file before deleting. Another transfer may have resumed it.
            if let Ok(_cleanup) = PartialLease::acquire(path.clone(), 0) {
                if fs::remove_file(&path).await.is_ok() {
                    continue;
                }
            }
        }
        if path != partial {
            used = used.saturating_add(metadata.len());
        }
    }
    ensure!(
        used <= quota,
        "file transfer temporary storage quota exceeded ({quota} bytes)"
    );
    PartialLease::acquire(partial.to_owned(), bytes)
}

struct PartialLease(PathBuf);

impl PartialLease {
    fn acquire(path: PathBuf, reserved: u64) -> Result<Self> {
        let mut active = ACTIVE_PARTIALS.lock().unwrap();
        ensure!(!active.contains_key(&path), "transfer is already active");
        active.insert(path.clone(), reserved);
        Ok(Self(path))
    }
}

impl Drop for PartialLease {
    fn drop(&mut self) {
        ACTIVE_PARTIALS.lock().unwrap().remove(&self.0);
    }
}

async fn receive_contents(
    send: &mut SendStream,
    recv: &mut RecvStream,
    offer: Offer,
    mut dest: Destination,
    rename_duplicates: bool,
    mut progress: impl FnMut(u64, u64),
) -> Result<(String, FileReceipt)> {
    let mut hasher = Sha256::new();
    if dest.file.metadata().await?.len() > offer.bytes {
        dest.file.set_len(0).await?;
    }
    let mut offset = hash(&mut dest.file, &mut hasher, offer.bytes).await?;
    write_frame(
        send,
        &Ok::<_, String>(Message::ResumeFrom {
            transfer_id: offer.id.clone(),
            offset,
        }),
    )
    .await?;
    progress(offset, offer.bytes);
    loop {
        let frame = timeout(TRANSFER_TIMEOUT, read_frame(recv)).await;
        let message = match frame {
            Ok(Ok(message)) => message,
            other => {
                dest.file.flush().await?;
                other??
            }
        };
        match message {
            Message::Chunk {
                transfer_id,
                offset: at,
                data,
            } => {
                ensure!(
                    transfer_id == offer.id
                        && at == offset
                        && !data.is_empty()
                        && data.len() <= CHUNK_BYTES
                        && data.len() as u64 <= offer.bytes - offset,
                    "invalid file chunk"
                );
                dest.file.write_all(&data).await?;
                hasher.update(&data);
                offset += data.len() as u64;
                progress(offset, offer.bytes);
            }
            Message::Complete { transfer_id } if transfer_id == offer.id => break,
            _ => bail!("unexpected file transfer message"),
        }
    }
    let checksum = hex::encode(hasher.finalize());
    if offset != offer.bytes || checksum != offer.sha256 {
        if offset == offer.bytes {
            dest.file.set_len(0).await?;
        }
        bail!("file size or SHA-256 mismatch");
    }
    dest.file.sync_all().await?;
    let Destination {
        mut path,
        _lease,
        partial,
        file,
    } = dest;
    drop(file);
    if let Err(error) = commit_partial(&partial, &path).await {
        if error.kind() != ErrorKind::AlreadyExists || !rename_duplicates {
            return Err(error.into());
        }
        path.set_file_name(format!("{}-{}", Uuid::new_v4().simple(), offer.name));
        commit_partial(&partial, &path).await?;
    }
    Ok((
        offer.id,
        FileReceipt {
            ok: true,
            remote_path: path.to_string_lossy().into_owned(),
            sha256: checksum,
            bytes: offset,
        },
    ))
}

async fn commit_partial(partial: &Path, path: &Path) -> std::io::Result<()> {
    match fs::hard_link(partial, path).await {
        Ok(()) => {
            if let Err(error) = fs::remove_file(partial).await {
                tracing::warn!(%error, path = %partial.display(), "could not remove completed partial file");
            }
            Ok(())
        }
        Err(error) if matches!(error.kind(), ErrorKind::Unsupported | ErrorKind::PermissionDenied) => {
            let (partial, path) = (partial.to_owned(), path.to_owned());
            tokio::task::spawn_blocking(move || rename_no_replace(&partial, &path)).await?
        }
        Err(error) => Err(error),
    }
}

#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
fn rename_no_replace(partial: &Path, path: &Path) -> std::io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    renameat_with(CWD, partial, CWD, path, RenameFlags::NOREPLACE).map_err(Into::into)
}

#[cfg(windows)]
fn rename_no_replace(partial: &Path, path: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let (partial, path) = (wide(partial), wide(path));
    // Both NUL-terminated paths remain alive throughout the call.
    if unsafe { MoveFileExW(partial.as_ptr(), path.as_ptr(), 0) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux", target_os = "android", target_os = "macos")))]
fn rename_no_replace(_partial: &Path, _path: &Path) -> std::io::Result<()> {
    Err(ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stale_partials_are_hidden_and_reaped_without_touching_active_uploads() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("miryn-partials-{}", Uuid::new_v4()));
        fs::create_dir(&dir).await?;
        let dir = fs::canonicalize(dir).await?;
        let stale = dir.join(".stale.miryn.part");
        let active = dir.join(".active.miryn.part");
        let resume = dir.join(".resume.miryn.part");
        for path in [&stale, &active] {
            fs::write(path, [0; 10]).await?;
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)?
                .set_times(
                    std::fs::FileTimes::new().set_modified(SystemTime::now() - PART_TTL * 2),
                )?;
        }
        fs::write(&resume, [0; 4]).await?;
        fs::write(dir.join("visible.txt"), []).await?;
        let lease = PartialLease::acquire(active.clone(), 10)?;
        let resumed = reserve_upload(&dir, &resume, 12, 22).await?;
        assert!(!stale.exists());
        assert!(active.exists());
        assert_eq!(fs::metadata(&resume).await?.len(), 4);
        assert!(reserve_upload(&dir, &dir.join(".new.miryn.part"), 1, 22)
            .await
            .is_err());
        assert_eq!(list(&dir, "").await?.entries[0].name, "visible.txt");
        assert_eq!(list(&dir, "").await?.entries.len(), 1);
        assert!(safe_path(&dir, ".resume.miryn.part").await.is_err());
        drop((resumed, lease));
        fs::remove_dir_all(dir).await?;
        Ok(())
    }
}
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn fallback_commit_preserves_existing_destination() -> Result<()> {
        let folder = std::env::temp_dir().join(format!("miryn-no-replace-{}", Uuid::new_v4()));
        std::fs::create_dir(&folder)?;
        let from = folder.join("part");
        let to = folder.join("file");
        std::fs::write(&from, b"new")?;
        std::fs::write(&to, b"old")?;
        assert_eq!(rename_no_replace(&from, &to).unwrap_err().kind(), ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&to)?, b"old");
        std::fs::remove_file(&to)?;
        rename_no_replace(&from, &to)?;
        assert!(!from.exists());
        assert_eq!(std::fs::read(&to)?, b"new");
        std::fs::remove_dir_all(folder)?;
        Ok(())
    }
