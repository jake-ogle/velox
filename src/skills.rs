//! Skill discovery (`SKILL.md`) with progressive disclosure and project context loading.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

const MAX_SKILL_BYTES: usize = 256 * 1024;
const MAX_SKILLS: usize = 64;
const MAX_NAME_CHARS: usize = 64;
const MAX_DESC_CHARS: usize = 240;

#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub body: String,
}

fn read_regular_file_capped(path: &Path, max_bytes: usize) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max_bytes as u64 {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut buf).ok()?;
    if buf.len() > max_bytes {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn sanitize_single_line(s: &str, max_chars: usize) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_chars)
        .collect()
}

fn is_within_root(path: &Path, root_canon: &Path) -> bool {
    fs::canonicalize(path)
        .map(|p| p.starts_with(root_canon))
        .unwrap_or(false)
}

impl Skill {
    pub fn from_file(path: &Path) -> Option<Self> {
        let raw = read_regular_file_capped(path, MAX_SKILL_BYTES)?;
        let (frontmatter, body) = split_frontmatter(&raw);
        let fallback_name = path
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "skill".to_string());

        let mut name = fallback_name;
        let mut description = String::new();
        for line in frontmatter.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("name:") {
                let v = rest.trim().trim_matches(['"', '\'']);
                if !v.is_empty() {
                    name = v.to_string();
                }
            } else if let Some(rest) = trimmed.strip_prefix("description:") {
                let v = rest.trim().trim_matches(['"', '\'']);
                if !v.is_empty() {
                    description = v.to_string();
                }
            }
        }
        name = sanitize_single_line(&name, MAX_NAME_CHARS);
        if name.is_empty() {
            name = "skill".to_string();
        }
        if description.is_empty() {
            description = body
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty() && !l.starts_with('#'))
                .unwrap_or("Local skill instructions.")
                .chars()
                .take(120)
                .collect();
        }
        description = sanitize_single_line(&description, MAX_DESC_CHARS);
        Some(Self {
            name,
            description,
            path: path.to_path_buf(),
            body: body.trim().to_string(),
        })
    }
}

/// Discovers `SKILL.md` skills from project and user directories.
/// Earlier sources win on duplicate names.
/// Project-local skills must resolve within `cwd` to prevent symlink escapes.
pub fn discover_skills(cwd: &Path) -> Vec<Skill> {
    let cwd_canon = fs::canonicalize(cwd).ok();
    let mut dirs: Vec<(PathBuf, bool)> = vec![
        (cwd.join(".velox/skills"), true),
        (cwd.join(".steve/skills"), true),
        (cwd.join("skills"), true),
        (cwd.join(".claude/skills"), true),
    ];
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        let h = PathBuf::from(home);
        dirs.push((h.join(".velox/skills"), false));
        dirs.push((h.join(".steve/skills"), false));
    }

    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (dir, confine_to_cwd) in dirs {
        if out.len() >= MAX_SKILLS {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path().join("SKILL.md"))
            .filter(|p| {
                if !p.is_file() {
                    return false;
                }
                if confine_to_cwd {
                    cwd_canon
                        .as_deref()
                        .is_some_and(|root| is_within_root(p, root))
                } else {
                    true
                }
            })
            .collect();
        paths.sort();
        for path in paths {
            if out.len() >= MAX_SKILLS {
                break;
            }
            if let Some(skill) = Skill::from_file(&path)
                && seen.insert(skill.name.to_lowercase())
            {
                out.push(skill);
            }
        }
    }
    out
}

/// Loads project instruction files (`VELOX.md`, `STEVE.md`, `CLAUDE.md`, `AGENTS.md`)
/// plus modular rules from `.velox/rules/*.md` in `cwd`.
/// Files must be regular files <= 256 KB and resolve inside `cwd`.
pub fn load_project_context(cwd: &Path) -> Vec<(String, String)> {
    let Some(cwd_canon) = fs::canonicalize(cwd).ok() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for name in ["VELOX.md", "STEVE.md", "CLAUDE.md", "AGENTS.md"] {
        let p = cwd.join(name);
        if is_within_root(&p, &cwd_canon)
            && let Some(content) = read_regular_file_capped(&p, MAX_SKILL_BYTES)
        {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                out.push((name.to_string(), truncate_utf8(trimmed, 6000)));
            }
        }
    }
    let rules_dir = cwd.join(".velox/rules");
    if is_within_root(&rules_dir, &cwd_canon)
        && let Ok(entries) = fs::read_dir(&rules_dir)
    {
        let mut rule_paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension().and_then(|e| e.to_str()) == Some("md")
                    && is_within_root(p, &cwd_canon)
            })
            .collect();
        rule_paths.sort();
        for p in rule_paths.into_iter().take(8) {
            if let Some(content) = read_regular_file_capped(&p, MAX_SKILL_BYTES) {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    let fname = p
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "rule.md".to_string());
                    out.push((format!(".velox/rules/{fname}"), truncate_utf8(trimmed, 3000)));
                }
            }
        }
    }
    out
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n\n[...truncated...]", &s[..end])
}

