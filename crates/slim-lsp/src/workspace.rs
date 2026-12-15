//! Bounded disk snapshot for semantic queries; no watcher or idle polling.

use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::document::FileStamp;
use crate::transport::TransportError;

const MAX_WORKSPACE_ENTRIES: usize = 256_000;
const MAX_TSCONFIG_READ_BYTES: u64 = 256 * 1024;
const MAX_EXTENDS_DEPTH: usize = 4;

pub(crate) type WorkspaceSnapshot = BTreeMap<PathBuf, FileStamp>;

pub(crate) enum SnapshotOutcome {
    Complete {
        files: WorkspaceSnapshot,
        extra_project_inputs: HashSet<PathBuf>,
    },
    Truncated,
}

fn typescript(server_id: &str) -> bool {
    server_id == "typescript-language-server"
}

fn matches_name(value: Option<&str>, names: &[&str]) -> bool {
    value.is_some_and(|value| names.iter().any(|name| name.eq_ignore_ascii_case(value)))
}

fn is_ts_js_config_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    let is_json = lower.ends_with(".json") || lower.ends_with(".jsonc");
    is_json && (lower.starts_with("tsconfig") || lower.starts_with("jsconfig"))
}

pub(crate) fn project_input(path: &Path, server_id: &str) -> bool {
    if typescript(server_id) {
        return is_ts_js_config_file(path)
            || matches_name(
                path.file_name().and_then(|name| name.to_str()),
                &[
                    "package.json",
                    "package-lock.json",
                    "npm-shrinkwrap.json",
                    "yarn.lock",
                    "pnpm-lock.yaml",
                    "bun.lock",
                    "bun.lockb",
                ],
            );
    }
    matches_name(
        path.file_name().and_then(|name| name.to_str()),
        &["Cargo.toml", "Cargo.lock", "rust-project.json"],
    ) || (matches_name(
        path.parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str()),
        &[".cargo"],
    ) && matches_name(
        path.file_name().and_then(|name| name.to_str()),
        &["config", "config.toml"],
    ))
}

pub(crate) fn is_project_input_with_extras(
    path: &Path,
    server_id: &str,
    extra_project_inputs: &HashSet<PathBuf>,
) -> bool {
    project_input(path, server_id) || extra_project_inputs.contains(path)
}

/// Resolves relative `"extends"` targets inside a `tsconfig*.json*` / `jsconfig*.json*`
/// file so changes to shared base configs (e.g. `configs/shared.jsonc`) still
/// trigger a project reload while unrelated `.json` data/fixture files do not.
pub(crate) fn collect_ts_extends(
    config_path: &Path,
    canonical_root: &Path,
    out: &mut HashSet<PathBuf>,
) {
    let mut visited = HashSet::new();
    collect_ts_extends_inner(config_path, canonical_root, 0, &mut visited, out);
}

fn collect_ts_extends_inner(
    config_path: &Path,
    canonical_root: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
    out: &mut HashSet<PathBuf>,
) {
    if depth >= MAX_EXTENDS_DEPTH || !visited.insert(config_path.to_path_buf()) {
        return;
    }
    let Ok(file) = std::fs::File::open(config_path) else {
        return;
    };
    let mut raw = String::new();
    if file
        .take(MAX_TSCONFIG_READ_BYTES + 1)
        .read_to_string(&mut raw)
        .is_err()
        || raw.len() as u64 > MAX_TSCONFIG_READ_BYTES
    {
        return;
    }
    let cleaned = strip_jsonc_comments_and_trailing_commas(&raw);
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&cleaned) else {
        return;
    };
    let Some(parent) = config_path.parent() else {
        return;
    };
    let specs: Vec<&str> = match value.get("extends") {
        Some(serde_json::Value::String(s)) => vec![s.as_str()],
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect(),
        _ => return,
    };
    for spec in specs {
        if !spec.starts_with('.') {
            continue;
        }
        let base = parent.join(spec);
        let mut with_json = base.as_os_str().to_os_string();
        with_json.push(".json");
        let mut with_jsonc = base.as_os_str().to_os_string();
        with_jsonc.push(".jsonc");
        let candidates = [
            base.clone(),
            PathBuf::from(with_json),
            PathBuf::from(with_jsonc),
            base.join("tsconfig.json"),
        ];
        for candidate in candidates {
            if let Some(resolved) =
                crate::path_policy::existing_workspace_path_canonical_root(canonical_root, &candidate)
            {
                if resolved.is_file() {
                    out.insert(resolved.clone());
                    collect_ts_extends_inner(&resolved, canonical_root, depth + 1, visited, out);
                    break;
                }
            }
        }
    }
}

