use std::fs;
use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(unix)]
use cap_std::fs::OpenOptionsExt;
use cap_std::fs::{Dir, OpenOptions};

use globset::{Glob, GlobSetBuilder};
use orca_core::tool_types::{ToolRequest, ToolResult};
use serde::Deserialize;
use walkdir::WalkDir;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Skill {
    pub id: String,
    pub name: String,
    pub description: String,
    pub when_to_use: Option<String>,
    pub paths: Vec<String>,
    pub source: SkillSource,
    pub path: PathBuf,
    root: Arc<SkillRoot>,
    pub body: String,
}

#[derive(Debug)]
struct SkillRoot {
    path: PathBuf,
    dir: Dir,
}

impl SkillRoot {
    fn open(path: &Path) -> std::io::Result<Self> {
        let path = path.canonicalize()?;
        let dir = Dir::open_ambient_dir(&path, cap_std::ambient_authority())?;
        Ok(Self { path, dir })
    }
}

impl PartialEq for SkillRoot {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path
    }
}

impl Eq for SkillRoot {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkillSource {
    User,
    Project,
}

impl SkillSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

#[derive(Deserialize)]
struct ReadSkillArgs {
    id: String,
}

pub fn execute_list(request: &ToolRequest, cwd: &Path) -> ToolResult {
    match discover_from_env(cwd) {
        Ok(skills) => {
            let output = format_skill_list(&skills);
            ToolResult::completed(request, output, false)
        }
        Err(error) => ToolResult::failed(request, error, None),
    }
}

pub fn execute_read(request: &ToolRequest, cwd: &Path) -> ToolResult {
    let args = match parse_read_args(request) {
        Ok(args) => args,
        Err(error) => return ToolResult::failed(request, error, None),
    };
    match discover_from_env(cwd) {
        Ok(skills) => match skills.into_iter().find(|skill| skill.id == args.id) {
            Some(skill) => ToolResult::completed(request, format_skill(&skill), false),
            None => ToolResult::failed(request, format!("unknown skill: {}", args.id), None),
        },
        Err(error) => ToolResult::failed(request, error, None),
    }
}

pub fn discover_from_env(cwd: &Path) -> Result<Vec<Skill>, String> {
    let orca_home = orca_core::home::orca_home();
    let agents_home = dirs::home_dir().map(|home| home.join(".agents"));
    discover(cwd, orca_home.as_deref(), agents_home.as_deref())
}

pub fn discover_metadata_from_env(cwd: &Path) -> Result<Vec<Skill>, String> {
    let orca_home = orca_core::home::orca_home();
    let agents_home = dirs::home_dir().map(|home| home.join(".agents"));
    discover_metadata(cwd, orca_home.as_deref(), agents_home.as_deref())
}

pub fn discover(
    cwd: &Path,
    orca_home: Option<&Path>,
    agents_home: Option<&Path>,
) -> Result<Vec<Skill>, String> {
    discover_with_body(cwd, orca_home, agents_home, true)
}

pub fn discover_metadata(
    cwd: &Path,
    orca_home: Option<&Path>,
    agents_home: Option<&Path>,
) -> Result<Vec<Skill>, String> {
    discover_with_body(cwd, orca_home, agents_home, false)
}

fn discover_with_body(
    cwd: &Path,
    orca_home: Option<&Path>,
    agents_home: Option<&Path>,
    include_body: bool,
) -> Result<Vec<Skill>, String> {
    let project_root = project_skill_root(cwd);
    let mut skills = Vec::new();
    if let Some(home) = orca_home {
        collect_skills(
            &home.join("skills"),
            SkillSource::User,
            &home.join("skills"),
            include_body,
            &mut skills,
        )?;
    }
    if let Some(home) = agents_home {
        collect_skills(
            &home.join("skills"),
            SkillSource::User,
            &home.join("skills"),
            include_body,
            &mut skills,
        )?;
    }
    if orca_home.is_some_and(|home| {
        orca_core::config::folder_trust::is_trusted_with_config_dir(&project_root, home)
            && (cwd == project_root
                || orca_core::config::folder_trust::is_trusted_with_config_dir(cwd, home))
    }) {
        collect_skills(
            &project_root.join(".orca/skills"),
            SkillSource::Project,
            &project_root,
            include_body,
            &mut skills,
        )?;
        collect_skills(
            &project_root.join(".agents/skills"),
            SkillSource::Project,
            &project_root,
            include_body,
            &mut skills,
        )?;
    }
    skills.sort_by(|left, right| {
        left.id.cmp(&right.id).then_with(|| {
            matches!(right.source, SkillSource::Project)
                .cmp(&matches!(left.source, SkillSource::Project))
        })
    });
    skills.dedup_by(|left, right| left.id == right.id);
    Ok(skills)
}

pub fn explicit_skill_prompt_block(cwd: &Path, prompt: &str) -> Result<Option<String>, String> {
    let mentioned = mentioned_skill_mentions(prompt);
    if mentioned.is_empty() {
        return Ok(None);
    }
    let skills = discover_from_env(cwd)?;
    let selected: Vec<Skill> = mentioned
        .into_iter()
        .filter_map(|(id, _)| skills.iter().find(|skill| skill.id == id).cloned())
        .collect();
    Ok(format_skills_prompt_block(&selected))
}

/// Returns `(id, arg)` pairs for every `$id` or `$id:arg` mention in `text`.
pub fn mentioned_skill_mentions(text: &str) -> Vec<(String, Option<String>)> {
    let mut result = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'$' {
            index += 1;
            continue;
        }
        index += 1;
        let start = index;
        while index < bytes.len() {
            let byte = bytes[index];
            if byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' {
                index += 1;
            } else {
                break;
            }
        }
        if index == start {
            continue;
        }
        let id = text[start..index].to_string();
        // optional `:arg` suffix
        let arg = if index < bytes.len() && bytes[index] == b':' {
            let arg_start = index + 1;
            let mut arg_end = arg_start;
            while arg_end < bytes.len() && bytes[arg_end] != b' ' && bytes[arg_end] != b'\n' {
                arg_end += 1;
            }
            index = arg_end;
            if arg_end > arg_start {
                Some(text[arg_start..arg_end].to_string())
            } else {
                None
            }
        } else {
            None
        };
        if seen.insert(id.clone()) {
            result.push((id, arg));
        }
    }
    result
}

