//! Bounded PDF metadata and text extraction backed by `poppler-utils`
//! (`pdfinfo` and `pdftotext`).
//!
//! Files are resolved through [`Files::resolve_existing`] so path containment
//! and size limits hold before any subprocess is spawned. Each child process
//! runs with `stdin(null)`, `kill_on_drop(true)`, a wall-clock timeout, bounded
//! stdout/stderr reads, and an address-space `RLIMIT_AS` cap on Unix so a
//! malformed PDF cannot OOM a shared `serve-executor` pod.

use std::{
    ffi::OsString,
    path::Path,
    process::Stdio,
    time::Duration,
};

use eyre::{Result, WrapErr, bail};
use serde::Serialize;
use tokio::{io::AsyncReadExt, process::Command};

use crate::{
    engine::MAX_FETCH_BYTES,
    files::{FileInfo, Files},
};

/// Default per-invocation wall-clock cap for `pdfinfo` / `pdftotext`.
pub const MAX_PDF_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum extracted text size returned to a connector realm.
const MAX_OUTPUT_BYTES: usize = MAX_FETCH_BYTES;
/// Maximum stderr bytes captured for error diagnostics.
const MAX_STDERR_BYTES: usize = 8 * 1024;
/// Virtual address space cap (512 MiB) for poppler child processes on Unix.
#[cfg(unix)]
const CHILD_RLIMIT_AS_BYTES: libc::rlim_t = 512 * 1024 * 1024;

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
    let (file_info, full) = files.resolve_existing(path).await?;
    verify_pdf_header(&full).await?;
    let args = vec![OsString::from("-isodates"), full.into_os_string()];
    let stdout = run_bounded(program, &args, timeout, MAX_OUTPUT_BYTES).await?;
    let raw = String::from_utf8(stdout).wrap_err("pdfinfo output is not valid UTF-8")?;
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
    let (file_info, full) = files.resolve_existing(path).await?;
    verify_pdf_header(&full).await?;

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
    args.push(full.into_os_string());
    args.push(OsString::from("-"));

    let stdout = run_bounded(program, &args, timeout, MAX_OUTPUT_BYTES).await?;
    let mut text = String::from_utf8(stdout).wrap_err("pdftotext output is not valid UTF-8")?;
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

/// PDF spec §7.5.2 allows `%PDF-` anywhere within the first 1024 bytes.
async fn verify_pdf_header(path: &Path) -> Result<()> {
    let mut file = tokio::fs::File::open(path)
        .await
        .wrap_err("opening PDF file")?;
    let mut header = [0u8; 1024];
    let n = file.read(&mut header).await.wrap_err("reading PDF header")?;
    if !header[..n].windows(5).any(|w| w == b"%PDF-") {
        bail!("file does not appear to be a PDF (missing %PDF- header)");
    }
    Ok(())
}

