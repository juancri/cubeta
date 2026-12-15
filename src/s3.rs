//! S3 operations. Everything here runs on the Tokio runtime, never on the
//! GTK main thread.

use std::collections::VecDeque;
use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use aws_config::BehaviorVersion;
use aws_sdk_s3::Client;
use aws_sdk_s3::config::Region;
use aws_sdk_s3::error::{DisplayErrorContext, ProvideErrorMetadata, SdkError};
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{
    CompletedMultipartUpload, CompletedPart, Delete, ObjectCannedAcl, ObjectIdentifier,
    ServerSideEncryption, StorageClass,
};
use gtk::glib;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::config::{Connection, Credentials};
use crate::pane::{Entry, EntryKind};

const DEFAULT_REGION: &str = "us-east-1";

pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME
        .get_or_init(|| tokio::runtime::Runtime::new().expect("could not start the Tokio runtime"))
}

/// Turns an SDK error into a message a person can read.
fn describe<E, R>(err: SdkError<E, R>) -> String
where
    E: ProvideErrorMetadata + Error + 'static,
    R: std::fmt::Debug + 'static,
{
    match (err.code(), err.message()) {
        (_, Some(message)) => message.to_string(),
        (Some(code), None) => code.to_string(),
        _ => DisplayErrorContext(&err).to_string(),
    }
}

pub async fn client(conn: &Connection) -> Client {
    let mut loader = aws_config::defaults(BehaviorVersion::latest());
    match &conn.credentials {
        Credentials::Profile { profile } => loader = loader.profile_name(profile),
        Credentials::Keys {
            access_key_id,
            secret_access_key,
        } => {
            loader = loader.credentials_provider(aws_sdk_s3::config::Credentials::new(
                access_key_id,
                secret_access_key,
                None,
                None,
                "cubeta",
            ));
        }
    }
    if let Some(region) = &conn.region {
        loader = loader.region(Region::new(region.clone()));
    }

    let shared = loader.load().await;
    let mut builder = aws_sdk_s3::config::Builder::from(&shared);
    if shared.region().is_none() {
        builder = builder.region(Region::from_static(DEFAULT_REGION));
    }
    if let Some(endpoint) = &conn.endpoint {
        builder = builder.endpoint_url(endpoint).force_path_style(true);
    }
    Client::from_conf(builder.build())
}

/// Amazon S3 only serves a bucket from its own region, so a connection that
/// browses every bucket needs a client per region.
pub async fn bucket_client(base: &Client, conn: &Connection, bucket: &str) -> Client {
    if conn.endpoint.is_some() {
        return base.clone();
    }
    let Ok(output) = base.get_bucket_location().bucket(bucket).send().await else {
        return base.clone();
    };
    let region = match output.location_constraint().map(|c| c.as_str()) {
        None | Some("") => DEFAULT_REGION,
        Some("EU") => "eu-west-1",
        Some(region) => region,
    };
    if base.config().region().map(|r| r.as_ref()) == Some(region) {
        return base.clone();
    }
    let config = base
        .config()
        .to_builder()
        .region(Region::new(region.to_string()))
        .build();
    Client::from_conf(config)
}

pub async fn bucket_names(client: &Client) -> Result<Vec<String>, String> {
    let output = client.list_buckets().send().await.map_err(describe)?;
    Ok(output
        .buckets()
        .iter()
        .filter_map(|b| b.name().map(str::to_string))
        .collect())
}

pub async fn list_buckets(client: &Client) -> Result<Vec<Entry>, String> {
    let output = client.list_buckets().send().await.map_err(describe)?;
    Ok(output
        .buckets()
        .iter()
        .filter_map(|b| {
            Some(Entry {
                modified: b.creation_date().map(|d| d.secs()),
                ..Entry::new(b.name()?, EntryKind::Bucket)
            })
        })
        .collect())
}

/// Lists one "folder" of a bucket: the objects and common prefixes directly
/// under `prefix`.
pub async fn list(client: &Client, bucket: &str, prefix: &str) -> Result<Vec<Entry>, String> {
    let mut entries = Vec::new();
    let mut pages = client
        .list_objects_v2()
        .bucket(bucket)
        .prefix(prefix)
        .delimiter("/")
        .into_paginator()
        .send();

    while let Some(page) = pages.next().await {
        let page = page.map_err(describe)?;
        for common in page.common_prefixes() {
            let Some(name) = common.prefix().and_then(|p| p.strip_prefix(prefix)) else {
                continue;
            };
            let name = name.trim_end_matches('/');
            if !name.is_empty() {
                entries.push(Entry::new(name, EntryKind::Dir));
            }
        }
        for object in page.contents() {
            let Some(name) = object.key().and_then(|k| k.strip_prefix(prefix)) else {
                continue;
            };
            // The folder placeholder object some tools create ("prefix/").
            if name.is_empty() {
                continue;
            }
            entries.push(Entry {
                size: object.size().map(|s| s.max(0) as u64),
                modified: object.last_modified().map(|d| d.secs()),
                storage_class: object.storage_class().map(|c| c.as_str().to_string()),
                etag: object.e_tag().map(|e| e.trim_matches('"').to_string()),
                ..Entry::new(name, EntryKind::File)
            });
        }
    }
    Ok(entries)
}

/// Uploads larger than this go in parts, which reports progress as each part
/// finishes and lifts the 5 GB limit of a single PUT.
const PART_SIZE: u64 = 8 * 1024 * 1024;
/// S3 accepts at most this many parts per upload.
const MAX_PARTS: u64 = 10_000;

/// How many lines an operation's log keeps. Older lines go first.
const LOG_LIMIT: usize = 10_000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Error,
}

#[derive(Clone)]
pub struct LogLine {
    pub time: SystemTime,
    pub level: LogLevel,
    pub text: String,
}

#[derive(Default)]
struct LogLines {
    lines: VecDeque<LogLine>,
    /// Lines dropped from the front to stay within LOG_LIMIT.
    dropped: u64,
}

/// What an operation did, step by step, for its details window. Shared
/// between the queue and the operation, across retries.
#[derive(Clone, Default)]
pub struct Log(Arc<Mutex<LogLines>>);

impl Log {
    pub fn info(&self, text: impl Into<String>) {
        self.push(LogLevel::Info, text.into());
    }

