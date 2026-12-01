//! Bounded PDF metadata and text extraction backed by `poppler-utils`
//! (`pdfinfo` and `pdftotext`).
//!
//! Files are opened once through [`Files::open`] (which enforces path
//! containment and checks file type and size via `fstat` on the opened
//! descriptor). After checking the `%PDF-` header on that descriptor and
//! rewinding it, the descriptor is passed directly to Poppler on `stdin`
//! (`-`), so Poppler never reopens a mutable pathname and cannot leak host
//! scratch paths in diagnostics.
//!
//! Process-wide concurrency is bounded by [`MAX_CONCURRENT_PDF_PROCS`], output
//! memory is charged against [`Files::acquire_buffer`], and each child runs
//! with a clean environment, `kill_on_drop(true)`, a wall-clock timeout,
//! deadlock-free capped stdout/stderr readers, and Unix resource limits.

use std::{
    ffi::OsString,
    io::SeekFrom,
    process::Stdio,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use eyre::{Result, WrapErr, bail};
use serde::Serialize;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncSeekExt},
    process::Command,
    sync::Semaphore,
    task::JoinHandle,
};

use crate::{
    engine::MAX_FETCH_BYTES,
    files::{FileInfo, Files},
};

/// Default per-invocation wall-clock cap for `pdfinfo` / `pdftotext`.
pub const MAX_PDF_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum concurrent Poppler subprocesses per `centaur-codemode` process.
const MAX_CONCURRENT_PDF_PROCS: usize = 4;
/// Maximum extracted text size returned to a connector realm.
const MAX_TEXT_OUTPUT_BYTES: usize = MAX_FETCH_BYTES;
/// Maximum `pdfinfo` output size (1 MiB is orders of magnitude above normal).
const MAX_INFO_OUTPUT_BYTES: usize = 1024 * 1024;
/// Maximum stderr bytes retained for error diagnostics (excess is drained and discarded).
const MAX_STDERR_BYTES: usize = 8 * 1024;
/// Virtual address space cap (512 MiB) for Poppler child processes on Linux.
#[cfg(target_os = "linux")]
const CHILD_RLIMIT_AS_BYTES: libc::rlim_t = 512 * 1024 * 1024;
/// Open file descriptor cap for Poppler child processes on Unix.
#[cfg(unix)]
const CHILD_RLIMIT_NOFILE: libc::rlim_t = 128;

fn pdf_semaphore() -> &'static Arc<Semaphore> {
    static SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(Semaphore::new(MAX_CONCURRENT_PDF_PROCS)))
}

/// Metadata extracted from a PDF via `pdfinfo`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PdfInfo {
    pub path: String,
    pub bytes: u64,
    pub pages: u32,
    pub encrypted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keywords: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub creator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub producer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub creation_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mod_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pdf_version: Option<String>,
}

/// Options for [`extract_text`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExtractOptions {
    pub first_page: Option<u32>,
    pub last_page: Option<u32>,
    pub layout: bool,
}

/// Extracted plain text from a PDF via `pdftotext`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PdfText {
    pub path: String,
    pub bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_page: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_page: Option<u32>,
    pub text: String,
}

/// Read PDF metadata using `pdfinfo`.
pub async fn info(files: &Files, path: &str, timeout: Duration) -> Result<(FileInfo, PdfInfo)> {
    info_with("pdfinfo", files, path, timeout).await
}

/// Extract plain text from a PDF using `pdftotext`.
pub async fn extract_text(
    files: &Files,
    path: &str,
    options: ExtractOptions,
    timeout: Duration,
) -> Result<(FileInfo, PdfText)> {
    extract_text_with("pdftotext", files, path, options, timeout).await
}

async fn info_with(
    program: &str,
    files: &Files,
    path: &str,
    timeout: Duration,
) -> Result<(FileInfo, PdfInfo)> {
    let (file_info, std_file) = open_validated_pdf(files, path).await?;
    let args = vec![OsString::from("-isodates"), OsString::from("-")];
    let stdout = run_with_budgets(
        program,
        &args,
        std_file,
        files,
        timeout,
        MAX_INFO_OUTPUT_BYTES,
    )
    .await?;
    let raw = String::from_utf8_lossy(&stdout);
    let parsed = parse_pdfinfo(&raw, &file_info)?;
    Ok((file_info, parsed))
}

