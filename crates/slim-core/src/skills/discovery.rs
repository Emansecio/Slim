use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use super::metadata::{read_metadata, SkillMetadata};

type MetaStamp = (u64, u64, u32);

fn path_stamp(path: &Path) -> Option<MetaStamp> {
    let meta = fs::symlink_metadata(path).ok()?;
    let (secs, nanos) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or((0, 0), |d| (d.as_secs(), d.subsec_nanos()));
    Some((meta.len(), secs, nanos))
}

#[derive(Clone)]
struct CachedSkillMeta {
    stamp: MetaStamp,
    result: Result<SkillMetadata, String>,
}

static SKILL_META_CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedSkillMeta>>> = OnceLock::new();

fn read_metadata_cached(skill_file: &Path) -> Result<SkillMetadata, String> {
    let stamp = path_stamp(skill_file);
    let cache = SKILL_META_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(stamp) = stamp {
        let guard = cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = guard.get(skill_file) {
            if entry.stamp == stamp {
                return entry.result.clone();
            }
        }
    }
    let result = read_metadata(skill_file).map_err(|e| e.to_string());
    if let Some(stamp) = stamp {
        let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
        if guard.len() >= 512 {
            guard.clear();
        }
        guard.insert(
            skill_file.to_path_buf(),
            CachedSkillMeta {
                stamp,
                result: result.clone(),
            },
        );
    }
    result
}

#[derive(Clone)]
struct CachedWorkspaceDiscovery {
    root_stamps: Vec<(PathBuf, Option<MetaStamp>)>,
    dir_stamps: Vec<(PathBuf, Option<MetaStamp>)>,
    skill_stamps: Vec<(PathBuf, Option<MetaStamp>)>,
    result: DiscoveryResult,
}

type WorkspaceDiscoveryKey = (PathBuf, Option<PathBuf>);
type WorkspaceDiscoveryMap = HashMap<WorkspaceDiscoveryKey, CachedWorkspaceDiscovery>;

static WORKSPACE_DISCOVERY_CACHE: OnceLock<Mutex<WorkspaceDiscoveryMap>> = OnceLock::new();

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkillRoot {
    pub path: PathBuf,
    pub priority: u8,
}

impl SkillRoot {
    pub fn new(path: impl Into<PathBuf>, priority: u8) -> Self {
        Self {
            path: path.into(),
            priority,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkillEntry {
    pub name: String,
    pub path: PathBuf,
    pub metadata: SkillMetadata,
}

#[derive(Clone, Debug, Default)]
pub struct DiscoveryResult {
    active_entries: Vec<SkillEntry>,
    shadowed_entries: Vec<SkillEntry>,
    pub warnings: Vec<String>,
}

impl DiscoveryResult {
    pub fn active(&self, name: &str) -> Option<&SkillEntry> {
        self.active_entries.iter().find(|entry| entry.name == name)
    }

    pub fn shadowed(&self, name: &str) -> Vec<&SkillEntry> {
        self.shadowed_entries
            .iter()
            .filter(|entry| entry.name == name)
            .collect()
    }

    pub fn active_entries(&self) -> &[SkillEntry] {
        &self.active_entries
    }

    /// Bounded diagnostics for user-visible discovery/listing output.
    pub fn diagnostic_lines(&self) -> Vec<String> {
        let mut lines = self
            .warnings
            .iter()
            .take(5)
            .map(|warning| {
                format!(
                    "skill warning: {}",
                    warning.chars().take(512).collect::<String>()
                )
            })
            .collect::<Vec<_>>();
        if self.warnings.len() > 5 {
            lines.push(format!(
                "{} more skill warnings omitted",
                self.warnings.len() - 5
            ));
        }
        lines
    }
}

pub fn discover(roots: &[SkillRoot]) -> io::Result<DiscoveryResult> {
    Ok(discover_with_stamps(roots).0)
}

fn discover_with_stamps(roots: &[SkillRoot]) -> (DiscoveryResult, Vec<PathBuf>, Vec<PathBuf>) {
    let mut roots = roots.to_vec();
    roots.sort_by_key(|root| root.priority);
    let mut result = DiscoveryResult::default();
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut checked_dirs = Vec::new();
    let mut checked_files = Vec::new();
    for root in roots {
        if !root.path.exists() {
            continue;
        }
        let entries = match fs::read_dir(&root.path) {
            Ok(entries) => entries,
            Err(error) => {
                result
                    .warnings
                    .push(format!("{}: {error}", root.path.display()));
                continue;
            }
        };
        // read_dir order is filesystem-defined; sorting makes the active/shadowed
        // choice between same-named skills in one root reproducible.
        let mut directories = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    result
                        .warnings
                        .push(format!("{}: {error}", root.path.display()));
                    continue;
                }
            };
            match entry.file_type() {
                Ok(ft) if !ft.is_symlink() && ft.is_dir() => directories.push(entry.path()),
                Ok(_) => {}
                Err(error) => {
                    result
                        .warnings
                        .push(format!("{}: {error}", entry.path().display()));
                }
            }
        }
        directories.sort();
        for path in directories {
            checked_dirs.push(path.clone());
            let skill_file = path.join("SKILL.md");
            checked_files.push(skill_file.clone());
            let Ok(meta) = fs::symlink_metadata(&skill_file) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                result.warnings.push(format!(
                    "{}: refusing symlinked SKILL.md",
                    skill_file.display()
                ));
                continue;
            }
            if !meta.file_type().is_file() {
                continue;
            }
            let metadata = match read_metadata_cached(&skill_file) {
                Ok(metadata) => metadata,
                Err(error) => {
                    result
                        .warnings
                        .push(format!("{}: {error}", skill_file.display()));
                    continue;
                }
            };
            let skill = SkillEntry {
                name: metadata.name.clone(),
                path,
                metadata,
            };
            if !seen_names.insert(skill.name.clone()) {
                result.shadowed_entries.push(skill);
            } else {
                result.active_entries.push(skill);
            }
        }
    }
    result
        .active_entries
        .sort_by(|left, right| left.name.cmp(&right.name));
    result
        .shadowed_entries
        .sort_by(|left, right| left.name.cmp(&right.name));
    (result, checked_dirs, checked_files)
}

