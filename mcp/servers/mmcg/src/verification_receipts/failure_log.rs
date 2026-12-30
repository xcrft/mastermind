use super::{interrupted, Context, Receipt, Status};
use crate::bounded_fs::{self, AtomicWriteExpectation, BoundedReadError, ReadControl};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

const STREAM_LIMIT: usize = 32 * 1024;
const FILE_LIMIT: u64 = (2 * STREAM_LIMIT + 256) as u64;
const TRUNCATED: &str = "[earlier output truncated]";

fn log_deadline() -> Instant {
    Instant::now() + crate::git::git_timeout().min(Duration::from_secs(2))
}

fn sensitive(line: &str) -> bool {
    crate::secrets::secret_like(line)
        || line.to_ascii_lowercase().contains("authorization:")
        || line
            .split(['{', ','])
            .any(crate::indexer::secret_like_documentation)
}

fn tail(bytes: &[u8]) -> String {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return "[binary output omitted]".into();
    };
    if text.contains('\0') {
        return "[binary output omitted]".into();
    }
    if text
        .lines()
        .any(|line| line.contains("---") && line.to_ascii_lowercase().contains("private key"))
    {
        return "[private key material omitted]".into();
    }
    let mut remaining = STREAM_LIMIT - TRUNCATED.len();
    let mut lines = Vec::new();
    for line in text.lines().rev() {
        let line = if line.len() > 4096 || line.matches([':', '=']).take(65).count() > 64 {
            "[long or complex line omitted]".into()
        } else if sensitive(line) {
            "[redacted]".into()
        } else {
            crate::terminal::escape(line)
        };
        let Some(left) = remaining.checked_sub(line.len() + 1) else {
            lines.push(TRUNCATED.into());
            break;
        };
        remaining = left;
        lines.push(line);
    }
    lines.reverse();
    lines.join("\n")
}

fn header(receipt: &Receipt) -> String {
    format!(
        "Mastermind verification {} run {}\n",
        receipt.check_id, receipt.run_id
    )
}

fn ignored_path(context: &Context, path: &Path, deadline: Instant) -> Result<String, &'static str> {
    let relative = context
        .root
        .repository_relative(path)
        .map_err(|_| "unsafe path")?;
    if !relative.starts_with(".mastermind") {
        return Err("only available under .mastermind");
    }
    let name = relative.to_str().ok_or("invalid path")?;
    let check = crate::git::run_bounded_git_controlled(
        context.root.canonical_root(),
        &[
            "-c",
            "core.fsmonitor=false",
            "check-ignore",
            "--quiet",
            "--",
            name,
        ],
        None,
        4096,
        Some(deadline),
        Some(&interrupted),
    )
    .map_err(|_| "cannot check Git ignore rules")?;
    if !check.success {
        return Err("Git must ignore the untracked log file");
    }
    Ok(crate::terminal::escape(name))
}

pub(super) fn remove_previous(
    context: &Context,
    previous: &Receipt,
    check_id: &str,
) -> Result<(), &'static str> {
    if previous.status != Status::Failed
        || previous.check_id != check_id
        || previous.binding.repository_identity != context.binding.repository_identity
        || previous.binding.spec_path != context.binding.spec_path
        || !crate::hex::is_lower(&previous.run_id, 32)
    {
        return Ok(());
    }
    let deadline = log_deadline();
    let path = context.directory.join(format!("{check_id}.failure.log"));
    let file = match bounded_fs::read_regular_file_with_capability(
        &context.root,
        &path,
        FILE_LIMIT,
        FILE_LIMIT,
        ReadControl {
            deadline: Some(deadline),
            interrupted: Some(&interrupted),
        },
    ) {
        Ok(file) => file,
        Err(BoundedReadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(())
        }
        Err(_) => return Err("cannot safely inspect previous log"),
    };
    if !file.bytes.starts_with(header(previous).as_bytes()) {
        return Err("existing file does not belong to the previous run");
    }
    if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.nlink() == 1) {
        return Err("previous log is missing or linked");
    }
    ignored_path(context, &path, deadline)?;
    bounded_fs::remove_regular_file_expected_with_capability(&context.root, &path, file.identity)
        .map_err(|_| "cannot safely remove previous log")
}

pub(super) fn write(
    context: &Context,
    receipt: &Receipt,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<String, &'static str> {
    let deadline = log_deadline();
    let path = context
        .directory
        .join(format!("{}.failure.log", receipt.check_id));
    let relative = ignored_path(context, &path, deadline)?;
    let absent = bounded_fs::inspect_absent_path(
        &context.root,
        &path,
        ReadControl {
            deadline: Some(deadline),
            interrupted: Some(&interrupted),
        },
    )
    .map_err(|_| "unsafe path")?
    .ok_or("destination already exists")?;
    let contents = format!(
        "{}[stdout]\n{}\n[stderr]\n{}\n",
        header(receipt),
        tail(stdout),
        tail(stderr)
    );
    bounded_fs::write_atomic_regular_file_expected_with_capability(
        &context.root,
        &path,
        contents.as_bytes(),
        true,
        AtomicWriteExpectation::Missing(absent),
    )
    .map_err(|_| "cannot safely create a private file")?;
    Ok(relative)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_tail_omits_whole_sensitive_lines_and_escapes_terminal_controls() {
        let input = format!(
            "password={}\n{}test failed \x1b[31m\n",
            "a".repeat(40000),
            "ok\n".repeat(12000)
        );
        let result = tail(input.as_bytes());
        assert!(result.len() <= STREAM_LIMIT);
        assert!(result.starts_with(TRUNCATED));
        assert!(result.ends_with("test failed \\u{1b}[31m"));
        assert!(!result.contains("aaaa"));
        let long = format!("token={}\nlast test", "b".repeat(40000));
        assert_eq!(
            tail(long.as_bytes()),
            "[long or complex line omitted]\nlast test"
        );
    }

    #[test]
    fn log_tail_redacts_credentials_in_prefixed_output() {
        for line in [
            "AWS_SECRET_ACCESS_KEY=synthetic-fixture",
            r#"INFO payload: {"user": "alice", "password": "synthetic"}"#,
            "Authorization: Basic synthetic",
            "see https://example:synthetic@example.invalid/",
        ] {
            assert_eq!(tail(line.as_bytes()), "[redacted]");
        }
    }

    #[test]
    fn log_tail_suppresses_binary_and_multiline_key_material() {
        for bytes in [b"raw\0data".as_slice(), b"raw\xffdata"] {
            assert_eq!(tail(bytes), "[binary output omitted]");
        }
        assert_eq!(
            tail(b"-----BEGIN PRIVATE KEY-----\nsynthetic\n-----END PRIVATE KEY-----"),
            "[private key material omitted]"
        );
        assert_eq!(
            tail(b"-----BEGIN PGP PRIVATE KEY BLOCK-----\nsynthetic\n"),
            "[private key material omitted]"
        );
    }
}