    pub fn error(&self, text: impl Into<String>) {
        self.push(LogLevel::Error, text.into());
    }

    fn push(&self, level: LogLevel, text: String) {
        let mut log = self.0.lock().unwrap();
        if log.lines.len() == LOG_LIMIT {
            log.lines.pop_front();
            log.dropped += 1;
        }
        log.lines.push_back(LogLine {
            time: SystemTime::now(),
            level,
            text,
        });
    }

    /// The lines from number `from` on, counting every line ever written,
    /// and the number of the first one returned: higher than `from` when
    /// lines in between were dropped.
    pub fn since(&self, from: u64) -> (u64, Vec<LogLine>) {
        let log = self.0.lock().unwrap();
        let first = from.max(log.dropped);
        let skip = (first - log.dropped) as usize;
        (first, log.lines.iter().skip(skip).cloned().collect())
    }
}

/// Shared between a running operation and the queue that shows it.
#[derive(Clone, Default)]
pub struct Progress {
    done: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    log: Log,
}

impl Progress {
    /// A fresh progress that writes to `log`.
    pub fn with_log(log: Log) -> Self {
        Self {
            log,
            ..Self::default()
        }
    }

    pub fn log(&self) -> &Log {
        &self.log
    }

    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    /// Zero while unknown.
    pub fn total(&self) -> u64 {
        // Pairs with set_total, so whatever was added before the total was
        // set is visible once the total is.
        self.total.load(Ordering::Acquire)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    fn set_total(&self, total: u64) {
        self.total.store(total, Ordering::Release);
    }

    fn add(&self, amount: u64) {
        self.done.fetch_add(amount, Ordering::Relaxed);
    }

    fn check(&self) -> Result<(), String> {
        if self.is_cancelled() {
            Err("Cancelled".to_string())
        } else {
            Ok(())
        }
    }
}

/// What a failed or cancelled transfer leaves behind, so that retrying it
/// goes on from there. Whoever holds it calls `discard` once the transfer
/// will not be retried, or the leftovers stay on disk or in the bucket.
#[derive(Clone, Default)]
pub struct Partial(Arc<Mutex<Option<Leftover>>>);

enum Leftover {
    /// The bytes downloaded so far, of the object version with this ETag.
    Download { tmp: PathBuf, etag: String },
    /// A multipart upload with some parts sent, of the file as it was then.
    Upload {
        bucket: String,
        key: String,
        upload_id: String,
        file_len: u64,
        modified: Option<SystemTime>,
    },
}

impl Partial {
    /// Whether a retry would go on from where the transfer stopped.
    pub fn is_resumable(&self) -> bool {
        self.0.lock().unwrap().is_some()
    }

    fn take(&self) -> Option<Leftover> {
        self.0.lock().unwrap().take()
    }

    fn set(&self, leftover: Leftover) {
        *self.0.lock().unwrap() = Some(leftover);
    }

    /// Deletes the partial file or aborts the multipart upload, whichever
    /// the transfer left.
    pub async fn discard(&self, client: Client) {
        match self.take() {
            Some(Leftover::Download { tmp, .. }) => {
                let _ = tokio::fs::remove_file(&tmp).await;
            }
            Some(Leftover::Upload {
                bucket,
                key,
                upload_id,
                ..
            }) => abort_upload(&client, &bucket, &key, &upload_id).await,
            None => {}
        }
    }
}

/// Otherwise the parts already sent stay stored (and billed).
async fn abort_upload(client: &Client, bucket: &str, key: &str, upload_id: &str) {
    let _ = client
        .abort_multipart_upload()
        .bucket(bucket)
        .key(key)
        .upload_id(upload_id)
        .send()
        .await;
}

/// Downloads an object to `dest`, writing to a temporary file first so a
/// failed or cancelled transfer never leaves a truncated file in its place.
/// The temporary file stays in `partial`, and a retry with the same
/// `partial` downloads only what it is missing, as long as the object has
/// not changed.
pub async fn download(
    client: Client,
    bucket: String,
    key: String,
    dest: PathBuf,
    resume: bool,
    progress: Progress,
    partial: Partial,
) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| e.to_string())?;
    }
    let log = progress.log().clone();
    log.info(format!(
        "Downloading s3://{bucket}/{key} to {}",
        dest.display()
    ));
    if resume {
        return download_rest(client, bucket, key, dest, progress).await;
    }

    let mut tmp_name = dest.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".part");
    let tmp = dest.with_file_name(tmp_name);

    // Goes on from the bytes already there, if they are of this version.
    let mut offset = 0;
    let mut etag = None;
    if let Some(Leftover::Download {
        tmp: old,
        etag: old_etag,
    }) = partial.take()
    {
        let head = match client.head_object().bucket(&bucket).key(&key).send().await {
            Ok(head) => head,
            Err(err) => {
                partial.set(Leftover::Download {
                    tmp: old,
                    etag: old_etag,
                });
                return Err(describe(err));
            }
        };
        let have = tokio::fs::metadata(&old).await.map(|m| m.len()).ok();
        let total = head.content_length().unwrap_or(0).max(0) as u64;
        match have {
            Some(have) if old == tmp && head.e_tag() == Some(old_etag.as_str()) && have < total => {
                log.info(format!(
                    "Resuming: {} of {} already downloaded",
                    glib::format_size(have),
                    glib::format_size(total)
                ));
                offset = have;
                etag = Some(old_etag);
            }
            _ => {
                log.info("The object or the partial file changed: starting over");
                let _ = tokio::fs::remove_file(&old).await;
            }
        }
    }

    let mut request = client.get_object().bucket(&bucket).key(&key);
    if let Some(etag) = &etag {
        request = request.range(format!("bytes={offset}-")).if_match(etag);
    }
    let output = match request.send().await {
        Ok(output) => output,
        Err(err) => {
            // Keep what is there: the object may still be the same later.
            if let Some(etag) = etag {
                partial.set(Leftover::Download { tmp, etag });
            }
            return Err(describe(err));
        }
    };
    let etag = output.e_tag().map(str::to_string);
    let length = output.content_length().unwrap_or(0).max(0) as u64;
    log.info(format!(
        "Receiving {}{} into {}",
        glib::format_size(length),
        etag.as_deref()
            .map(|e| format!(", ETag {}", e.trim_matches('"')))
            .unwrap_or_default(),
        tmp.display()
    ));
    progress.add(offset);
    progress.set_total(offset + length);

    let result = async {
        let mut file = if offset > 0 {
            tokio::fs::OpenOptions::new().append(true).open(&tmp).await
        } else {
            tokio::fs::File::create(&tmp).await
        }
        .map_err(|e| e.to_string())?;
        let mut body = output.body;
        let copied = async {
            while let Some(chunk) = body.try_next().await.map_err(|e| e.to_string())? {
                progress.check()?;
                file.write_all(&chunk).await.map_err(|e| e.to_string())?;
                progress.add(chunk.len() as u64);
            }
            Ok::<_, String>(())
        }
        .await;
        // Whatever reached the file stays there, also after an error.
        file.flush().await.map_err(|e| e.to_string())?;
        copied?;
        tokio::fs::rename(&tmp, &dest)
            .await
            .map_err(|e| e.to_string())
    }
    .await;

    match &result {
        Ok(()) => log.info(format!("Saved as {}", dest.display())),
        Err(_) => match etag {
            Some(etag) if tmp.exists() => {
                log.info(format!(
                    "Kept the {} received in {}, for a retry to resume",
                    glib::format_size(progress.done()),
                    tmp.display()
                ));
                partial.set(Leftover::Download { tmp, etag });
            }
            _ => {
                let _ = tokio::fs::remove_file(&tmp).await;
            }
        },
    }
    result
}