fn strip_jsonc_comments_and_trailing_commas(input: &str) -> String {
    let trimmed = input.strip_prefix('\u{feff}').unwrap_or(input);
    let bytes = trimmed.as_bytes();
    // All JSONC comment/string delimiters (`"`, `\`, `/`, `*`, `\n`) are ASCII
    // (< 0x80) and cannot appear inside multi-byte UTF-8 continuation bytes, so
    // collecting Pass 1 into `Vec<u8>` preserves all non-ASCII UTF-8 verbatim.
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        let ch = bytes[i];
        if in_string {
            out.push(ch);
            if ch == b'\\' && i + 1 < bytes.len() {
                i += 1;
                out.push(bytes[i]);
            } else if ch == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if ch == b'"' {
            in_string = true;
            out.push(b'"');
            i += 1;
            continue;
        }
        if ch == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if ch == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        out.push(ch);
        i += 1;
    }
    let uncommented = String::from_utf8(out).unwrap_or_default();
    // Strip simple trailing commas before `}` or `]`.
    let mut final_out = String::with_capacity(uncommented.len());
    let chars: Vec<char> = uncommented.chars().collect();
    let mut j = 0;
    in_string = false;
    while j < chars.len() {
        let c = chars[j];
        if in_string {
            final_out.push(c);
            if c == '\\' && j + 1 < chars.len() {
                j += 1;
                final_out.push(chars[j]);
            } else if c == '"' {
                in_string = false;
            }
            j += 1;
            continue;
        }
        if c == '"' {
            in_string = true;
            final_out.push(c);
            j += 1;
            continue;
        }
        if c == ',' {
            let mut k = j + 1;
            while k < chars.len() && chars[k].is_whitespace() {
                k += 1;
            }
            if k < chars.len() && (chars[k] == '}' || chars[k] == ']') {
                j += 1;
                continue;
            }
        }
        final_out.push(c);
        j += 1;
    }
    final_out
}

pub(crate) fn is_ignored_dir(dir_path: &Path, server_id: &str) -> bool {
    let Some(name) = dir_path.file_name() else {
        return false;
    };
    matches!(
        name.to_str(),
        Some(
            ".git"
                | ".slim"
                | "node_modules"
                | ".next"
                | ".nuxt"
                | ".venv"
                | "__pycache__"
                | ".cache"
                | "coverage"
                | "vendor"
                | ".turbo"
                | ".parcel-cache"
                | ".svelte-kit"
                | ".angular"
                | ".expo"
                | ".gradle"
                | ".dart_tool"
                | "DerivedData"
                | ".mypy_cache"
                | ".pytest_cache"
                | ".ruff_cache"
                | ".tox"
                | "bazel-out"
                | "bazel-bin"
        )
    ) || (name == "target"
        && (!typescript(server_id)
            || dir_path
                .parent()
                .is_some_and(|parent| parent.join("Cargo.toml").is_file())))
}

/// Returns `true` if any directory ancestor of `canonical_path` strictly below
/// `canonical_root` is ignored by [`snapshot`]. Shared with the incremental
/// O(k) refresh path so writes inside `node_modules/` or `target/` never
/// pollute the snapshot or trigger spurious server invalidation.
pub(crate) fn path_in_ignored_dir(
    canonical_root: &Path,
    canonical_path: &Path,
    server_id: &str,
) -> bool {
    let mut cur = canonical_path.parent();
    while let Some(dir) = cur {
        if dir == canonical_root || !dir.starts_with(canonical_root) {
            break;
        }
        if is_ignored_dir(dir, server_id) {
            return true;
        }
        cur = dir.parent();
    }
    false
}

pub(crate) fn snapshot(root: &Path, server_id: &str) -> Result<SnapshotOutcome, TransportError> {
    snapshot_bounded(root, server_id, MAX_WORKSPACE_ENTRIES)
}

