use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::core::error::{GyumuError, Result};

pub(super) const TEXT_LIMIT: usize = 1024 * 1024;

fn invalid() -> GyumuError {
    GyumuError::InvalidArgument("Invalid workspace path".into())
}

fn file_error(error: std::io::Error) -> GyumuError {
    match error.kind() {
        ErrorKind::NotFound | ErrorKind::NotADirectory => {
            GyumuError::NotFound("Workspace path".into())
        }
        ErrorKind::PermissionDenied => GyumuError::Unauthorized("Workspace path".into()),
        _ => error.into(),
    }
}

pub(super) fn decode(value: &str, query: bool) -> Result<String> {
    let mut bytes = Vec::new();
    let mut input = value.bytes();
    while let Some(byte) = input.next() {
        bytes.push(match byte {
            b'%' => {
                let digit = |byte: Option<u8>| {
                    byte.and_then(|b| char::from(b).to_digit(16))
                        .map(|n| n as u8)
                        .ok_or_else(invalid)
                };
                digit(input.next())? * 16 + digit(input.next())?
            }
            b'+' if query => b' ',
            byte => byte,
        });
    }
    String::from_utf8(bytes).map_err(|_| invalid())
}

pub(super) fn root(path: &Path) -> Result<PathBuf> {
    path.canonicalize().map_err(file_error).and_then(|path| {
        if path.is_dir() {
            Ok(path)
        } else {
            Err(invalid())
        }
    })
}

fn relative(path: &str) -> Result<PathBuf> {
    if path.starts_with(['/', '\\']) || path.contains([':', '\0']) {
        return Err(invalid());
    }
    let mut result = PathBuf::new();
    for part in path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
    {
        if part == ".."
            || (cfg!(windows)
                && (part.ends_with(['.', ' '])
                    || part.contains(['<', '>', '"', '|', '?', '*'])
                    || windows_device(part)))
        {
            return Err(invalid());
        }
        result.push(part);
    }
    Ok(result)
}