/// Appends to `dest` whatever it is missing of the object, as gftp's
/// "Resume" does.
async fn download_rest(
    client: Client,
    bucket: String,
    key: String,
    dest: PathBuf,
    progress: Progress,
) -> Result<(), String> {
    let offset = tokio::fs::metadata(&dest)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    let head = client
        .head_object()
        .bucket(&bucket)
        .key(&key)
        .send()
        .await
        .map_err(describe)?;
    let total = head.content_length().unwrap_or(0).max(0) as u64;
    // What is already on disk counts as done before the total shows up, so
    // the queue never mistakes it for transfer speed.
    progress.add(offset.min(total));
    progress.set_total(total);
    if offset >= total {
        progress.log().info(format!(
            "{} already has all {}: nothing to download",
            dest.display(),
            glib::format_size(total)
        ));
        return Ok(());
    }
    progress.log().info(format!(
        "Appending the missing {} to {}, which has {}",
        glib::format_size(total - offset),
        dest.display(),
        glib::format_size(offset)
    ));

    let output = client
        .get_object()
        .bucket(bucket)
        .key(key)
        .range(format!("bytes={offset}-"))
        .send()
        .await
        .map_err(describe)?;
    let mut file = tokio::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&dest)
        .await
        .map_err(|e| e.to_string())?;
    let mut body = output.body;
    while let Some(chunk) = body.try_next().await.map_err(|e| e.to_string())? {
        progress.check()?;
        file.write_all(&chunk).await.map_err(|e| e.to_string())?;
        progress.add(chunk.len() as u64);
    }
    file.flush().await.map_err(|e| e.to_string())?;
    progress.log().info(format!("Saved as {}", dest.display()));
    Ok(())
}

/// Server-side encryption for uploaded objects.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Encryption {
    /// Whatever the bucket's default encryption is.
    #[default]
    BucketDefault,
    /// SSE-S3: keys managed by S3 (AES-256).
    S3,
    /// SSE-KMS, with the AWS managed key when no key id is given.
    Kms { key_id: Option<String> },
}

/// Settings for uploaded objects. Each `None` or empty value leaves the
/// bucket's default.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UploadOptions {
    /// Canned ACL, such as "public-read".
    pub acl: Option<String>,
    /// Such as "STANDARD_IA" or "GLACIER_IR".
    pub storage_class: Option<String>,
    pub encryption: Encryption,
    /// Replaces the type detected from each file's name.
    pub content_type: Option<String>,
    pub cache_control: Option<String>,
    pub content_disposition: Option<String>,
    /// User metadata, stored as x-amz-meta-* headers.
    pub metadata: Vec<(String, String)>,
    pub tags: Vec<(String, String)>,
}

impl UploadOptions {
    /// A short description of what differs from the defaults, for the queue.
    pub fn describe(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(acl) = &self.acl {
            parts.push(format!("ACL {acl}"));
        }
        if let Some(class) = &self.storage_class {
            parts.push(class.clone());
        }
        match &self.encryption {
            Encryption::BucketDefault => {}
            Encryption::S3 => parts.push("SSE-S3".into()),
            Encryption::Kms { .. } => parts.push("SSE-KMS".into()),
        }
        for (value, name) in [
            (&self.content_type, "Content-Type"),
            (&self.cache_control, "Cache-Control"),
            (&self.content_disposition, "Content-Disposition"),
        ] {
            if value.is_some() {
                parts.push(name.to_string());
            }
        }
        let count =
            |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        if !self.metadata.is_empty() {
            parts.push(count(
                self.metadata.len(),
                "metadata field",
                "metadata fields",
            ));
        }
        if !self.tags.is_empty() {
            parts.push(count(self.tags.len(), "tag", "tags"));
        }
        (!parts.is_empty()).then(|| parts.join(", "))
    }

    fn metadata_map(&self) -> Option<std::collections::HashMap<String, String>> {
        (!self.metadata.is_empty()).then(|| self.metadata.iter().cloned().collect())
    }

    /// Tags as the URL query the Tagging header expects.
    fn tagging(&self) -> Option<String> {
        (!self.tags.is_empty()).then(|| {
            self.tags
                .iter()
                .map(|(k, v)| format!("{}={}", form_encode(k), form_encode(v)))
                .collect::<Vec<_>>()
                .join("&")
        })
    }

    fn sse(&self) -> (Option<ServerSideEncryption>, Option<String>) {
        match &self.encryption {
            Encryption::BucketDefault => (None, None),
            Encryption::S3 => (Some(ServerSideEncryption::Aes256), None),
            Encryption::Kms { key_id } => (Some(ServerSideEncryption::AwsKms), key_id.clone()),
        }
    }
}