pub fn mentioned_skill_ids(text: &str) -> Vec<String> {
    mentioned_skill_mentions(text)
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

pub fn format_skills_prompt_block(skills: &[Skill]) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    let mut block = String::from("<skills>\n");
    for skill in skills {
        block.push_str(&format!(
            r#"<skill id="{}" name="{}" source="{}" path="{}">"#,
            escape_attr(&skill.id),
            escape_attr(&skill.name),
            skill.source.as_str(),
            escape_attr(&skill.path.display().to_string())
        ));
        block.push('\n');
        if let Some(when) = &skill.when_to_use {
            block.push_str(&format!("When to use: {}\n", escape_skill_text(when)));
        }
        let body = escape_skill_text(&skill.body);
        block.push_str(&body);
        if !body.ends_with('\n') {
            block.push('\n');
        }
        block.push_str("</skill>\n");
    }
    block.push_str("</skills>");
    Some(block)
}

fn collect_skills(
    skills_dir: &Path,
    source: SkillSource,
    allowed_root: &Path,
    include_body: bool,
    skills: &mut Vec<Skill>,
) -> Result<(), String> {
    if !skills_dir.is_dir() {
        return Ok(());
    }
    let root = Arc::new(SkillRoot::open(allowed_root).map_err(|error| error.to_string())?);
    let entries = fs::read_dir(skills_dir).map_err(|error| {
        format!(
            "failed to read skills dir {}: {error}",
            skills_dir.display()
        )
    })?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(id) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !valid_skill_id(id) {
            continue;
        }
        let skill_path = path.join("SKILL.md");
        if !skill_path.is_file() {
            continue;
        }
        let parsed = if include_body {
            parse_skill(id, source, &skill_path, &root)
        } else {
            parse_skill_metadata(id, source, &skill_path, &root)
        };
        if let Ok(skill) = parsed {
            if source == SkillSource::Project
                && !skill.paths.is_empty()
                && !paths_match(&skill.paths, &root.path)
            {
                continue;
            }
            skills.push(skill);
        }
    }
    Ok(())
}