fn windows_device(part: &str) -> bool {
    let name = part
        .split('.')
        .next()
        .unwrap_or(part)
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        name.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        name.strip_prefix(prefix).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

fn inside(root: &Path, path: PathBuf) -> Result<PathBuf> {
    if path.starts_with(root) {
        Ok(path)
    } else {
        Err(GyumuError::Unauthorized(
            "Workspace path escapes its root".into(),
        ))
    }
}

pub(super) fn resolve(root: &Path, path: &str, allow_new: bool) -> Result<PathBuf> {
    let relative = relative(path)?;
    let mut resolved = root.to_path_buf();
    let mut components = relative.iter().peekable();
    while let Some(part) = components.next() {
        let next = resolved.join(part);
        resolved = match next.canonicalize() {
            Ok(path) => inside(root, path)?,
            Err(error)
                if error.kind() == ErrorKind::NotFound
                    && allow_new
                    && components.peek().is_none()
                    && resolved.is_dir()
                    && fs::symlink_metadata(&next)
                        .is_err_and(|e| e.kind() == ErrorKind::NotFound) =>
            {
                next
            }
            Err(error) => return Err(file_error(error)),
        };
    }
    Ok(resolved)
}

pub(super) fn language(path: &Path) -> &'static str {
    match extension(path).as_str() {
        "rs" => "rust",
        "ts" | "tsx" | "mts" | "cts" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "py" | "pyi" => "python",
        "go" => "go",
        "c" => "c",
        "cpp" | "cc" | "cxx" | "h" | "hpp" | "hh" => "cpp",
        "html" | "htm" => "html",
        "css" => "css",
        "json" => "json",
        "md" | "markdown" => "markdown",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        _ => "plaintext",
    }
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

pub(super) fn list(root: &Path, dir: &str) -> Result<Value> {
    let relative = relative(dir)?;
    let directory = resolve(root, dir, false)?;
    let mut entries = std::collections::BTreeMap::new();
    for entry in fs::read_dir(directory).map_err(file_error)?.flatten() {
        let Some(name) = entry.file_name().into_string().ok() else {
            continue;
        };
        if matches!(name.as_str(), ".git" | "target" | "node_modules")
            && !relative.iter().any(|part| part == name.as_str())
        {
            continue;
        }
        let path = relative
            .join(&name)
            .iter()
            .map(|part| part.to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let Ok(resolved) = resolve(root, &path, false) else {
            continue;
        };
        let Ok(metadata) = resolved.metadata() else {
            continue;
        };
        if metadata.is_dir() || metadata.is_file() {
            let is_dir = metadata.is_dir();
            entries.insert(
                (!is_dir, name.to_lowercase(), name.clone()),
                json!({
                    "name": name, "path": path, "kind": if is_dir { "dir" } else { "file" },
                    "size": if is_dir { 0 } else { metadata.len() },
                    "language": if is_dir { "" } else { language(Path::new(&path)) },
                }),
            );
            if entries.len() > 500 {
                entries.pop_last();
            }
        }
    }
    let dir = relative
        .iter()
        .map(|part| part.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    Ok(
        json!({"root": super::pty_hub::strip_windows_verbatim(root), "dir": dir,
        "entries": entries.into_values().collect::<Vec<_>>()}),
    )
}

pub(super) fn regular_file(root: &Path, path: &str) -> Result<PathBuf> {
    let file = resolve(root, path, false)?;
    if file.is_file() {
        Ok(file)
    } else {
        Err(invalid())
    }
}

pub(super) fn read(root: &Path, path: &str) -> Result<Value> {
    let file = File::open(regular_file(root, path)?).map_err(file_error)?;
    let size = file.metadata()?.len();
    let mut bytes = Vec::new();
    file.take(TEXT_LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > TEXT_LIMIT {
        return Err(GyumuError::LimitExceeded(
            "Workspace text exceeds 1 MiB".into(),
        ));
    }
    let text = String::from_utf8(bytes)
        .ok()
        .filter(|text| !text.contains('\0'));
    Ok(
        json!({"path": path, "size": size, "binary": text.is_none(), "content": text.unwrap_or_default(),
        "language": language(Path::new(path))}),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WriteFile {
    pub team_id: Option<String>,
    pub path: String,
    pub content: String,
}

pub(super) fn write(root: &Path, edit: WriteFile) -> Result<Value> {
    if edit.content.len() > TEXT_LIMIT {
        return Err(GyumuError::LimitExceeded(
            "Workspace text exceeds 1 MiB".into(),
        ));
    }
    let file = resolve(root, &edit.path, true)?;
    if file.exists() && !file.is_file() {
        return Err(invalid());
    }
    super::settings::atomic_write(&file, edit.content.as_bytes())?;
    Ok(json!({"ok": true, "path": edit.path, "size": edit.content.len()}))
}

pub(super) fn preview(root: &Path, path: &str) -> Result<(&'static str, Vec<u8>)> {
    let content_type = match extension(Path::new(path)).as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "json" => "application/json",
        "txt" => "text/plain; charset=utf-8",
        _ => return Err(invalid()),
    };
    Ok((
        content_type,
        fs::read(regular_file(root, path)?).map_err(file_error)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal_and_foreign_prefixes() {
        let fixture = tempfile::tempdir().unwrap();
        let root = root(fixture.path()).unwrap();
        for path in [
            "../escape",
            "a/../escape",
            "a\\..\\escape",
            "/a",
            "\\a",
            "C:a",
            "x\0y",
        ] {
            assert!(resolve(&root, path, true).is_err(), "{path}");
        }
        assert!(resolve(&root, "new.txt", true).is_ok());
        assert_eq!(decode("a%2Fb%20c+z", true).unwrap(), "a/b c z");
    }

    #[test]
    #[cfg(unix)]
    fn allows_internal_links_and_rejects_external_targets() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = root(workspace.path()).unwrap();
        fs::write(root.join("internal.txt"), "inside").unwrap();
        fs::write(outside.path().join("secret.txt"), "outside").unwrap();
        std::os::unix::fs::symlink("internal.txt", root.join("link.txt")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("escape")).unwrap();
        assert_eq!(read(&root, "link.txt").unwrap()["content"], "inside");
        assert!(read(&root, "escape/secret.txt").is_err());
        assert!(resolve(&root, "escape/new.txt", true).is_err());
        assert_eq!(
            list(&root, "").unwrap()["entries"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }
}