/// Percent-encodes everything but unreserved characters.
fn form_encode(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// Applies `UploadOptions` to a PutObject or CreateMultipartUpload request,
/// which have the same setters but different types.
macro_rules! with_options {
    ($request:expr, $options:expr) => {{
        let options: &UploadOptions = $options;
        let (sse, kms_key) = options.sse();
        $request
            .set_acl(options.acl.as_deref().map(ObjectCannedAcl::from))
            .set_storage_class(options.storage_class.as_deref().map(StorageClass::from))
            .set_server_side_encryption(sse)
            .set_ssekms_key_id(kms_key)
            .set_content_type(options.content_type.clone())
            .set_cache_control(options.cache_control.clone())
            .set_content_disposition(options.content_disposition.clone())
            .set_metadata(options.metadata_map())
            .set_tagging(options.tagging())
    }};
}

/// Uploads a file. Large files go in parts; if that fails or is cancelled
/// the parts sent stay in `partial`, and a retry with the same `partial`
/// sends only the rest, as long as the file has not changed.
pub async fn upload(
    client: Client,
    bucket: String,
    key: String,
    path: PathBuf,
    options: UploadOptions,
    progress: Progress,
    partial: Partial,
) -> Result<(), String> {
    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|e| e.to_string())?;
    let size = metadata.len();
    let modified = metadata.modified().ok();
    let part_size = PART_SIZE.max(size.div_ceil(MAX_PARTS));
    let log = progress.log().clone();
    log.info(format!(
        "Uploading {} ({}) to s3://{bucket}/{key}",
        path.display(),
        glib::format_size(size)
    ));
    if let Some(described) = options.describe() {
        log.info(format!("Options: {described}"));
    }

    let resumed = match partial.take() {
        Some(Leftover::Upload {
            bucket: old_bucket,
            key: old_key,
            upload_id,
            file_len,
            modified: old_modified,
        }) => {
            let same = old_bucket == bucket
                && old_key == key
                && file_len == size
                && old_modified == modified
                && size > PART_SIZE;
            let parts = if same {
                sent_parts(&client, &bucket, &key, &upload_id, size, part_size).await
            } else {
                None
            };
            match parts {
                Some(parts) => {
                    log.info(format!(
                        "Resuming multipart upload {upload_id}: {} of {} parts already sent",
                        parts.len(),
                        size.div_ceil(part_size)
                    ));
                    Some((upload_id, parts))
                }
                None => {
                    log.info(format!(
                        "The file or the unfinished upload changed: aborting upload \
                         {upload_id} and starting over"
                    ));
                    abort_upload(&client, &old_bucket, &old_key, &upload_id).await;
                    None
                }
            }
        }
        Some(leftover) => {
            partial.set(leftover);
            None
        }
        None => None,
    };

    if size <= PART_SIZE {
        log.info("Sending it in a single request");
        progress.set_total(size);
        let body = ByteStream::from_path(&path)
            .await
            .map_err(|e| e.to_string())?;
        with_options!(client.put_object(), &options)
            .bucket(bucket)
            .key(key)
            .body(body)
            .send()
            .await
            .map_err(describe)?;
        progress.add(size);
        log.info("Uploaded");
        return Ok(());
    }

    let (upload_id, mut parts) = match resumed {
        Some(resumed) => resumed,
        None => {
            let created = with_options!(client.create_multipart_upload(), &options)
                .bucket(&bucket)
                .key(&key)
                .send()
                .await
                .map_err(describe)?;
            let upload_id = created
                .upload_id()
                .ok_or("The server did not start the upload")?
                .to_string();
            log.info(format!(
                "Started multipart upload {upload_id}: {} parts of {}",
                size.div_ceil(part_size),
                glib::format_size(part_size)
            ));
            (upload_id, Vec::new())
        }
    };
    let part_count = size.div_ceil(part_size);
    let sent = (parts.len() as u64 * part_size).min(size);
    progress.add(sent);
    progress.set_total(size);

    let result = async {
        let mut file = tokio::fs::File::open(&path)
            .await
            .map_err(|e| e.to_string())?;
        file.seek(std::io::SeekFrom::Start(sent))
            .await
            .map_err(|e| e.to_string())?;
        for number in parts.len() as i32 + 1.. {
            progress.check()?;
            let mut buffer = Vec::with_capacity(part_size as usize);
            (&mut file)
                .take(part_size)
                .read_to_end(&mut buffer)
                .await
                .map_err(|e| e.to_string())?;
            if buffer.is_empty() {
                break;
            }
            let length = buffer.len() as u64;
            let output = client
                .upload_part()
                .bucket(&bucket)
                .key(&key)
                .upload_id(&upload_id)
                .part_number(number)
                .body(ByteStream::from(buffer))
                .send()
                .await
                .map_err(describe)?;
            parts.push(
                CompletedPart::builder()
                    .part_number(number)
                    .set_e_tag(output.e_tag().map(str::to_string))
                    .build(),
            );
            progress.add(length);
            log.info(format!(
                "Sent part {number} of {part_count} ({})",
                glib::format_size(length)
            ));
        }
        client
            .complete_multipart_upload()
            .bucket(&bucket)
            .key(&key)
            .upload_id(&upload_id)
            .multipart_upload(
                CompletedMultipartUpload::builder()
                    .set_parts(Some(parts))
                    .build(),
            )
            .send()
            .await
            .map_err(describe)?;
        log.info("Completed the multipart upload");
        Ok(())
    }
    .await;

    if result.is_err() {
        log.info(format!(
            "Kept multipart upload {upload_id} with the parts sent, for a retry to resume"
        ));
        partial.set(Leftover::Upload {
            bucket,
            key,
            upload_id,
            file_len: size,
            modified,
        });
    }
    result
}