/// Renders compact skill catalog for the system prompt (progressive disclosure).
pub fn format_skills_summary(skills: &[Skill]) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n\n# Skills\n\
         You can activate specialized workflows using `load_skill` with the skill name:\n",
    );
    for s in skills {
        out.push_str(&format!("- `{}`: {}\n", s.name, s.description));
    }
    out
}

fn split_frontmatter(raw: &str) -> (&str, &str) {
    let trimmed = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"));
    let Some(after_open) = trimmed else {
        return ("", raw);
    };
    let mut offset = 0usize;
    while let Some(rel) = after_open[offset..].find("\n---") {
        let pos = offset + rel;
        let rest_start = pos + 4;
        let tail = &after_open[rest_start..];
        if tail.is_empty() || tail.starts_with('\n') || tail.starts_with("\r\n") {
            let fm = &after_open[..pos];
            let rest = tail
                .strip_prefix('\n')
                .or_else(|| tail.strip_prefix("\r\n"))
                .unwrap_or(tail);
            return (fm, rest);
        }
        offset = rest_start;
    }
    ("", raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_skill_frontmatter() {
        let (fm, body) = split_frontmatter(
            "---\nname: rust-craft\ndescription: Clean Rust patterns\n---\n\n# Rust Craft\nKeep it minimal.\n",
        );
        assert!(fm.contains("rust-craft"));
        assert!(body.contains("# Rust Craft"));

        // Must not terminate early on `---foo`.
        let (fm2, body2) = split_frontmatter(
            "---\nname: demo\ndescription: ok\n---not-close\n---\nBody\n",
        );
        assert!(fm2.contains("---not-close"));
        assert_eq!(body2.trim(), "Body");
    }

    #[test]
    fn truncate_utf8_never_splits_multibyte_chars() {
        let s = "hello — world — ◈ velox";
        let cut = truncate_utf8(s, 8);
        assert!(cut.starts_with("hello "));
        assert!(cut.contains("[...truncated...]"));
    }

    #[test]
    fn project_context_and_skills_reject_symlink_escape_and_oversized_files() {
        let base = std::env::temp_dir().join(format!("velox_skills_sec_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let ws = base.join("ws");
        let outside = base.join("outside");
        fs::create_dir_all(ws.join(".velox/rules")).unwrap();
        fs::create_dir_all(ws.join("skills/evil")).unwrap();
        fs::create_dir_all(ws.join("skills/good")).unwrap();
        fs::create_dir_all(&outside).unwrap();

        fs::write(outside.join("secret.md"), "TOP SECRET").unwrap();
        fs::write(ws.join("skills/good/SKILL.md"), "---\nname: good\u{001b}\ndescription: hi\nthere\n---\nBody\n").unwrap();
        fs::write(ws.join(".velox/rules/big.md"), "x".repeat(MAX_SKILL_BYTES + 10)).unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret.md"), ws.join("VELOX.md")).unwrap();
            std::os::unix::fs::symlink(outside.join("secret.md"), ws.join(".velox/rules/leak.md")).unwrap();
            std::os::unix::fs::symlink(outside.join("secret.md"), ws.join("skills/evil/SKILL.md")).unwrap();
        }

        let ctx = load_project_context(&ws);
        assert!(ctx.is_empty(), "expected no escaped or oversized context, got {ctx:?}");

        let skills = discover_skills(&ws);
        let local: Vec<&Skill> = skills
            .iter()
            .filter(|s| s.path.starts_with(&ws))
            .collect();
        assert_eq!(local.len(), 1);
        assert_eq!(local[0].name, "good");
        assert!(!local[0].name.contains('\u{001b}'));

        let _ = fs::remove_dir_all(&base);
    }
}