async fn run_bounded(
    program: &str,
    args: &[OsString],
    timeout: Duration,
    max_stdout: usize,
) -> Result<Vec<u8>> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(unix)]
    unsafe {
        command.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: CHILD_RLIMIT_AS_BYTES,
                rlim_max: CHILD_RLIMIT_AS_BYTES,
            };
            // Best-effort cap: ignore EPERM if an outer container already set a lower hard limit.
            let rc = libc::setrlimit(libc::RLIMIT_AS, &limit);
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EPERM) {
                    return Err(err);
                }
            }
            Ok(())
        });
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
    let mut stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| eyre::eyre!("{program} stderr unavailable"))?;

    let work = async {
        let read_stdout = async {
            let mut buf = Vec::new();
            (&mut stdout_pipe)
                .take((max_stdout + 1) as u64)
                .read_to_end(&mut buf)
                .await
                .wrap_err_with(|| format!("reading {program} stdout"))?;
            Ok::<_, eyre::Report>(buf)
        };
        let read_stderr = async {
            let mut buf = Vec::new();
            (&mut stderr_pipe)
                .take(MAX_STDERR_BYTES as u64)
                .read_to_end(&mut buf)
                .await
                .wrap_err_with(|| format!("reading {program} stderr"))?;
            Ok::<_, eyre::Report>(buf)
        };

        let (stdout, stderr) = tokio::try_join!(read_stdout, read_stderr)?;
        if stdout.len() > max_stdout {
            let _ = child.kill().await;
            bail!(
                "{program} output exceeds the {max_stdout}-byte limit; pass first_page and last_page to extract a smaller range"
            );
        }
        let status = child
            .wait()
            .await
            .wrap_err_with(|| format!("waiting for {program}"))?;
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
            "Title" => title = Some(value.to_owned()),
            "Author" => author = Some(value.to_owned()),
            "Subject" => subject = Some(value.to_owned()),
            "Keywords" => keywords = Some(value.to_owned()),
            "Creator" => creator = Some(value.to_owned()),
            "Producer" => producer = Some(value.to_owned()),
            "CreationDate" => creation_date = Some(value.to_owned()),
            "ModDate" => mod_date = Some(value.to_owned()),
            "Page size" => page_size = Some(value.to_owned()),
            "PDF version" => pdf_version = Some(value.to_owned()),
            "Pages" => {
                pages = Some(
                    value
                        .parse::<u32>()
                        .wrap_err_with(|| format!("invalid page count in pdfinfo: {value:?}"))?,
                );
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
        assert_eq!(parsed.creation_date.as_deref(), Some("2025-03-01T12:00:00Z"));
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
    fn validates_page_range_options() {
        assert!(validate_options(ExtractOptions {
            first_page: Some(0),
            last_page: None,
            layout: false,
        })
        .is_err());
        assert!(validate_options(ExtractOptions {
            first_page: Some(5),
            last_page: Some(2),
            layout: false,
        })
        .is_err());
        assert!(validate_options(ExtractOptions {
            first_page: Some(2),
            last_page: Some(5),
            layout: true,
        })
        .is_ok());
    }

    #[tokio::test]
    async fn rejects_non_pdf_before_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::new(dir.path()).unwrap();
        files.write("notes.txt", b"hello world").await.unwrap();
        let err = info_with("nonexistent-pdfinfo", &files, "notes.txt", Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("%PDF-"), "{err:#}");
    }

    #[tokio::test]
    async fn rejects_path_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::new(dir.path()).unwrap();
        let err = info_with("nonexistent-pdfinfo", &files, "../etc/passwd", Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(err.to_string().contains(".."), "{err:#}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_bounded_subprocess_and_enforces_limits() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let bin_dir = tempfile::tempdir().unwrap();
        let files = Files::new(dir.path()).unwrap();
        files.write("doc.pdf", b"%PDF-1.4\n%%EOF\n").await.unwrap();

        // Fake pdfinfo
        let fake_info = bin_dir.path().join("fake-pdfinfo");
        std::fs::write(
            &fake_info,
            "#!/bin/sh\nprintf 'Title: Demo\\nPages: 2\\nEncrypted: no\\n'\n",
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
        assert_eq!(parsed.title.as_deref(), Some("Demo"));

        // Fake pdftotext verifying flags and trailing form-feed stripping
        let fake_text = bin_dir.path().join("fake-pdftotext");
        std::fs::write(
            &fake_text,
            "#!/bin/sh\nprintf 'args:%s\\r\\npage1\\fpage2\\f' \"$*\"\n",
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
        assert!(extracted.text.contains("-enc UTF-8 -layout -f 1 -l 2"));
        assert!(!extracted.text.contains('\r'));
        assert!(!extracted.text.ends_with('\x0c'));
        assert_eq!(extracted.first_page, Some(1));
        assert_eq!(extracted.last_page, Some(2));

        // Output size cap enforcement
        let fake_bomb = bin_dir.path().join("fake-bomb");
        std::fs::write(&fake_bomb, "#!/bin/sh\nprintf '0123456789abcdef'\n").unwrap();
        std::fs::set_permissions(&fake_bomb, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = run_bounded(
            fake_bomb.to_str().unwrap(),
            &[],
            Duration::from_secs(5),
            8,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("exceeds the 8-byte limit"), "{err:#}");

        // Timeout enforcement
        let fake_slow = bin_dir.path().join("fake-slow");
        std::fs::write(&fake_slow, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&fake_slow, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = run_bounded(
            fake_slow.to_str().unwrap(),
            &[],
            Duration::from_millis(100),
            1024,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err:#}");
    }
}