async fn extract_text_with(
    program: &str,
    files: &Files,
    path: &str,
    options: ExtractOptions,
    timeout: Duration,
) -> Result<(FileInfo, PdfText)> {
    validate_options(options)?;
    let (file_info, std_file) = open_validated_pdf(files, path).await?;

    let mut args = vec![OsString::from("-enc"), OsString::from("UTF-8")];
    if options.layout {
        args.push(OsString::from("-layout"));
    }
    if let Some(first) = options.first_page {
        args.push(OsString::from("-f"));
        args.push(OsString::from(first.to_string()));
    }
    if let Some(last) = options.last_page {
        args.push(OsString::from("-l"));
        args.push(OsString::from(last.to_string()));
    }
    args.push(OsString::from("-"));
    args.push(OsString::from("-"));

    let stdout = run_with_budgets(
        program,
        &args,
        std_file,
        files,
        timeout,
        MAX_TEXT_OUTPUT_BYTES,
    )
    .await?;
    let mut text = String::from_utf8_lossy(&stdout).into_owned();
    if text.contains("\r\n") {
        text = text.replace("\r\n", "\n");
    }
    if text.ends_with('\x0c') {
        text.pop();
    }

    let result = PdfText {
        path: file_info.path.display().to_string(),
        bytes: file_info.bytes,
        first_page: options.first_page,
        last_page: options.last_page,
        text,
    };
    Ok((file_info, result))
}

fn validate_options(options: ExtractOptions) -> Result<()> {
    if matches!(options.first_page, Some(0)) {
        bail!("first_page must be >= 1");
    }
    if matches!(options.last_page, Some(0)) {
        bail!("last_page must be >= 1");
    }
    if let (Some(first), Some(last)) = (options.first_page, options.last_page)
        && first > last
    {
        bail!("first_page ({first}) must be <= last_page ({last})");
    }
    Ok(())
}

/// Open the file once inside the files root, verify `%PDF-` within the first
/// 1024 bytes (PDF spec §7.5.2), rewind to offset 0, and return the `std::fs::File`
/// ready to attach directly to child `stdin`.
async fn open_validated_pdf(files: &Files, path: &str) -> Result<(FileInfo, std::fs::File)> {
    let (file_info, mut file) = files.open(path).await?;
    let mut header = [0u8; 1024];
    let n = file
        .read(&mut header)
        .await
        .wrap_err("reading PDF header")?;
    if !header[..n].windows(5).any(|w| w == b"%PDF-") {
        bail!("file does not appear to be a PDF (missing %PDF- header)");
    }
    file.seek(SeekFrom::Start(0))
        .await
        .wrap_err("rewinding PDF file")?;
    Ok((file_info, file.into_std().await))
}

async fn run_with_budgets(
    program: &str,
    args: &[OsString],
    input: std::fs::File,
    files: &Files,
    timeout: Duration,
    max_stdout: usize,
) -> Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;

    let remaining = deadline.saturating_duration_since(Instant::now());
    let _proc_permit = tokio::time::timeout(remaining, pdf_semaphore().clone().acquire_owned())
        .await
        .map_err(|_| eyre::eyre!("{program} timed out waiting for a PDF worker slot"))?
        .map_err(|_| eyre::eyre!("PDF worker semaphore closed"))?;

    let remaining = deadline.saturating_duration_since(Instant::now());
    let _buf_permit = tokio::time::timeout(remaining, files.acquire_buffer(max_stdout))
        .await
        .map_err(|_| eyre::eyre!("{program} timed out waiting for buffer budget"))??;

    let remaining = deadline.saturating_duration_since(Instant::now());
    run_bounded(program, args, input, remaining, max_stdout).await
}

struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn run_bounded(
    program: &str,
    args: &[OsString],
    input: std::fs::File,
    timeout: Duration,
    max_stdout: usize,
) -> Result<Vec<u8>> {
    if timeout.is_zero() {
        bail!("{program} timed out");
    }

    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir("/")
        .stdin(Stdio::from(input))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(unix)]
    {
        let cpu_secs = timeout.as_secs().max(1) as libc::rlim_t;
        unsafe {
            command.pre_exec(move || {
                #[cfg(target_os = "linux")]
                set_rlimit_best_effort(libc::RLIMIT_AS, CHILD_RLIMIT_AS_BYTES)?;
                set_rlimit_best_effort(libc::RLIMIT_CPU, cpu_secs)?;
                set_rlimit_best_effort(libc::RLIMIT_FSIZE, 0)?;
                set_rlimit_best_effort(libc::RLIMIT_NOFILE, CHILD_RLIMIT_NOFILE)?;
                Ok(())
            });
        }
    }

    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            eyre::eyre!("{program} is not installed (install poppler-utils)")
        } else {
            eyre::eyre!("spawning {program}: {error}")
        }
    })?;

    let mut stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| eyre::eyre!("{program} stdout unavailable"))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| eyre::eyre!("{program} stderr unavailable"))?;

    let work = async {
        // Drain stderr continuously to EOF so Poppler can never block on a full
        // stderr pipe, while keeping at most `MAX_STDERR_BYTES` in memory.
        let mut stderr_task =
            AbortOnDrop(tokio::spawn(drain_capped(stderr_pipe, MAX_STDERR_BYTES)));

        let Some(stdout) = read_capped(&mut stdout_pipe, max_stdout)
            .await
            .wrap_err_with(|| format!("reading {program} stdout"))?
        else {
            let _ = child.kill().await;
            let _ = child.wait().await;
            bail!(
                "{program} output exceeds the {max_stdout}-byte limit; pass first_page and last_page to extract a smaller range"
            );
        };

        let status = child
            .wait()
            .await
            .wrap_err_with(|| format!("waiting for {program}"))?;
        let stderr = match (&mut stderr_task.0).await {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(error)) => {
                return Err(error).wrap_err_with(|| format!("reading {program} stderr"));
            }
            Err(_) => Vec::new(),
        };

        if !status.success() {
            let detail = String::from_utf8_lossy(&stderr);
            let detail = detail.trim();
            if detail.is_empty() {
                bail!("{program} exited with status {status}");
            }
            let snippet: String = detail.chars().take(500).collect();
            bail!("{program} failed: {snippet}");
        }
        Ok(stdout)
    };

    tokio::time::timeout(timeout, work)
        .await
        .map_err(|_| eyre::eyre!("{program} timed out after {}s", timeout.as_secs()))?
}

#[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "uclibc")))]
type RlimitResource = libc::__rlimit_resource_t;
#[cfg(all(
    unix,
    not(all(target_os = "linux", any(target_env = "gnu", target_env = "uclibc")))
))]
type RlimitResource = libc::c_int;

#[cfg(unix)]
fn set_rlimit_best_effort(resource: RlimitResource, value: libc::rlim_t) -> std::io::Result<()> {
    let limit = libc::rlimit {
        rlim_cur: value,
        rlim_max: value,
    };
    let rc = unsafe { libc::setrlimit(resource, &limit) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EPERM) {
            return Err(err);
        }
    }
    Ok(())
}

/// Read up to `max_bytes` from `reader`. Returns `Ok(None)` immediately if more
/// than `max_bytes` are produced, so the caller can kill the child right away.
async fn read_capped<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            return Ok(Some(out));
        }
        if out.len().saturating_add(n) > max_bytes {
            return Ok(None);
        }
        out.extend_from_slice(&chunk[..n]);
    }
}

/// Drain `reader` to EOF, keeping at most `keep_bytes` in memory.
async fn drain_capped<R: AsyncRead + Unpin>(
    mut reader: R,
    keep_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            return Ok(kept);
        }
        if kept.len() < keep_bytes {
            let take = (keep_bytes - kept.len()).min(n);
            kept.extend_from_slice(&chunk[..take]);
        }
    }
}