fn snapshot_bounded(
    canonical_root: &Path,
    server_id: &str,
    limit: usize,
) -> Result<SnapshotOutcome, TransportError> {
    let mut files = BTreeMap::new();
    let mut extra_project_inputs = HashSet::new();
    let mut directories = vec![canonical_root.to_path_buf()];
    let mut visited = 0;
    while let Some(directory) = directories.pop() {
        // Paths removed while the tree is walked are deletions the snapshot
        // records by omission; any other disk error still fails the refresh.
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && directory.as_path() != canonical_root =>
            {
                continue
            }
            Err(error) => return Err(disk_error(error)),
        };
        for entry in entries {
            visited += 1;
            if visited > limit {
                return Ok(SnapshotOutcome::Truncated);
            }
            let entry = entry.map_err(disk_error)?;
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(disk_error(error)),
            };
            let path = entry.path();
            if kind.is_dir() {
                // `canonical_root` is already canonical and every stepped child
                // rejects symlinks, so a non-symlink directory stays inside
                // `canonical_root` without paying 2x `realpath()` per folder.
                if !is_ignored_dir(&path, server_id) && !kind.is_symlink() {
                    directories.push(path);
                }
            } else if kind.is_file()
                && (source_file(&path, server_id) || project_input(&path, server_id))
            {
                let Some(stamp) = FileStamp::for_path(&path) else {
                    if matches!(path.try_exists(), Ok(false)) {
                        continue;
                    }
                    return Err(TransportError::Protocol(
                        "workspace file metadata could not be read during refresh".into(),
                    ));
                };
                if typescript(server_id) && is_ts_js_config_file(&path) {
                    collect_ts_extends(&path, canonical_root, &mut extra_project_inputs);
                }
                files.insert(path, stamp);
            }
        }
    }
    for extended in &extra_project_inputs {
        if !files.contains_key(extended) {
            if let Some(stamp) = FileStamp::for_path(extended) {
                files.insert(extended.clone(), stamp);
            }
        }
    }
    Ok(SnapshotOutcome::Complete {
        files,
        extra_project_inputs,
    })
}

pub(crate) fn is_tracked_file(
    path: &Path,
    server_id: &str,
    extra_project_inputs: &HashSet<PathBuf>,
) -> bool {
    source_file(path, server_id)
        || project_input(path, server_id)
        || extra_project_inputs.contains(path)
}

/// Whether a bounded walk finds a source file for the profile. Stops at the
/// first match; an unreadable subdirectory or an oversized tree counts as a
/// match so a capable workspace is never hidden.
pub(crate) fn has_source(root: &Path, server_id: &str, limit: usize) -> bool {
    let mut directories = vec![root.to_path_buf()];
    let mut visited = 0;
    while let Some(directory) = directories.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            return directory.as_path() != root;
        };
        for entry in entries {
            visited += 1;
            if visited > limit {
                return true;
            }
            let Ok(entry) = entry else { return true };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                if !kind.is_symlink() && !is_ignored_dir(&path, server_id) {
                    directories.push(path);
                }
            } else if kind.is_file() && source_file(&path, server_id) {
                return true;
            }
        }
    }
    false
}

fn source_file(path: &Path, server_id: &str) -> bool {
    let extension = path.extension().and_then(|ext| ext.to_str());
    if typescript(server_id) {
        matches_name(
            extension,
            &["js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts"],
        )
    } else {
        matches_name(extension, &["rs"])
    }
}

