// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
//! Workspace-only file selection and worker-owned immutable image snapshots.
use crate::{protocol::*, store::intake::ImageCustody};
use bbt_render::chrome::icons::Image;
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};
pub const MAX_FILE_BYTES: usize = 64 * 1024;
#[derive(Debug)]
pub enum Intake {
    Png(Vec<u8>),
    Files(Vec<PathBuf>),
    /// A file already saved on this machine by another device (a phone upload):
    /// linked by path, exactly as a file of any format is linked on the desktop.
    Remote {
        path: PathBuf,
        bytes: u64,
    },
    /// A fixed native converter supplied by the host, executed on the intake worker.
    EncodedImage {
        bytes: Vec<u8>,
        png: fn(&[u8]) -> Result<Vec<u8>, String>,
    },
    /// A pasted text of `PASTE_ATTACH_BYTES` or more: an attachment, not draft text.
    Text(String),
}
#[derive(Debug)]
pub struct Attachment {
    pub id: String,
    pub label: String,
    pub block: InputBlock,
    pub preview: Option<Arc<Image>>,
    pub custody: Option<Arc<ImageCustody>>,
    /// The text that stands for this attachment in the draft, `[Image #1]`
    /// or `@file`; deleting any of it removes the attachment.
    pub marker: Option<String>,
}
fn admitted(root: &Path, path: &Path) -> Result<PathBuf, String> {
    let root = root.canonicalize().map_err(|_| "Workspace unavailable")?;
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let path = path
        .canonicalize()
        .map_err(|_| "Selected file is unavailable")?;
    let relative = path
        .strip_prefix(&root)
        .map_err(|_| "File is outside the admitted workspace")?;
    if relative.components().any(|c| {
        c.as_os_str().to_str().is_none_or(|name| {
            [".git", ".env", ".ssh", ".aws", ".gnupg", ".kube"]
                .iter()
                .any(|private| name.eq_ignore_ascii_case(private))
        })
    }) {
        return Err(
            "Git internals and private credential paths are excluded from attachment intake".into(),
        );
    }
    Ok(path)
}
/// Check only project ignore data. No global excludes, hooks, file execution,
/// recursive walk or operator account configuration is involved.
fn ignored(root: &Path, paths: &[String]) -> Result<std::collections::BTreeSet<String>, String> {
    if paths.is_empty() {
        return Ok(Default::default());
    }
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let mut child = match Command::new("git")
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "-c",
            "core.excludesFile=/dev/null",
            "check-ignore",
            "--stdin",
            "-z",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(_) => return Err("Project ignore lookup unavailable".into()),
    };
    let input = paths.join("\0").into_bytes();
    let mut stdin = child
        .stdin
        .take()
        .ok_or("Project ignore input unavailable")?;
    // Drain output concurrently with bounded input: a directory with many
    // ignored entries must never deadlock on the child's pipe buffers.
    let (output, written) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            stdin.write_all(&input)?;
            stdin.write_all(&[0])
        });
        let output = child.wait_with_output();
        (output, writer.join())
    });
    let output = output.map_err(|_| "Project ignore lookup failed")?;
    if output.status.code() == Some(128) {
        return Ok(Default::default());
    } // not a Git workspace
    if !matches!(output.status.code(), Some(0 | 1)) || !matches!(written, Ok(Ok(()))) {
        return Err("Project ignore lookup failed".into());
    }
    Ok(output
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect())
}
pub fn candidates(root: &Path, query: &str) -> Result<Vec<String>, String> {
    if query.starts_with('/') || query.contains('\0') {
        return Err("Use a path inside the admitted workspace".into());
    }
    let root = root.canonicalize().map_err(|_| "Workspace unavailable")?;
    let (dir, prefix) = query.rsplit_once('/').map_or(("", query), |(d, p)| (d, p));
    let path = if dir.is_empty() {
        root.clone()
    } else {
        admitted(&root, Path::new(dir))?
    };
    let relative_dir = path
        .strip_prefix(&root)
        .map_err(|_| "Directory outside admitted workspace")?;
    let bulk = |path: &Path| {
        path.components().any(|c| {
            matches!(
                c.as_os_str().to_str(),
                Some("target" | "node_modules" | ".venv" | "__pycache__")
            )
        })
    };
    if bulk(relative_dir) {
        return Err("Generated dependency/build directories are excluded from autocomplete".into());
    }
    if !relative_dir.as_os_str().is_empty() {
        let key = format!("{}/", relative_dir.display());
        if ignored(&root, std::slice::from_ref(&key))?.contains(&key) {
            return Err("Directory is ignored by the project".into());
        }
    }
    let mut choices = vec![];
    for entry in std::fs::read_dir(path)
        .map_err(|_| "Directory unavailable")?
        .take(4096)
    {
        let entry = entry.map_err(|_| "Directory entry unavailable")?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.starts_with(prefix) || name.starts_with('.') && !prefix.starts_with('.') {
            continue;
        }
        let Ok(path) = admitted(&root, &entry.path()) else {
            continue;
        };
        let relative = path
            .strip_prefix(&root)
            .map_err(|_| "File outside admitted workspace")?;
        if bulk(relative) {
            continue;
        }
        let meta = path.metadata().map_err(|_| "File unavailable")?;
        if !meta.is_dir() && !meta.is_file() {
            continue;
        }
        let label = if dir.is_empty() {
            name
        } else {
            format!("{dir}/{name}")
        };
        let suffix = if meta.is_dir() { "/" } else { "" };
        choices.push((
            format!("{relative}{suffix}", relative = relative.display()),
            format!("@{label}{suffix}"),
        ));
    }
    let excluded = ignored(
        &root,
        &choices
            .iter()
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>(),
    )?;
    let mut found = choices
        .into_iter()
        .filter_map(|(path, label)| (!excluded.contains(&path)).then_some(label))
        .collect::<Vec<_>>();
    found.sort();
    found.truncate(64);
    Ok(found)
}
/// The most of one file this harness copies beside its sessions.
pub const MAX_SAVED_BYTES: u64 = 1024 * 1024 * 1024;
/// Where a file from outside the workspace is kept so the agent can open it.
pub fn saved_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join(".bboxy450-harness")
        .join("attachments")
}
fn private(path: &Path) -> bool {
    path.components().any(|c| {
        c.as_os_str().to_str().is_none_or(|name| {
            [".git", ".env", ".ssh", ".aws", ".gnupg", ".kube"]
                .iter()
                .any(|private| name.eq_ignore_ascii_case(private))
        })
    })
}
/// A file of any format that is not inlined: the message carries its path and
/// the agent reads it with its own tools.
pub fn linked(path: &Path, bytes: u64) -> Attachment {
    let label = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into(),
    );
    Attachment {
        id: OpId::new().to_string(),
        label,
        block: InputBlock::Text {
            text: format!(
                "Attached file: {}\n({bytes} bytes, not inlined: open it from that path.)",
                path.display()
            ),
        },
        preview: None,
        custody: None,
        marker: None,
    }
}
/// A paste this large becomes an attachment instead of filling the draft.
pub const PASTE_ATTACH_BYTES: usize = 32 * 1024;
/// A large pasted text. Up to `MAX_FILE_BYTES` it is its own inlined block; a
/// longer one is kept as a private file under `saved` and linked by path, so
/// the draft and the transcript stay readable either way.
pub fn pasted_saving(text: String, saved: &Path) -> Result<Attachment, String> {
    let label = format!("Pasted text · {} KiB", text.len().div_ceil(1024));
    if text.len() <= MAX_FILE_BYTES {
        return Ok(Attachment {
            id: OpId::new().to_string(),
            label,
            block: InputBlock::Text {
                text: format!("Pasted text:\n{text}"),
            },
            preview: None,
            custody: None,
            marker: None,
        });
    }
    if text.len() as u64 > MAX_SAVED_BYTES {
        return Err("Pasted text exceeds the 1 GiB limit".into());
    }
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let folder = saved.join(OpId::new().to_string());
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&folder)
        .map_err(|_| "Attachment folder unavailable")?;
    let copy = folder.join("pasted.txt");
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&copy)
        .and_then(|mut file| std::io::Write::write_all(&mut file, text.as_bytes()));
    if written.is_err() {
        let _ = std::fs::remove_dir_all(&folder);
        return Err("Could not save the pasted text".into());
    }
    let mut attachment = linked(&copy, text.len() as u64);
    attachment.label = label;
    Ok(attachment)
}
pub fn read_file(root: &Path, path: &Path) -> Result<Attachment, String> {
    read_file_saving(root, path, &saved_dir())
}
/// A PNG is an image block and a small UTF-8 workspace file is inlined, as
/// before. Every other file is linked by path: in place when it is inside the
/// workspace, else as a private copy under `saved`.
pub fn read_file_saving(root: &Path, path: &Path, saved: &Path) -> Result<Attachment, String> {
    let (path, inside) = match admitted(root, path) {
        Ok(path) => (path, true),
        Err(_) => {
            let path = path
                .canonicalize()
                .map_err(|_| "Selected file is unavailable")?;
            let workspace = root.canonicalize().map_err(|_| "Workspace unavailable")?;
            if path.starts_with(&workspace) || private(&path) {
                return Err(
                    "Git internals and private credential paths are excluded from attachment intake"
                        .into(),
                );
            }
            (path, false)
        }
    };
    // O_NOFOLLOW closes the final-component replacement race. Canonical ancestors
    // must remain stable under this local, same-user workspace contract.
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|_| "Selected file unavailable")?;
    let meta = file.metadata().map_err(|_| "File unavailable")?;
    if !meta.is_file() {
        return Err("Select a regular file".into());
    }
    let png = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("png"));
    let limit = if png {
        crate::store::intake::MAX_IMAGE_BYTES
    } else {
        MAX_FILE_BYTES
    };
    let mut bytes = vec![];
    file.by_ref()
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Could not read selected file")?;
    let label = path
        .strip_prefix(root.canonicalize().map_err(|_| "Workspace unavailable")?)
        .unwrap_or(&path)
        .display()
        .to_string();
    if png {
        if bytes.len() > limit {
            return Err(format!("Attachment exceeds the {} KiB limit", limit / 1024));
        }
        return image(bytes, label);
    }
    let inline = inside && bytes.len() <= limit && !bytes.contains(&0);
    if let Some(text) = inline.then(|| String::from_utf8(bytes).ok()).flatten() {
        return Ok(Attachment {
            id: OpId::new().to_string(),
            label: label.clone(),
            block: InputBlock::Text {
                text: format!("Attached workspace file: {label}\n{text}"),
            },
            preview: None,
            custody: None,
            marker: None,
        });
    }
    if inside {
        return Ok(linked(&path, meta.len()));
    }
    if meta.len() > MAX_SAVED_BYTES {
        return Err("Attachment exceeds the 1 GiB limit".into());
    }
    // One fresh folder per file keeps its name, so its format stays readable,
    // and two files of one name never meet.
    use std::os::unix::fs::DirBuilderExt;
    let folder = saved.join(OpId::new().to_string());
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&folder)
        .map_err(|_| "Attachment folder unavailable")?;
    let copy = folder.join(path.file_name().ok_or("Select a regular file")?);
    let kept = std::fs::copy(&path, &copy).map_err(|_| {
        let _ = std::fs::remove_dir_all(&folder);
        "Could not save the attachment"
    })?;
    Ok(linked(&copy, kept))
}
pub fn image(bytes: Vec<u8>, label: String) -> Result<Attachment, String> {
    if bytes.len() > crate::store::intake::MAX_IMAGE_BYTES {
        return Err("PNG image exceeds 16 MiB".into());
    }
    let mut decoder = png::Decoder::new(std::io::Cursor::new(&bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    decoder.set_limits(png::Limits {
        bytes: 128 * 1024 * 1024,
    });
    let mut reader = decoder.read_info().map_err(|_| "Invalid PNG image")?;
    let info = reader.info();
    if u64::from(info.width) * u64::from(info.height) > 32 * 1024 * 1024 {
        return Err("PNG exceeds 32 megapixels".into());
    }
    let mut pixels = vec![0; reader.output_buffer_size().ok_or("PNG image too large")?];
    let info = reader
        .next_frame(&mut pixels)
        .map_err(|_| "Invalid PNG image data")?;
    let (w, h) = (info.width, info.height);
    let channels = match info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Grayscale => 1,
        _ => return Err("Unsupported PNG color type".into()),
    };
    let width = w.min(96);
    let height = (u64::from(h) * u64::from(width) / u64::from(w)).clamp(1, 96) as u32;
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let at = ((u64::from(y) * u64::from(h) / u64::from(height) * u64::from(w)
                + u64::from(x) * u64::from(w) / u64::from(width)) as usize)
                * channels;
            let p = &pixels[at..at + channels];
            rgba.extend_from_slice(&match channels {
                4 => [p[0], p[1], p[2], p[3]],
                3 => [p[0], p[1], p[2], 255],
                2 => [p[0], p[0], p[0], p[1]],
                _ => [p[0], p[0], p[0], 255],
            });
        }
    }
    let custody = Arc::new(
        ImageCustody::create(&bytes, "image/png")
            .map_err(|_| "Private image custody unavailable")?,
    );
    let id = OpId::new().to_string();
    use sha2::Digest as _;
    let image_key = format!("harness-attachment/{:x}", sha2::Sha256::digest(&bytes));
    Ok(Attachment {
        id: id.clone(),
        label,
        block: custody.block.clone(),
        preview: Some(Arc::new(Image {
            name: image_key,
            width,
            height,
            rgba,
        })),
        custody: Some(custody),
        marker: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // A large paste never lands in the draft: it is one inlined block up to the
    // inline limit, and beyond it a private file the message names by path.
    #[test]
    fn a_large_paste_is_inlined_as_a_block_or_saved_and_linked() {
        let saved = std::env::temp_dir().join(format!("bboxy-paste-{}", OpId::new()));
        let small = "a".repeat(PASTE_ATTACH_BYTES);
        let inline = pasted_saving(small.clone(), &saved).unwrap();
        assert_eq!(inline.label, "Pasted text · 32 KiB");
        let InputBlock::Text { text } = &inline.block else {
            panic!("a pasted text is a text block")
        };
        assert_eq!(text, &format!("Pasted text:\n{small}"));
        assert!(!saved.exists(), "an inlined paste writes nothing");

        let large = "línea\n".repeat(MAX_FILE_BYTES / 4);
        assert!(large.len() > MAX_FILE_BYTES);
        let linked = pasted_saving(large.clone(), &saved).unwrap();
        let InputBlock::Text { text } = &linked.block else {
            panic!("a linked paste is a text block")
        };
        let path = text
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("Attached file: "))
            .expect("the block names the saved path");
        assert!(Path::new(path).starts_with(&saved) && path.ends_with("pasted.txt"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), large);
        assert!(
            !text.contains("línea\nlínea"),
            "the body stays out of the message"
        );
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_dir_all(&saved).unwrap();
    }
}