/// The parts of an unfinished upload that can be kept: those numbered from 1
/// on without gaps and of the size they should have. None if the upload is
/// gone.
async fn sent_parts(
    client: &Client,
    bucket: &str,
    key: &str,
    upload_id: &str,
    size: u64,
    part_size: u64,
) -> Option<Vec<CompletedPart>> {
    let mut listed = Vec::new();
    let mut marker = None;
    loop {
        let output = client
            .list_parts()
            .bucket(bucket)
            .key(key)
            .upload_id(upload_id)
            .set_part_number_marker(marker)
            .send()
            .await
            .ok()?;
        listed.extend(output.parts().iter().map(|part| {
            (
                part.part_number().unwrap_or(0),
                part.size().unwrap_or(0).max(0) as u64,
                part.e_tag().map(str::to_string),
            )
        }));
        if output.is_truncated() != Some(true) {
            break;
        }
        marker = output.next_part_number_marker().map(str::to_string);
        if marker.is_none() {
            break;
        }
    }
    listed.sort_by_key(|(number, _, _)| *number);

    let mut parts = Vec::new();
    for (number, part_len, etag) in listed {
        let expected = number as u64;
        let start = (expected.max(1) - 1) * part_size;
        let should_be = part_size.min(size.saturating_sub(start));
        if expected != parts.len() as u64 + 1 || part_len != should_be || etag.is_none() {
            break;
        }
        parts.push(
            CompletedPart::builder()
                .part_number(number)
                .set_e_tag(etag)
                .build(),
        );
    }
    Some(parts)
}

/// An object found by a recursive listing.
pub struct ObjectInfo {
    pub key: String,
    pub size: u64,
}

/// Every object under `prefix`, at any depth.
pub async fn list_objects(
    client: &Client,
    bucket: &str,
    prefix: &str,
) -> Result<Vec<ObjectInfo>, String> {
    let mut objects = Vec::new();
    let mut pages = client
        .list_objects_v2()
        .bucket(bucket)
        .prefix(prefix)
        .into_paginator()
        .send();
    while let Some(page) = pages.next().await {
        let page = page.map_err(describe)?;
        objects.extend(page.contents().iter().filter_map(|o| {
            Some(ObjectInfo {
                key: o.key()?.to_string(),
                size: o.size().unwrap_or(0).max(0) as u64,
            })
        }));
    }
    Ok(objects)
}

/// Every key under `prefix`, at any depth: what deleting a folder removes.
pub async fn list_keys(
    client: Client,
    bucket: String,
    prefix: String,
) -> Result<Vec<String>, String> {
    let objects = list_objects(&client, &bucket, &prefix).await?;
    Ok(objects.into_iter().map(|o| o.key).collect())
}

/// Creates the empty "folder/" object S3 consoles use to show a folder.
pub async fn create_folder(client: Client, bucket: String, key: String) -> Result<(), String> {
    client
        .put_object()
        .bucket(bucket)
        .key(key)
        .body(ByteStream::from_static(b""))
        .send()
        .await
        .map_err(describe)?;
    Ok(())
}

/// Percent-encodes a key for the CopySource header.
fn encode_key(key: &str) -> String {
    let mut encoded = String::with_capacity(key.len());
    for byte in key.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// Renames objects, which S3 does not support directly: copies each one to
/// its new key, then deletes the old keys. Progress counts copies.
pub async fn rename_keys(
    client: Client,
    bucket: String,
    pairs: Vec<(String, String)>,
    progress: Progress,
) -> Result<(), String> {
    progress.set_total(pairs.len() as u64);
    let log = progress.log().clone();
    log.info(format!(
        "Renaming {} object(s) in s3://{bucket}",
        pairs.len()
    ));
    for (from, to) in &pairs {
        progress.check()?;
        client
            .copy_object()
            .bucket(&bucket)
            .key(to)
            .copy_source(format!("{bucket}/{}", encode_key(from)))
            .send()
            .await
            .map_err(describe)?;
        progress.add(1);
        log.info(format!("Copied {from} to {to}"));
    }
    let old = pairs.into_iter().map(|(from, _)| from).collect();
    delete_keys(client, bucket, old, Progress::with_log(log)).await
}

/// Deletes the given keys, up to 1000 per request. Progress counts keys.
pub async fn delete_keys(
    client: Client,
    bucket: String,
    keys: Vec<String>,
    progress: Progress,
) -> Result<(), String> {
    progress.set_total(keys.len() as u64);
    let log = progress.log().clone();
    log.info(format!(
        "Deleting {} object(s) from s3://{bucket}",
        keys.len()
    ));

    // A single object goes through DeleteObject, which every S3-compatible
    // service supports.
    if let [key] = keys.as_slice() {
        client
            .delete_object()
            .bucket(&bucket)
            .key(key)
            .send()
            .await
            .map_err(describe)?;
        progress.add(1);
        log.info(format!("Deleted {key}"));
        return Ok(());
    }

    for chunk in keys.chunks(1000) {
        progress.check()?;
        let objects = chunk
            .iter()
            .map(|key| ObjectIdentifier::builder().key(key).build())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        let delete = Delete::builder()
            .set_objects(Some(objects))
            .quiet(true)
            .build()
            .map_err(|e| e.to_string())?;
        let output = client
            .delete_objects()
            .bucket(&bucket)
            .delete(delete)
            .send()
            .await
            .map_err(describe)?;
        log_deleted(&log, chunk.iter().map(|key| (key.as_str(), None)), &output);
        if let Some(error) = output.errors().first() {
            let failed = output.errors().len();
            return Err(format!(
                "Could not delete {failed} file(s). {}: {}",
                error.key().unwrap_or_default(),
                error.message().or(error.code()).unwrap_or("unknown error"),
            ));
        }
        progress.add(chunk.len() as u64);
    }
    Ok(())
}

/// Logs each object of a DeleteObjects request as deleted or not. Quiet
/// requests only report errors, so the rest were deleted.
fn log_deleted<'a>(
    log: &Log,
    requested: impl Iterator<Item = (&'a str, Option<&'a str>)>,
    output: &aws_sdk_s3::operation::delete_objects::DeleteObjectsOutput,
) {
    let failed = |key: &str, version: Option<&str>| {
        output
            .errors()
            .iter()
            .find(|e| e.key() == Some(key) && (version.is_none() || e.version_id() == version))
    };
    for (key, version) in requested {
        let what = match version {
            Some(version) => format!("{key} (version {version})"),
            None => key.to_string(),
        };
        match failed(key, version) {
            Some(error) => log.error(format!(
                "Could not delete {what}: {}",
                error.message().or(error.code()).unwrap_or("unknown error")
            )),
            None => log.info(format!("Deleted {what}")),
        }
    }
}