fn paths_match(patterns: &[String], root: &Path) -> bool {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        if let Ok(glob) = Glob::new(pat) {
            builder.add(glob);
        }
    }
    let Ok(set) = builder.build() else {
        return true;
    };
    WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_str().unwrap_or("");
            !matches!(
                name,
                "target" | "node_modules" | ".git" | "dist" | ".next" | "build"
            )
        })
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .any(|e| {
            let rel = e.path().strip_prefix(root).unwrap_or(e.path());
            set.is_match(rel)
        })
}

fn open_skill(path: &Path, root: &SkillRoot) -> Result<cap_std::fs::File, String> {
    let unavailable = |_| "The skill file could not be opened.".to_owned();
    let resolved = path.canonicalize().map_err(unavailable)?;
    let relative = resolved
        .strip_prefix(&root.path)
        .map_err(|_| "The skill file is outside its allowed root.".to_owned())?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let file = root
        .dir
        .open_with(relative, &options)
        .map_err(unavailable)?;
    if !file.metadata().map_err(unavailable)?.is_file() {
        return Err("The skill file could not be opened.".into());
    }
    Ok(file)
}

pub fn read_skill_preview(skill: &Skill) -> Result<String, String> {
    const MAX_BYTES: u64 = 16 * 1024;
    const MAX_LINES: usize = 40;
    let file = open_skill(&skill.path, &skill.root)?;
    let mut reader = std::io::BufReader::new(file.take(MAX_BYTES));
    let mut bytes = Vec::new();
    for _ in 0..MAX_LINES {
        if reader
            .read_until(b'\n', &mut bytes)
            .map_err(|_| "The skill file could not be read.")?
            == 0
        {
            break;
        }
    }
    let content = String::from_utf8_lossy(&bytes);
    let (frontmatter, body) = split_frontmatter(&content);
    if frontmatter.is_none() && content.lines().next() == Some("---") {
        return Ok(String::new());
    }
    Ok(body.to_owned())
}

fn parse_skill(
    id: &str,
    source: SkillSource,
    path: &Path,
    root: &Arc<SkillRoot>,
) -> Result<Skill, String> {
    let mut content = String::new();
    open_skill(path, root)?
        .read_to_string(&mut content)
        .map_err(|error| format!("failed to read skill {}: {error}", path.display()))?;
    let (frontmatter, body) = split_frontmatter(&content);
    let (name, description, when_to_use, paths) = parse_frontmatter(frontmatter);
    Ok(Skill {
        id: id.to_string(),
        name: name.unwrap_or_else(|| id.to_string()),
        description: description.unwrap_or_default(),
        when_to_use,
        paths,
        source,
        path: path.to_path_buf(),
        root: Arc::clone(root),
        body: body.trim().to_string(),
    })
}

fn parse_skill_metadata(
    id: &str,
    source: SkillSource,
    path: &Path,
    root: &Arc<SkillRoot>,
) -> Result<Skill, String> {
    const MAX_FRONTMATTER_BYTES: usize = 64 * 1024;

    let file = open_skill(path, root)?;
    let mut lines = std::io::BufReader::new(file.take(MAX_FRONTMATTER_BYTES as u64)).lines();
    let frontmatter = if lines
        .next()
        .transpose()
        .map_err(|error| format!("failed to read skill metadata {}: {error}", path.display()))?
        == Some("---".to_string())
    {
        let mut frontmatter = String::new();
        let mut closed = false;
        for line in lines {
            let line = line.map_err(|error| {
                format!("failed to read skill metadata {}: {error}", path.display())
            })?;
            if line == "---" {
                closed = true;
                break;
            }
            if frontmatter.len().saturating_add(line.len()) > MAX_FRONTMATTER_BYTES {
                break;
            }
            frontmatter.push_str(&line);
            frontmatter.push('\n');
        }
        closed.then_some(frontmatter)
    } else {
        None
    };
    let (name, description, when_to_use, paths) = parse_frontmatter(frontmatter.as_deref());
    Ok(Skill {
        id: id.to_string(),
        name: name.unwrap_or_else(|| id.to_string()),
        description: description.unwrap_or_default(),
        when_to_use,
        paths,
        source,
        path: path.to_path_buf(),
        root: Arc::clone(root),
        body: String::new(),
    })
}