fn disk_error(error: std::io::Error) -> TransportError {
    TransportError::Protocol(format!("workspace refresh failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_inputs_and_sources_are_profile_specific() {
        let server = "typescript-language-server";
        for name in [
            "main.js",
            "main.jsx",
            "main.mjs",
            "main.cjs",
            "main.ts",
            "main.tsx",
            "main.mts",
            "main.cts",
            "types.d.ts",
            "types.d.mts",
            "types.d.cts",
            "main.TS",
            "main.JSX",
            "types.D.CTS",
        ] {
            assert!(source_file(Path::new(name), server), "{name}");
            assert!(!source_file(Path::new(name), "rust-analyzer"), "{name}");
        }
        for name in [
            "package.json",
            "tsconfig.json",
            "tsconfig.base.jsonc",
            "jsconfig.json",
            "package-lock.json",
            "npm-shrinkwrap.json",
            "yarn.lock",
            "pnpm-lock.yaml",
            "bun.lock",
            "bun.lockb",
            "TSCONFIG.APP.JSONC",
            "YARN.LOCK",
            "PNPM-LOCK.YAML",
            "BUN.LOCKB",
        ] {
            assert!(project_input(Path::new(name), server), "{name}");
        }
        // Ordinary JSON/JSONC files (fixtures, locales, data) must not trigger
        // destructive tsserver restarts unless referenced by tsconfig extends.
        for name in ["data.json", "en.json", "fixtures/response.json", "config.jsonc"] {
            assert!(!project_input(Path::new(name), server), "{name}");
        }
        assert!(!project_input(Path::new("Cargo.lock"), server));
        assert!(project_input(Path::new("Cargo.lock"), "rust-analyzer"));
        assert!(project_input(Path::new("CARGO.TOML"), "rust-analyzer"));
        assert!(source_file(Path::new("main.RS"), "rust-analyzer"));
        assert!(!source_file(Path::new("main.rs"), server));
        assert!(!source_file(Path::new("main.py"), server));
    }

    #[test]
    fn typescript_snapshot_preserves_importable_outputs_tracks_extends_and_ignores_plain_json() {
        let root = std::env::temp_dir().join(format!(
            "slim-typescript-snapshot-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        for directory in [
            "src",
            "configs",
            "dist",
            "lib",
            "target",
            "node_modules",
            ".git",
            ".slim",
            "package/target",
        ] {
            std::fs::create_dir_all(root.join(directory)).unwrap();
        }
        let root = std::fs::canonicalize(&root).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]").unwrap();
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{ /* comment */ "extends": "./configs/shared.jsonc", }"#,
        )
        .unwrap();
        std::fs::write(root.join("configs/shared.jsonc"), r#"{ "compilerOptions": {} }"#).unwrap();
        std::fs::write(root.join("data.json"), r#"{"fixture":true}"#).unwrap();
        for name in [
            "src/main.ts",
            "dist/types.d.ts",
            "lib/types.d.cts",
            "package/target/source.ts",
            "BUN.LOCKB",
            "src/case.TS",
            "YARN.LOCK",
        ] {
            std::fs::write(root.join(name), "before").unwrap();
        }
        for name in [
            "target/generated.ts",
            "node_modules/ignored.ts",
            ".git/ignored.json",
            ".slim/ignored.json",
            "src/main.rs",
        ] {
            std::fs::write(root.join(name), "excluded").unwrap();
        }
        let server = "typescript-language-server";
        let SnapshotOutcome::Complete {
            files: before,
            extra_project_inputs,
        } = snapshot(&root, server).unwrap()
        else {
            panic!("expected complete snapshot");
        };
        assert!(extra_project_inputs.contains(&root.join("configs/shared.jsonc")));
        assert!(before.contains_key(&root.join("configs/shared.jsonc")));
        assert!(before.contains_key(&root.join("tsconfig.json")));
        assert!(!before.contains_key(&root.join("data.json")));
        assert!(before.contains_key(&root.join("dist/types.d.ts")));
        assert!(before.contains_key(&root.join("lib/types.d.cts")));
        assert!(before.contains_key(&root.join("package/target/source.ts")));
        for name in ["src/case.TS", "YARN.LOCK", "BUN.LOCKB"] {
            assert!(before.contains_key(&root.join(name)), "{name}");
        }
        assert!(matches!(
            snapshot_bounded(&root, server, 2).unwrap(),
            SnapshotOutcome::Truncated
        ));
        std::fs::write(root.join("src/main.ts"), "external change").unwrap();
        std::fs::remove_file(root.join("lib/types.d.cts")).unwrap();
        std::fs::write(root.join("src/created.mts"), "new module").unwrap();
        let SnapshotOutcome::Complete { files: after, .. } = snapshot(&root, server).unwrap()
        else {
            panic!("expected complete snapshot");
        };
        assert_ne!(
            before[&root.join("src/main.ts")],
            after[&root.join("src/main.ts")]
        );
        assert!(!after.contains_key(&root.join("lib/types.d.cts")));
        assert!(after.contains_key(&root.join("src/created.mts")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn snapshot_excludes_build_trees_and_degrades_cleanly_past_limit() {
        let root = std::env::temp_dir().join(format!(
            "slim-disk-snapshot-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]").unwrap();
        std::fs::write(root.join("main.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join("target/ignored.rs"), "generated").unwrap();
        let SnapshotOutcome::Complete { files: before, .. } =
            snapshot(&root, "rust-analyzer").unwrap()
        else {
            panic!("expected complete snapshot");
        };
        assert_eq!(before.len(), 2);
        assert!(matches!(
            snapshot_bounded(&root, "rust-analyzer", 1).unwrap(),
            SnapshotOutcome::Truncated
        ));
        std::fs::write(root.join("new.rs"), "fn added() {}").unwrap();
        let SnapshotOutcome::Complete { files: after, .. } =
            snapshot(&root, "rust-analyzer").unwrap()
        else {
            panic!("expected complete snapshot");
        };
        assert_eq!(after.len(), 3);
        assert_ne!(before, after);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn strip_jsonc_preserves_utf8_strips_bom_and_handles_trailing_commas() {
        let raw = "\u{feff}{\n  // comentário café\n  \"extends\": \"./configs/café.json\", /* bloco áéí */\n  \"compilerOptions\": { \"strict\": true, },\n}\n";
        let cleaned = strip_jsonc_comments_and_trailing_commas(raw);
        let parsed: serde_json::Value = serde_json::from_str(&cleaned).expect("valid json");
        assert_eq!(parsed["extends"], "./configs/café.json");
        assert_eq!(parsed["compilerOptions"]["strict"], true);
    }

    #[test]
    fn collect_ts_extends_handles_dotted_names_utf8_arrays_cycles_and_escapes() {
        let base = std::env::temp_dir().join(format!(
            "slim-ts-extends-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = base.join("ws");
        std::fs::create_dir_all(root.join("configs")).unwrap();
        std::fs::write(base.join("outside.json"), "{}").unwrap();
        std::fs::write(
            root.join("tsconfig.json"),
            "\u{feff}{\n  \"extends\": [\"./tsconfig.base\", \"./configs/café\", \"../outside.json\"],\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("tsconfig.base.json"),
            "{ \"extends\": \"./configs/cycle.jsonc\" }",
        )
        .unwrap();
        std::fs::write(
            root.join("configs/cycle.jsonc"),
            "{ \"extends\": \"../tsconfig.base\" }",
        )
        .unwrap();
        std::fs::write(root.join("configs/café.json"), "{}").unwrap();

        let canonical_root = root.canonicalize().unwrap();
        let mut extras = HashSet::new();
        collect_ts_extends(&canonical_root.join("tsconfig.json"), &canonical_root, &mut extras);

        assert!(extras.contains(&canonical_root.join("tsconfig.base.json")));
        assert!(extras.contains(&canonical_root.join("configs/cycle.jsonc")));
        assert!(extras.contains(&canonical_root.join("configs/café.json")));
        assert!(!extras.contains(&base.canonicalize().unwrap().join("outside.json")));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn path_in_ignored_dir_skips_node_modules_and_target() {
        let root = Path::new("/tmp/fake-ws");
        assert!(path_in_ignored_dir(
            root,
            &root.join("node_modules/pkg/package.json"),
            "typescript-language-server",
        ));
        assert!(path_in_ignored_dir(
            root,
            &root.join("target/debug/build/out.rs"),
            "rust-analyzer",
        ));
        assert!(!path_in_ignored_dir(
            root,
            &root.join("src/main.rs"),
            "rust-analyzer",
        ));
    }

    #[test]
    fn has_source_skips_ignored_dirs() {
        let base = std::env::temp_dir().join(format!(
            "slim-ts-hassrc-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(base.join(".next")).unwrap();
        std::fs::write(base.join(".next/generated.ts"), "export {};").unwrap();
        assert!(!has_source(&base, "typescript-language-server", 1000));
        std::fs::create_dir_all(base.join("src")).unwrap();
        std::fs::write(base.join("src/app.ts"), "export const x = 1;").unwrap();
        assert!(has_source(&base, "typescript-language-server", 1000));
        let _ = std::fs::remove_dir_all(&base);
    }
}