/// Whether a bucket holds any object at all.
pub async fn bucket_is_empty(client: Client, bucket: String) -> Result<bool, String> {
    let output = client
        .list_objects_v2()
        .bucket(&bucket)
        .max_keys(1)
        .send()
        .await
        .map_err(describe)?;
    Ok(output.contents().is_empty())
}

/// Every object version and delete marker in a bucket, as (key, version id).
/// S3 only deletes a versioned bucket once all of them are gone.
async fn list_versions(client: &Client, bucket: &str) -> Result<Vec<(String, String)>, String> {
    let mut versions = Vec::new();
    let (mut key_marker, mut version_marker) = (None, None);
    loop {
        let page = client
            .list_object_versions()
            .bucket(bucket)
            .set_key_marker(key_marker)
            .set_version_id_marker(version_marker)
            .send()
            .await
            .map_err(describe)?;
        let ids = page
            .versions()
            .iter()
            .map(|v| (v.key(), v.version_id()))
            .chain(
                page.delete_markers()
                    .iter()
                    .map(|m| (m.key(), m.version_id())),
            );
        versions.extend(ids.filter_map(|(key, id)| Some((key?.to_string(), id?.to_string()))));
        if page.is_truncated() != Some(true) {
            return Ok(versions);
        }
        key_marker = page.next_key_marker().map(str::to_string);
        version_marker = page.next_version_id_marker().map(str::to_string);
        if key_marker.is_none() {
            return Ok(versions);
        }
    }
}

/// Aborts the bucket's unfinished multipart uploads, as far as the server
/// allows: some keep a bucket from being deleted.
async fn abort_all_uploads(client: &Client, bucket: &str, log: &Log) {
    let (mut key_marker, mut upload_marker) = (None, None);
    loop {
        let Ok(page) = client
            .list_multipart_uploads()
            .bucket(bucket)
            .set_key_marker(key_marker)
            .set_upload_id_marker(upload_marker)
            .send()
            .await
        else {
            return;
        };
        for upload in page.uploads() {
            if let (Some(key), Some(id)) = (upload.key(), upload.upload_id()) {
                abort_upload(client, bucket, key, id).await;
                log.info(format!("Aborted the unfinished upload of {key}"));
            }
        }
        key_marker = page.next_key_marker().map(str::to_string);
        upload_marker = page.next_upload_id_marker().map(str::to_string);
        if page.is_truncated() != Some(true) || key_marker.is_none() {
            return;
        }
    }
}