fn split_frontmatter(content: &str) -> (Option<&str>, &str) {
    let mut lines = content.split_inclusive('\n');
    if !matches!(lines.next(), Some("---\n" | "---\r\n")) {
        return (None, content);
    }
    let start = content.len() - lines.clone().map(str::len).sum::<usize>();
    let mut end = start;
    for line in lines {
        if matches!(line, "---\n" | "---\r\n" | "---") {
            return (Some(&content[start..end]), &content[end + line.len()..]);
        }
        end += line.len();
    }
    (None, content)
}

fn parse_frontmatter(
    frontmatter: Option<&str>,
) -> (Option<String>, Option<String>, Option<String>, Vec<String>) {
    let mut name = None;
    let mut description = None;
    let mut when_to_use = None;
    let mut paths = Vec::new();
    let Some(frontmatter) = frontmatter else {
        return (name, description, when_to_use, paths);
    };
    let mut in_paths = false;
    for line in frontmatter.lines() {
        if in_paths {
            let trimmed = line.trim();
            if trimmed.starts_with('-') {
                let pat = trimmed
                    .trim_start_matches('-')
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .to_string();
                if !pat.is_empty() {
                    paths.push(pat);
                }
                continue;
            } else {
                in_paths = false;
            }
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().trim_matches('"').to_string();
        match key.trim() {
            "name" => name = Some(value),
            "description" => description = Some(value),
            "when_to_use" => when_to_use = Some(value),
            "paths" => in_paths = true,
            _ => {}
        }
    }
    (name, description, when_to_use, paths)
}

fn format_skill_list(skills: &[Skill]) -> String {
    if skills.is_empty() {
        return "(no skills found)".to_string();
    }
    skills
        .iter()
        .map(|skill| {
            format!(
                "{} [{}] - {}",
                skill.id,
                skill.source.as_str(),
                if skill.description.is_empty() {
                    &skill.name
                } else {
                    &skill.description
                }
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_skill(skill: &Skill) -> String {
    format!(
        "# {}\nsource: {}\nid: {}\npath: {}\n\n{}",
        skill.name,
        skill.source.as_str(),
        skill.id,
        skill.path.display(),
        skill.body
    )
}

fn parse_read_args(request: &ToolRequest) -> Result<ReadSkillArgs, String> {
    let raw = request
        .raw_arguments
        .as_deref()
        .ok_or_else(|| "missing read_skill arguments JSON".to_string())?;
    let args: ReadSkillArgs = serde_json::from_str(raw)
        .map_err(|error| format!("invalid read_skill arguments JSON: {error}"))?;
    if args.id.trim().is_empty() {
        return Err("missing required read_skill argument: id".to_string());
    }
    Ok(args)
}

fn valid_skill_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

pub fn project_skill_root(cwd: &Path) -> PathBuf {
    let workspace = canonical_or_self(cwd);
    workspace
        .ancestors()
        .find(|candidate| candidate.join(".git").exists())
        .unwrap_or(&workspace)
        .to_path_buf()
}

fn canonical_or_self(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn escape_attr(value: &str) -> String {
    escape_skill_text(value).replace('"', "&quot;")
}

fn escape_skill_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn preview_stays_with_the_skills_directory_it_discovered() {
        let home = tempfile::tempdir().unwrap();
        let directory = home.path().join("skills");
        let file = directory.join("demo/SKILL.md");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "Original instructions").unwrap();
        let discovered = discover_metadata(home.path(), Some(home.path()), None).unwrap();
        fs::rename(&directory, home.path().join("original-skills")).unwrap();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "Replacement instructions").unwrap();
        assert_eq!(
            read_skill_preview(&discovered[0]).unwrap(),
            "Original instructions"
        );
    }

    #[cfg(unix)]
    #[test]
    fn user_skill_discovery_skips_links_outside_the_skills_directory() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("SKILL.md"), "Outside fixture").unwrap();
        for name in ["orca", "agents"] {
            let root = home.path().join(name).join("skills");
            fs::create_dir_all(&root).unwrap();
            std::os::unix::fs::symlink(outside.path(), root.join("outside")).unwrap();
        }
        for include_body in [false, true] {
            let skills = discover_with_body(
                home.path(),
                Some(&home.path().join("orca")),
                Some(&home.path().join("agents")),
                include_body,
            )
            .unwrap();
            assert!(skills.is_empty(), "{skills:?}");
        }
    }

    use super::*;

    fn trust_project(home: &Path, project: &Path) {
        orca_core::config::folder_trust::set_trust_with_config_dir(
            project,
            home,
            orca_core::config::folder_trust::TrustLevel::Trusted,
        )
        .unwrap();
    }

    #[test]
    fn a_project_skill_wins_over_a_user_skill() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        write_skill(
            &home.path().join("skills/review"),
            "Review",
            "User description",
            "User body",
        );
        write_skill(
            &project.path().join(".orca/skills/review"),
            "Review",
            "Project description",
            "Project body",
        );
        trust_project(home.path(), project.path());

        let metadata = discover_metadata(project.path(), Some(home.path()), None).unwrap();
        assert_eq!(metadata.len(), 1);
        assert_eq!(metadata[0].description, "Project description");
        let skills = discover(project.path(), Some(home.path()), None).unwrap();
        assert_eq!(skills[0].body, "Project body");
    }

    #[test]
    fn skills_are_found_from_the_git_root() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let subcrate = project.path().join("crates/child");
        fs::create_dir_all(&subcrate).unwrap();
        fs::write(project.path().join(".git"), "gitdir: ../worktrees/example").unwrap();
        fs::write(subcrate.join("Cargo.toml"), "[package]\nname = \"child\"\n").unwrap();
        write_skill(
            &project.path().join(".orca/skills/review"),
            "Review",
            "Project skill",
            "Project body",
        );
        trust_project(home.path(), project.path());

        let skills = discover(&subcrate, Some(home.path()), None).unwrap();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].id, "review");
    }

    #[test]
    fn skills_respect_an_untrusted_subdirectory() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let child = project.path().join("child");
        fs::create_dir(&child).unwrap();
        fs::create_dir(project.path().join(".git")).unwrap();
        write_skill(
            &project.path().join(".orca/skills/review"),
            "Review",
            "Project skill",
            "Project body",
        );
        trust_project(home.path(), project.path());
        orca_core::config::folder_trust::set_trust_with_config_dir(
            &child,
            home.path(),
            orca_core::config::folder_trust::TrustLevel::Untrusted,
        )
        .unwrap();
        assert!(
            discover(&child, Some(home.path()), None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn discovers_user_and_project_skills_with_frontmatter() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        fs::write(
            project.path().join("Cargo.toml"),
            "[package]\nname = \"x\"\n",
        )
        .unwrap();
        write_skill(
            &home.path().join("skills/debugging"),
            "Debugging",
            "Find root causes",
            "Use logs first.",
        );
        write_skill(
            &project.path().join(".orca/skills/review"),
            "Review",
            "Review code safely",
            "Read the diff.",
        );
        trust_project(home.path(), project.path());

        let skills = discover(project.path(), Some(home.path()), None).unwrap();

        assert!(skills.iter().any(|skill| skill.id == "debugging"));
        assert!(skills.iter().any(|skill| skill.id == "review"));
        assert!(
            skills
                .iter()
                .any(|skill| skill.description == "Review code safely")
        );
    }

    #[test]
    fn discovers_user_skills_from_agents_skills_dir() {
        let agents_home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        write_skill(
            &agents_home.path().join("skills/lint"),
            "Lint",
            "Run linter",
            "Run cargo clippy.",
        );

        let skills = discover(project.path(), None, Some(agents_home.path())).unwrap();

        assert!(skills.iter().any(|s| s.id == "lint"));
    }

    #[test]
    fn metadata_discovery_reads_frontmatter_without_loading_body() {
        let agents_home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        write_skill(
            &agents_home.path().join("skills/lint"),
            "Lint",
            "Run linter",
            &"large body ".repeat(10_000),
        );

        let skill = discover_metadata(project.path(), None, Some(agents_home.path()))
            .unwrap()
            .into_iter()
            .find(|skill| skill.id == "lint")
            .unwrap();

        assert_eq!(skill.name, "Lint");
        assert_eq!(skill.description, "Run linter");
        assert!(skill.body.is_empty());
    }

    #[test]
    fn discovers_project_skills_from_agents_skills_dir() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        fs::write(
            project.path().join("Cargo.toml"),
            "[package]\nname = \"x\"\n",
        )
        .unwrap();
        write_skill(
            &project.path().join(".agents/skills/lint"),
            "Lint",
            "Run linter",
            "Run cargo clippy.",
        );
        trust_project(home.path(), project.path());

        let skills = discover(project.path(), Some(home.path()), None).unwrap();

        assert!(skills.iter().any(|s| s.id == "lint"));
    }

    #[test]
    fn orca_skills_take_priority_over_agents_skills_on_same_id() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        fs::write(
            project.path().join("Cargo.toml"),
            "[package]\nname = \"x\"\n",
        )
        .unwrap();
        write_skill(
            &project.path().join(".orca/skills/review"),
            "Review",
            "orca version",
            "orca body",
        );
        write_skill(
            &project.path().join(".agents/skills/review"),
            "Review",
            "agents version",
            "agents body",
        );
        trust_project(home.path(), project.path());

        let skills = discover(project.path(), Some(home.path()), None).unwrap();
        let review: Vec<_> = skills.iter().filter(|s| s.id == "review").collect();

        assert_eq!(review.len(), 1);
        assert_eq!(review[0].description, "orca version");
    }

    #[test]
    fn untrusted_project_skills_are_not_discovered() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        fs::write(
            project.path().join("Cargo.toml"),
            "[package]\nname = \"x\"\n",
        )
        .unwrap();
        write_skill(
            &project.path().join(".orca/skills/review"),
            "Review",
            "project skill",
            "untrusted body",
        );

        let skills = discover(project.path(), Some(home.path()), None).unwrap();

        assert!(!skills.iter().any(|skill| skill.id == "review"));
    }

    #[test]
    fn read_skill_formats_body_without_frontmatter() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        write_skill(
            &home.path().join("skills/debugging"),
            "Debugging",
            "Find root causes",
            "Use logs first.",
        );

        let skill = discover(project.path(), Some(home.path()), None)
            .unwrap()
            .into_iter()
            .find(|skill| skill.id == "debugging")
            .unwrap();

        let formatted = format_skill(&skill);
        assert!(formatted.contains("# Debugging"));
        assert!(formatted.contains("Use logs first."));
        assert!(!formatted.contains("---"));
    }

    #[test]
    fn mentioned_skill_ids_deduplicates_in_mention_order() {
        let ids = mentioned_skill_ids("use $review then $debugging and $review again");

        assert_eq!(ids, vec!["review", "debugging"]);
    }

    #[test]
    fn format_skills_prompt_block_includes_skill_body() {
        let skill = Skill {
            id: "debugging".to_string(),
            name: "Debugging".to_string(),
            description: "Find root causes".to_string(),
            when_to_use: None,
            paths: vec![],
            source: SkillSource::User,
            path: std::env::temp_dir().join("SKILL.md"),
            root: Arc::new(SkillRoot::open(tempfile::tempdir().unwrap().path()).unwrap()),
            body: "Use logs first.".to_string(),
        };

        let block = format_skills_prompt_block(&[skill]).expect("skill block");

        assert!(block.contains(r#"<skill id="debugging""#));
        assert!(block.contains("Use logs first."));
    }

    fn write_skill(dir: &Path, name: &str, description: &str, body: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}\n"),
        )
        .unwrap();
    }
}