fn parse_pdfinfo(output: &str, file_info: &FileInfo) -> Result<PdfInfo> {
    let mut pages: Option<u32> = None;
    let mut encrypted = false;
    let mut title = None;
    let mut author = None;
    let mut subject = None;
    let mut keywords = None;
    let mut creator = None;
    let mut producer = None;
    let mut creation_date = None;
    let mut mod_date = None;
    let mut page_size = None;
    let mut pdf_version = None;

    for line in output.lines() {
        let Some((key, raw_value)) = line.split_once(':') else {
            continue;
        };
        let value = raw_value.trim();
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "Title" => {
                title.get_or_insert_with(|| value.to_owned());
            }
            "Author" => {
                author.get_or_insert_with(|| value.to_owned());
            }
            "Subject" => {
                subject.get_or_insert_with(|| value.to_owned());
            }
            "Keywords" => {
                keywords.get_or_insert_with(|| value.to_owned());
            }
            "Creator" => {
                creator.get_or_insert_with(|| value.to_owned());
            }
            "Producer" => {
                producer.get_or_insert_with(|| value.to_owned());
            }
            "CreationDate" => {
                creation_date.get_or_insert_with(|| value.to_owned());
            }
            "ModDate" => {
                mod_date.get_or_insert_with(|| value.to_owned());
            }
            "Page size" => {
                page_size.get_or_insert_with(|| value.to_owned());
            }
            "PDF version" => {
                pdf_version.get_or_insert_with(|| value.to_owned());
            }
            "Pages" => {
                // Poppler emits `Pages` after metadata fields; ignore any
                // non-numeric spoofed line injected via a multiline metadata value.
                if let Ok(n) = value.parse::<u32>() {
                    pages = Some(n);
                }
            }
            "Encrypted" => {
                encrypted = !value.eq_ignore_ascii_case("no");
            }
            _ => {}
        }
    }

    let pages = pages.ok_or_else(|| eyre::eyre!("pdfinfo output missing Pages field"))?;
    Ok(PdfInfo {
        path: file_info.path.display().to_string(),
        bytes: file_info.bytes,
        pages,
        encrypted,
        title,
        author,
        subject,
        keywords,
        creator,
        producer,
        creation_date,
        mod_date,
        page_size,
        pdf_version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn parses_standard_pdfinfo_output() {
        let sample = "\
Title:          Annual Report 2025
Subject:        Financials
Keywords:       finance, report
Author:         Jane Doe
Creator:        LaTeX
Producer:       pdfTeX
CreationDate:   2025-03-01T12:00:00Z
ModDate:        2025-03-02T14:30:00Z
Pages:          42
Encrypted:      no
Page size:      612 x 792 pts (letter)
PDF version:    1.7
";
        let fi = FileInfo {
            path: PathBuf::from("report.pdf"),
            bytes: 1234,
        };
        let parsed = parse_pdfinfo(sample, &fi).unwrap();
        assert_eq!(parsed.pages, 42);
        assert!(!parsed.encrypted);
        assert_eq!(parsed.title.as_deref(), Some("Annual Report 2025"));
        assert_eq!(parsed.author.as_deref(), Some("Jane Doe"));
        assert_eq!(
            parsed.creation_date.as_deref(),
            Some("2025-03-01T12:00:00Z")
        );
        assert_eq!(parsed.pdf_version.as_deref(), Some("1.7"));
        assert_eq!(parsed.bytes, 1234);
    }

    #[test]
    fn parses_encrypted_pdfinfo_output() {
        let sample = "Pages: 3\nEncrypted: yes (print:yes copy:no)\nTitle:\n";
        let fi = FileInfo {
            path: PathBuf::from("locked.pdf"),
            bytes: 500,
        };
        let parsed = parse_pdfinfo(sample, &fi).unwrap();
        assert_eq!(parsed.pages, 3);
        assert!(parsed.encrypted);
        assert_eq!(parsed.title, None);
    }

    #[test]
    fn ignores_injected_pages_line_in_metadata() {
        let sample = "Title: Benign\nPages: not-a-number\nPages: 7\nEncrypted: no\n";
        let fi = FileInfo {
            path: PathBuf::from("craft.pdf"),
            bytes: 256,
        };
        let parsed = parse_pdfinfo(sample, &fi).unwrap();
        assert_eq!(parsed.title.as_deref(), Some("Benign"));
        assert_eq!(parsed.pages, 7);
    }

    #[test]
    fn validates_page_range_options() {
        assert!(
            validate_options(ExtractOptions {
                first_page: Some(0),
                last_page: None,
                layout: false,
            })
            .is_err()
        );
        assert!(
            validate_options(ExtractOptions {
                first_page: Some(5),
                last_page: Some(2),
                layout: false,
            })
            .is_err()
        );
        assert!(
            validate_options(ExtractOptions {
                first_page: Some(2),
                last_page: Some(5),
                layout: true,
            })
            .is_ok()
        );
    }

    #[tokio::test]
    async fn rejects_non_pdf_before_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::new(dir.path()).unwrap();
        files.write("notes.txt", b"hello world").await.unwrap();
        let err = info_with(
            "nonexistent-pdfinfo",
            &files,
            "notes.txt",
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("%PDF-"), "{err:#}");
    }

    #[tokio::test]
    async fn rejects_path_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::new(dir.path()).unwrap();
        let err = info_with(
            "nonexistent-pdfinfo",
            &files,
            "../etc/passwd",
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains(".."), "{err:#}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_bounded_subprocess_over_stdin_and_enforces_limits() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let bin_dir = tempfile::tempdir().unwrap();
        let files = Files::new(dir.path()).unwrap();
        files.write("doc.pdf", b"%PDF-1.4\n%%EOF\n").await.unwrap();

        // Fake pdfinfo reading from stdin and verifying `-isodates -`
        let fake_info = bin_dir.path().join("fake-pdfinfo");
        std::fs::write(
            &fake_info,
            "#!/bin/sh\nread -r first_line\nprintf 'Title: %s (%s)\\nPages: 2\\nEncrypted: no\\n' \"$first_line\" \"$*\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_info, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (fi, parsed) = info_with(
            fake_info.to_str().unwrap(),
            &files,
            "doc.pdf",
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(fi.bytes, 15);
        assert_eq!(parsed.pages, 2);
        assert_eq!(parsed.title.as_deref(), Some("%PDF-1.4 (-isodates -)"));

        // Fake pdftotext verifying flags, stdin FD, and trailing form-feed stripping
        let fake_text = bin_dir.path().join("fake-pdftotext");
        std::fs::write(
            &fake_text,
            "#!/bin/sh\nread -r first_line\nprintf 'stdin:%s args:%s\\r\\npage1\\fpage2\\f' \"$first_line\" \"$*\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_text, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (_, extracted) = extract_text_with(
            fake_text.to_str().unwrap(),
            &files,
            "doc.pdf",
            ExtractOptions {
                first_page: Some(1),
                last_page: Some(2),
                layout: true,
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(extracted.text.contains("stdin:%PDF-1.4"));
        assert!(
            extracted
                .text
                .contains("args:-enc UTF-8 -layout -f 1 -l 2 - -")
        );
        assert!(!extracted.text.contains('\r'));
        assert!(!extracted.text.ends_with('\x0c'));
        assert_eq!(extracted.first_page, Some(1));
        assert_eq!(extracted.last_page, Some(2));

        // Large stderr (> 128 KiB, exceeding Linux pipe buffer) must drain without deadlocking
        let fake_noisy = bin_dir.path().join("fake-noisy");
        std::fs::write(
            &fake_noisy,
            "#!/bin/sh\nhead -c 131072 /dev/zero | tr '\\0' 'E' >&2\nprintf 'ok'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_noisy, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (_, input) = open_validated_pdf(&files, "doc.pdf").await.unwrap();
        let out = run_bounded(
            fake_noisy.to_str().unwrap(),
            &[],
            input,
            Duration::from_secs(5),
            1024,
        )
        .await
        .unwrap();
        assert_eq!(out, b"ok");

        // Output bomb (> pipe buffer) must abort immediately instead of hanging until timeout
        let fake_bomb = bin_dir.path().join("fake-bomb");
        std::fs::write(
            &fake_bomb,
            "#!/bin/sh\nhead -c 262144 /dev/zero | tr '\\0' 'A'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_bomb, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (_, input) = open_validated_pdf(&files, "doc.pdf").await.unwrap();
        let started = Instant::now();
        let err = run_bounded(
            fake_bomb.to_str().unwrap(),
            &[],
            input,
            Duration::from_secs(10),
            64,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("exceeds the 64-byte limit"),
            "{err:#}"
        );
        assert!(started.elapsed() < Duration::from_secs(3));

        // Timeout enforcement
        let fake_slow = bin_dir.path().join("fake-slow");
        std::fs::write(&fake_slow, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&fake_slow, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (_, input) = open_validated_pdf(&files, "doc.pdf").await.unwrap();
        let err = run_bounded(
            fake_slow.to_str().unwrap(),
            &[],
            input,
            Duration::from_millis(150),
            1024,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err:#}");
    }
}