/// Deletes a bucket, emptying it first since S3 refuses to delete a bucket
/// with anything in it. Progress counts objects, plus one for the bucket.
pub async fn delete_bucket(
    client: Client,
    bucket: String,
    progress: Progress,
) -> Result<(), String> {
    // Not every S3-compatible service lists versions; those that do not
    // have no versions to delete either.
    let log = progress.log().clone();
    log.info(format!("Listing the object versions in s3://{bucket}"));
    let objects: Vec<(String, Option<String>)> = match list_versions(&client, &bucket).await {
        Ok(versions) => versions
            .into_iter()
            .map(|(key, id)| (key, Some(id)))
            .collect(),
        Err(error) => {
            log.info(format!(
                "Could not list versions ({error}): listing the objects instead"
            ));
            list_objects(&client, &bucket, "")
                .await?
                .into_iter()
                .map(|o| (o.key, None))
                .collect()
        }
    };
    log.info(match objects.len() {
        0 => "The bucket is empty".to_string(),
        n => format!("Emptying the bucket: {n} object(s) and version(s) to delete"),
    });
    progress.set_total(objects.len() as u64 + 1);

    for chunk in objects.chunks(1000) {
        progress.check()?;
        let ids = chunk
            .iter()
            .map(|(key, version)| {
                ObjectIdentifier::builder()
                    .key(key)
                    .set_version_id(version.clone())
                    .build()
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        let delete = Delete::builder()
            .set_objects(Some(ids))
            .quiet(true)
            .build()
            .map_err(|e| e.to_string())?;
        let output = client
            .delete_objects()
            .bucket(&bucket)
            .delete(delete)
            .send()
            .await
            .map_err(describe)?;
        let requested = chunk.iter().map(|(key, v)| (key.as_str(), v.as_deref()));
        log_deleted(&log, requested, &output);
        if let Some(error) = output.errors().first() {
            let failed = output.errors().len();
            return Err(format!(
                "Could not delete {failed} file(s). {}: {}",
                error.key().unwrap_or_default(),
                error.message().or(error.code()).unwrap_or("unknown error"),
            ));
        }
        progress.add(chunk.len() as u64);
    }

    progress.check()?;
    abort_all_uploads(&client, &bucket, &log).await;
    client
        .delete_bucket()
        .bucket(&bucket)
        .send()
        .await
        .map_err(describe)?;
    progress.add(1);
    log.info(format!("Deleted the bucket {bucket}"));
    Ok(())
}

/// Integration tests against a real S3-compatible server. They are ignored by
/// default and work under a unique prefix of an existing bucket, which they
/// leave as they found it:
///
/// ```sh
/// CUBETA_TEST_PROFILE=name CUBETA_TEST_BUCKET=bucket cargo test -- --ignored
/// ```
///
/// Instead of a profile, CUBETA_TEST_KEY and CUBETA_TEST_SECRET set access
/// keys and CUBETA_TEST_ENDPOINT an S3-compatible endpoint.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_returns_new_lines_and_drops_old_ones() {
        let log = Log::default();
        log.info("one");
        log.error("two");
        let (first, lines) = log.since(0);
        assert_eq!(first, 0);
        assert_eq!(lines.len(), 2);
        assert!(lines[1].level == LogLevel::Error);
        assert!(log.since(2).1.is_empty());

        for n in 0..LOG_LIMIT {
            log.info(format!("line {n}"));
        }
        // Two lines over the limit: the first two went.
        let (first, lines) = log.since(0);
        assert_eq!(first, 2);
        assert_eq!(lines.len(), LOG_LIMIT);
        assert_eq!(lines[0].text, "line 0");
        let (first, lines) = log.since(LOG_LIMIT as u64 + 1);
        assert_eq!(first, LOG_LIMIT as u64 + 1);
        assert_eq!(lines[0].text, format!("line {}", LOG_LIMIT - 1));
    }

    fn test_connection() -> Connection {
        let var = |name: &str| std::env::var(name).ok();
        let credentials = match var("CUBETA_TEST_PROFILE") {
            Some(profile) => Credentials::Profile { profile },
            None => Credentials::Keys {
                access_key_id: var("CUBETA_TEST_KEY")
                    .expect("set CUBETA_TEST_PROFILE or CUBETA_TEST_KEY"),
                secret_access_key: var("CUBETA_TEST_SECRET").expect("set CUBETA_TEST_SECRET"),
            },
        };
        Connection {
            id: "test".into(),
            name: "test".into(),
            credentials,
            region: var("CUBETA_TEST_REGION"),
            endpoint: var("CUBETA_TEST_ENDPOINT"),
            bucket: var("CUBETA_TEST_BUCKET"),
            history: Vec::new(),
        }
    }

    #[tokio::test]
    #[ignore]
    async fn transfers_round_trip() {
        let conn = test_connection();
        let bucket = conn.bucket.clone().expect("set CUBETA_TEST_BUCKET");
        let base = client(&conn).await;
        let client = bucket_client(&base, &conn, &bucket).await;
        let root = format!("cubeta-test-{}/", std::process::id());
        let key = |path: &str| format!("{root}{path}");

        let dir = std::env::temp_dir().join(root.trim_end_matches('/'));
        std::fs::create_dir_all(&dir).unwrap();

        // 20 MiB + a bit: three multipart parts.
        let data: Vec<u8> = (0..20 * 1024 * 1024 + 123)
            .map(|i| (i % 251) as u8)
            .collect();
        let source = dir.join("big.bin");
        std::fs::write(&source, &data).unwrap();
        let progress = Progress::default();
        upload(
            client.clone(),
            bucket.clone(),
            key("folder/big.bin"),
            source.clone(),
            UploadOptions::default(),
            progress.clone(),
            Partial::default(),
        )
        .await
        .unwrap();
        assert_eq!(progress.done(), data.len() as u64);
        assert_eq!(progress.total(), data.len() as u64);

        // A small file goes through a single PUT.
        let small = dir.join("small.txt");
        std::fs::write(&small, b"hola").unwrap();
        upload(
            client.clone(),
            bucket.clone(),
            key("folder/sub/small.txt"),
            small,
            UploadOptions {
                content_type: Some("text/plain".into()),
                ..Default::default()
            },
            Progress::default(),
            Partial::default(),
        )
        .await
        .unwrap();
        let head = client
            .head_object()
            .bucket(&bucket)
            .key(key("folder/sub/small.txt"))
            .send()
            .await
            .unwrap();
        assert_eq!(head.content_type(), Some("text/plain"));

        let entries = list(&client, &bucket, &key("folder/")).await.unwrap();
        let mut names: Vec<_> = entries
            .iter()
            .map(|e| (e.name.as_str(), e.kind.clone()))
            .collect();
        names.sort_by_key(|(name, _)| *name);
        assert_eq!(
            names,
            [("big.bin", EntryKind::File), ("sub", EntryKind::Dir)]
        );

        let dest = dir.join("downloaded.bin");
        let progress = Progress::default();
        download(
            client.clone(),
            bucket.clone(),
            key("folder/big.bin"),
            dest.clone(),
            false,
            progress.clone(),
            Partial::default(),
        )
        .await
        .unwrap();
        assert!(
            std::fs::read(&dest).unwrap() == data,
            "downloaded data differs"
        );
        assert_eq!(progress.done(), data.len() as u64);

        // A cancelled download leaves nothing behind.
        let cancelled = Progress::default();
        cancelled.cancel();
        let dest2 = dir.join("cancelled.bin");
        let partial = Partial::default();
        let result = download(
            client.clone(),
            bucket.clone(),
            key("folder/big.bin"),
            dest2.clone(),
            false,
            cancelled,
            partial.clone(),
        )
        .await;
        assert!(result.is_err());
        assert!(!dest2.exists());
        assert!(partial.is_resumable());
        partial.discard(client.clone()).await;
        assert!(!dir.join("cancelled.bin.part").exists());

        // A cancelled multipart upload, once discarded, is aborted and
        // creates no object.
        let partial = Partial::default();
        let cancelled = Progress::default();
        cancelled.cancel();
        let result = upload(
            client.clone(),
            bucket.clone(),
            key("folder/never.bin"),
            source.clone(),
            UploadOptions::default(),
            cancelled,
            partial.clone(),
        )
        .await;
        assert!(result.is_err());
        assert!(partial.is_resumable());
        partial.discard(client.clone()).await;
        let uploads = client
            .list_multipart_uploads()
            .bucket(&bucket)
            .prefix(&root)
            .send()
            .await
            .unwrap();
        assert!(uploads.uploads().is_empty(), "multipart upload left behind");

        // An upload stopped after its first part goes on from there, and a
        // download stopped half way too.
        let partial = Partial::default();
        let progress = Progress::default();
        let stopped = tokio::spawn(upload(
            client.clone(),
            bucket.clone(),
            key("resumed.bin"),
            source.clone(),
            UploadOptions::default(),
            progress.clone(),
            partial.clone(),
        ));
        while progress.done() == 0 {
            tokio::task::yield_now().await;
        }
        progress.cancel();
        assert!(stopped.await.unwrap().is_err());
        assert!(partial.is_resumable());
        let progress = Progress::default();
        upload(
            client.clone(),
            bucket.clone(),
            key("resumed.bin"),
            source.clone(),
            UploadOptions::default(),
            progress.clone(),
            partial.clone(),
        )
        .await
        .unwrap();
        assert!(!partial.is_resumable());
        assert_eq!(progress.done(), data.len() as u64);

        let dest3 = dir.join("resumed.bin");
        let progress = Progress::default();
        let stopped = tokio::spawn(download(
            client.clone(),
            bucket.clone(),
            key("resumed.bin"),
            dest3.clone(),
            false,
            progress.clone(),
            partial.clone(),
        ));
        while progress.done() < 1024 * 1024 {
            tokio::task::yield_now().await;
        }
        progress.cancel();
        assert!(stopped.await.unwrap().is_err());
        assert!(partial.is_resumable());
        let kept = std::fs::metadata(dir.join("resumed.bin.part"))
            .unwrap()
            .len();
        assert!(kept > 0);
        let progress = Progress::default();
        download(
            client.clone(),
            bucket.clone(),
            key("resumed.bin"),
            dest3.clone(),
            false,
            progress.clone(),
            partial.clone(),
        )
        .await
        .unwrap();
        assert!(
            std::fs::read(&dest3).unwrap() == data,
            "resumed download differs"
        );
        assert!(!dir.join("resumed.bin.part").exists());
        delete_keys(
            client.clone(),
            bucket.clone(),
            vec![key("resumed.bin")],
            Progress::default(),
        )
        .await
        .unwrap();

        // Resuming a partial download appends only what is missing.
        let partial = dir.join("partial.bin");
        std::fs::write(&partial, &data[..5 * 1024 * 1024]).unwrap();
        let progress = Progress::default();
        download(
            client.clone(),
            bucket.clone(),
            key("folder/big.bin"),
            partial.clone(),
            true,
            progress.clone(),
            Partial::default(),
        )
        .await
        .unwrap();
        assert!(
            std::fs::read(&partial).unwrap() == data,
            "resumed data differs"
        );

        // Recursive listing sees nested objects with their sizes.
        let mut objects: Vec<(String, u64)> = list_objects(&client, &bucket, &key("folder/"))
            .await
            .unwrap()
            .into_iter()
            .map(|o| (o.key, o.size))
            .collect();
        objects.sort();
        assert_eq!(
            objects,
            [
                (key("folder/big.bin"), data.len() as u64),
                (key("folder/sub/small.txt"), 4)
            ]
        );

        // New folders show up as folders.
        create_folder(client.clone(), bucket.clone(), key("folder/empty/"))
            .await
            .unwrap();
        let entries = list(&client, &bucket, &key("folder/")).await.unwrap();
        assert!(
            entries
                .iter()
                .any(|e| e.name == "empty" && e.kind == EntryKind::Dir)
        );

        // Renaming copies to the new key and removes the old one, also with
        // characters that need encoding in CopySource.
        let progress = Progress::default();
        rename_keys(
            client.clone(),
            bucket.clone(),
            vec![(
                key("folder/sub/small.txt"),
                key("folder/sub/ñandú & co+1.txt"),
            )],
            progress.clone(),
        )
        .await
        .unwrap();
        let keys = list_keys(client.clone(), bucket.clone(), key("folder/sub/"))
            .await
            .unwrap();
        assert_eq!(keys, [key("folder/sub/ñandú & co+1.txt")]);

        // Deleting the folder removes everything under it.
        let keys = list_keys(client.clone(), bucket.clone(), key("folder/"))
            .await
            .unwrap();
        assert_eq!(keys.len(), 3);
        let progress = Progress::default();
        delete_keys(client.clone(), bucket.clone(), keys, progress.clone())
            .await
            .unwrap();
        assert_eq!(progress.done(), 3);
        assert!(
            list_keys(client.clone(), bucket.clone(), root.clone())
                .await
                .unwrap()
                .is_empty()
        );

        // A single file goes through DeleteObject.
        upload(
            client.clone(),
            bucket.clone(),
            key("one.txt"),
            dir.join("downloaded.bin"),
            UploadOptions::default(),
            Progress::default(),
            Partial::default(),
        )
        .await
        .unwrap();
        delete_keys(
            client.clone(),
            bucket.clone(),
            vec![key("one.txt")],
            Progress::default(),
        )
        .await
        .unwrap();
        assert!(
            list_keys(client.clone(), bucket.clone(), root.clone())
                .await
                .unwrap()
                .is_empty()
        );

        // Upload options reach the object, with a single PUT and with a
        // multipart upload.
        let options = UploadOptions {
            acl: Some("bucket-owner-full-control".into()),
            storage_class: Some("STANDARD_IA".into()),
            encryption: Encryption::S3,
            content_type: Some("application/x-cubeta".into()),
            cache_control: Some("max-age=60".into()),
            content_disposition: Some("attachment; filename=\"x.bin\"".into()),
            metadata: vec![("origin".into(), "cubeta test".into())],
            tags: vec![
                ("project".into(), "cubeta".into()),
                ("note".into(), "a+b=c ñ/@:".into()),
            ],
        };
        let medium = dir.join("medium.bin");
        std::fs::write(&medium, &data[..9 * 1024 * 1024]).unwrap();
        for (name, path) in [
            ("opt-small.txt", dir.join("small.txt")),
            ("opt-multi.bin", medium),
        ] {
            upload(
                client.clone(),
                bucket.clone(),
                key(name),
                path,
                options.clone(),
                Progress::default(),
                Partial::default(),
            )
            .await
            .unwrap();
            let head = client
                .head_object()
                .bucket(&bucket)
                .key(key(name))
                .send()
                .await
                .unwrap();
            assert_eq!(head.content_type(), Some("application/x-cubeta"), "{name}");
            assert_eq!(head.cache_control(), Some("max-age=60"), "{name}");
            assert_eq!(
                head.content_disposition(),
                Some("attachment; filename=\"x.bin\""),
                "{name}"
            );
            assert_eq!(
                head.storage_class(),
                Some(&StorageClass::StandardIa),
                "{name}"
            );
            assert_eq!(
                head.server_side_encryption(),
                Some(&ServerSideEncryption::Aes256),
                "{name}"
            );
            assert_eq!(
                head.metadata()
                    .and_then(|m| m.get("origin"))
                    .map(String::as_str),
                Some("cubeta test"),
                "{name}"
            );
            let tagging = client
                .get_object_tagging()
                .bucket(&bucket)
                .key(key(name))
                .send()
                .await
                .unwrap();
            let mut tags: Vec<(String, String)> = tagging
                .tag_set()
                .iter()
                .map(|t| (t.key().to_string(), t.value().to_string()))
                .collect();
            tags.sort();
            assert_eq!(
                tags,
                [
                    ("note".to_string(), "a+b=c ñ/@:".to_string()),
                    ("project".to_string(), "cubeta".to_string())
                ],
                "{name}"
            );
        }
        delete_keys(
            client.clone(),
            bucket.clone(),
            vec![key("opt-small.txt"), key("opt-multi.bin")],
            Progress::default(),
        )
        .await
        .unwrap();

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