/// Discovers the native skill roots visible to a Slim run in `cwd`.
/// Only frontmatter metadata is read; `SKILL.md` bodies remain lazy.
pub fn discover_workspace(cwd: impl AsRef<Path>) -> io::Result<DiscoveryResult> {
    let profile = if cfg!(windows) {
        std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
    } else {
        std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    }
    .filter(|value| !value.is_empty())
    .map(PathBuf::from);
    discover_workspace_with_profile(cwd.as_ref(), profile.as_deref())
}

fn push_unique_root(roots: &mut Vec<SkillRoot>, candidate: PathBuf, priority: u8) {
    if !roots.iter().any(|root| root.path == candidate) {
        roots.push(SkillRoot::new(candidate, priority));
    }
}

fn discover_workspace_with_profile(
    cwd: &Path,
    profile: Option<&Path>,
) -> io::Result<DiscoveryResult> {
    let mut all_roots = vec![
        SkillRoot::new(cwd.join(".slim").join("skills"), 0),
        SkillRoot::new(cwd.join(".claude").join("skills"), 1),
        SkillRoot::new(cwd.join(".agents").join("skills"), 2),
        SkillRoot::new(cwd.join(".codex").join("skills"), 3),
    ];
    if let Some(profile) = profile {
        push_unique_root(&mut all_roots, profile.join(".slim").join("skills"), 10);
        push_unique_root(&mut all_roots, profile.join(".agents").join("skills"), 11);
        push_unique_root(&mut all_roots, profile.join(".codex").join("skills"), 12);
    }

    let cache_key = (cwd.to_path_buf(), profile.map(Path::to_path_buf));
    let cache = WORKSPACE_DISCOVERY_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let cached_hit = {
        let guard = cache.lock().unwrap_or_else(|p| p.into_inner());
        guard.get(&cache_key).cloned()
    };
    if let Some(entry) = cached_hit {
        let roots_match = entry
            .root_stamps
            .iter()
            .all(|(path, stamp)| path_stamp(path) == *stamp);
        if roots_match
            && entry
                .dir_stamps
                .iter()
                .all(|(path, stamp)| path_stamp(path) == *stamp)
            && entry
                .skill_stamps
                .iter()
                .all(|(path, stamp)| path_stamp(path) == *stamp)
        {
            return Ok(entry.result);
        }
    }

    let root_stamps: Vec<(PathBuf, Option<MetaStamp>)> = all_roots
        .iter()
        .map(|r| (r.path.clone(), path_stamp(&r.path)))
        .collect();
    all_roots.retain(|root| root.path.is_dir());
    let (result, checked_dirs, checked_files) = discover_with_stamps(&all_roots);
    let dir_stamps = checked_dirs
        .into_iter()
        .map(|dir| {
            let stamp = path_stamp(&dir);
            (dir, stamp)
        })
        .collect();
    let skill_stamps = checked_files
        .into_iter()
        .map(|file| {
            let stamp = path_stamp(&file);
            (file, stamp)
        })
        .collect();
    let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
    if guard.len() >= 64 {
        guard.clear();
    }
    guard.insert(
        cache_key,
        CachedWorkspaceDiscovery {
            root_stamps,
            dir_stamps,
            skill_stamps,
            result: result.clone(),
        },
    );
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::discover_workspace_with_profile;

    fn write_skill(root: &Path, name: &str, description: &str) {
        let skill = root.join(name);
        std::fs::create_dir_all(&skill).expect("skill directory");
        std::fs::write(
            skill.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\nbody\n"),
        )
        .expect("skill fixture");
    }

    use std::path::Path;

    #[test]
    fn same_named_skills_in_one_root_resolve_by_directory_name() {
        use super::{discover, SkillRoot};

        let root = std::env::temp_dir().join(format!(
            "slim-skill-order-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let skills = root.join("skills");
        for directory in ["c-dir", "a-dir", "b-dir"] {
            let skill = skills.join(directory);
            std::fs::create_dir_all(&skill).expect("skill directory");
            std::fs::write(
                skill.join("SKILL.md"),
                format!("---\nname: dup\ndescription: {directory}\n---\nbody\n"),
            )
            .expect("skill fixture");
        }

        let result = discover(&[SkillRoot::new(&skills, 0)]).expect("discover");
        let folder = |entry: &super::SkillEntry| {
            entry
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
        };
        assert_eq!(
            result.active("dup").and_then(folder).as_deref(),
            Some("a-dir")
        );
        let shadowed = result
            .shadowed("dup")
            .into_iter()
            .map(|entry| folder(entry).expect("folder name"))
            .collect::<Vec<_>>();
        assert_eq!(shadowed, ["b-dir", "c-dir"]);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn workspace_skills_override_global_skills_and_global_only_is_visible() {
        let root = std::env::temp_dir().join(format!(
            "slim-workspace-skills-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let workspace = root.join("workspace");
        let profile = root.join("profile");
        write_skill(&workspace.join(".slim/skills"), "same", "workspace");
        write_skill(&profile.join(".slim/skills"), "same", "global");
        write_skill(&profile.join(".slim/skills"), "global-only", "global");
        write_skill(
            &workspace.join(".agents/skills"),
            "agents-only",
            "workspace compat",
        );
        write_skill(
            &profile.join(".agents/skills"),
            "agents-global",
            "global compat",
        );

        write_skill(
            &workspace.join(".codex/skills"),
            "codex-only",
            "workspace codex",
        );
        write_skill(
            &workspace.join(".codex/skills"),
            "agents-only",
            "loses to .agents",
        );
        write_skill(
            &profile.join(".codex/skills"),
            "codex-global",
            "global codex",
        );
        write_skill(
            &profile.join(".codex/skills"),
            "global-only",
            "loses to .slim",
        );

        let discovery = discover_workspace_with_profile(&workspace, Some(&profile))
            .expect("workspace discovery");

        assert_eq!(
            discovery
                .active("same")
                .expect("workspace skill")
                .metadata
                .description,
            "workspace"
        );
        assert!(discovery.active("global-only").is_some());
        assert!(discovery.active("agents-only").is_some());
        assert!(discovery.active("agents-global").is_some());
        assert!(discovery.active("codex-only").is_some());
        assert!(discovery.active("codex-global").is_some());
        // Earlier roots win a name shared with `.codex`.
        assert_eq!(
            discovery
                .active("agents-only")
                .unwrap()
                .metadata
                .description,
            "workspace compat"
        );
        assert_eq!(
            discovery
                .active("global-only")
                .unwrap()
                .metadata
                .description,
            "global"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn workspace_discovery_dedups_profile_roots_and_invalidates_empty_dirs_and_warnings() {
        let root = std::env::temp_dir().join(format!(
            "slim-skill-cache-inval-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let agents = root.join(".agents/skills");
        let empty_dir = agents.join("new-skill");
        std::fs::create_dir_all(&empty_dir).unwrap();

        // When cwd == profile, `.agents/skills` must not shadow itself.
        write_skill(&agents, "self-skill", "ok");
        let first = discover_workspace_with_profile(&root, Some(&root)).unwrap();
        assert!(first.shadowed("self-skill").is_empty());

        // Adding SKILL.md later inside a previously empty subdir invalidates cache.
        write_skill(&agents, "new-skill", "added later");
        let second = discover_workspace_with_profile(&root, Some(&root)).unwrap();
        assert!(second.active("new-skill").is_some());

        // Fixing an invalid SKILL.md that produced a warning also invalidates cache.
        let broken = agents.join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("SKILL.md"), "no frontmatter").unwrap();
        let third = discover_workspace_with_profile(&root, Some(&root)).unwrap();
        assert!(third.active("broken").is_none());
        assert!(!third.warnings.is_empty());
        std::fs::write(
            broken.join("SKILL.md"),
            "---\nname: broken\ndescription: repaired\n---\nok\n",
        )
        .unwrap();
        let fourth = discover_workspace_with_profile(&root, Some(&root)).unwrap();
        assert!(fourth.active("broken").is_some());

        let _ = std::fs::remove_dir_all(&root);
    }
}
