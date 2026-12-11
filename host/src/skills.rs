//! Skills are files on disk, not a protocol.
//!
//! A skill is a directory holding a `SKILL.md` whose frontmatter names it and says when to
//! use it. The host does not inject them: it scans `$ORBIT_SKILLS` (default `/skills`) once
//! per session and writes one index into that session's directory. The model-facing prompt
//! carries a single line pointing at that file — a large static prefix is a measured
//! disadvantage (bench/COMPARE.md), and what to read is the model's decision.

use std::fs;
use std::path::{Path, PathBuf};

/// Where read-only skills are mounted.
pub const DEFAULT_SKILLS_DIR: &str = "/skills";

/// One skill, as the index describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// Absolute path of the `SKILL.md`, so the model can open it with any command.
    pub path: PathBuf,
}

/// The directory skills are read from: `$ORBIT_SKILLS`, else [`DEFAULT_SKILLS_DIR`].
pub fn skills_dir() -> PathBuf {
    std::env::var_os("ORBIT_SKILLS")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SKILLS_DIR))
}

/// Where the index lives inside a session directory (the same `$ORBIT_SESSION_DIR` the
/// model's commands inherit).
pub fn index_path(session_dir: &Path) -> PathBuf {
    session_dir.join("skills").join("index.json")
}

/// Scan a skills directory and return what is there, sorted by name.
///
/// Only a directory with a readable `SKILL.md` counts. A directory without one, a
/// `SKILL.md` that is itself a directory, or a file that cannot be read is skipped, because
/// a half-mounted volume must cost no session. A directory that cannot be scanned at all is
/// the only `Err`, so the caller can decide not to publish a misleading empty index.
pub fn discover(dir: &Path) -> Result<Vec<Skill>, String> {
    let entries =
        fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    let mut skills = Vec::new();
    for skill_dir in dirs {
        let file = skill_dir.join("SKILL.md");
        if !file.is_file() {
            continue;
        }
        match read_skill(&skill_dir, &file) {
            Ok(skill) => skills.push(skill),
            Err(e) => eprintln!("orbitd: skills: skipping {}: {e}", file.display()),
        }
    }
    skills.sort_by(|a, b| (&a.name, &a.path).cmp(&(&b.name, &b.path)));
    Ok(skills)
}

/// Write `<session_dir>/skills/index.json` for the skills mounted for this process.
///
/// Returns how many skills were indexed. Every failure of discovery or parsing is soft: it
/// is reported on stderr and the session continues with whatever was readable. A failure to
/// write the file itself is returned as `Err` so the caller can say so, but the caller must
/// still not stop the session: the index is an aid, never a prerequisite.
pub fn generate_index(session_dir: &Path) -> Result<usize, String> {
    let dir = skills_dir();
    // Nothing mounted: nothing to index, and nothing is written, so a run that never uses
    // skills leaves its session directory exactly as it was.
    if !dir.exists() {
        return Ok(0);
    }

    let skills = match discover(&dir) {
        Ok(skills) => skills,
        Err(e) => {
            eprintln!("orbitd: skills: {e} (continuing without a skill index)");
            return Ok(0);
        }
    };
    let text = index_json(&skills)?;

    let out = index_path(session_dir);
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    fs::write(&out, text).map_err(|e| format!("cannot write {}: {e}", out.display()))?;
    Ok(skills.len())
}

/// The index document. Written by hand rather than through a JSON map so the fields appear
/// in the order the prompt names them — `{"name", "description", "path"}` — which is also
/// the order a person reading the file expects.
fn index_json(skills: &[Skill]) -> Result<String, String> {
    let mut text = String::from("[");
    for (i, skill) in skills.iter().enumerate() {
        if i > 0 {
            text.push(',');
        }
        text.push_str("\n  {\"name\": ");
        text.push_str(&quote(&skill.name)?);
        text.push_str(", \"description\": ");
        text.push_str(&quote(&skill.description)?);
        text.push_str(", \"path\": ");
        text.push_str(&quote(&skill.path.to_string_lossy())?);
        text.push('}');
    }
    if !skills.is_empty() {
        text.push('\n');
    }
    text.push_str("]\n");
    Ok(text)
}

/// One JSON string literal, escaped by serde so a description can hold anything.
fn quote(value: &str) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| format!("cannot encode a JSON string: {e}"))
}

/// Read one `SKILL.md` into a [`Skill`] entry.
fn read_skill(skill_dir: &Path, file: &Path) -> Result<Skill, String> {
    let text = fs::read_to_string(file).map_err(|e| format!("cannot read: {e}"))?;
    let front = frontmatter(&text);
    // The directory name is the fallback the file convention itself implies, so a skill
    // with no (or broken) frontmatter is still usable.
    let fallback = skill_dir
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    let name = front
        .name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(fallback);
    Ok(Skill {
        name: name.trim().to_string(),
        description: front.description.unwrap_or_default().trim().to_string(),
        path: absolute(file),
    })
}

/// The two fields the index needs from a `SKILL.md` frontmatter block.
#[derive(Debug, Default, PartialEq, Eq)]
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
}

/// Parse the leading `---` block line by line. This is deliberately not YAML: only `name:`
/// and `description:` are read, the first value wins, and anything unrecognised is ignored.
/// A YAML block scalar (`|`, `>`, `|-`, `>-`) is accepted because real `SKILL.md` files use
/// it for a long description; it stays a line-based fold, not a YAML parser.
fn frontmatter(text: &str) -> Frontmatter {
    let mut front = Frontmatter::default();
    let lines: Vec<&str> = text.lines().collect();
    if lines.first().map(|line| line.trim()) != Some("---") {
        return front;
    }
    let mut i = 1;
    while i < lines.len() {
        let line = lines[i];
        if line.trim() == "---" {
            break;
        }
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        let Some((key, rest)) = line.split_once(':') else {
            i += 1;
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let mut value = rest.trim().to_string();
        if is_block_scalar(&value) {
            let folded = value.starts_with('>');
            let mut parts: Vec<String> = Vec::new();
            i += 1;
            while i < lines.len() && lines[i].trim() != "---" {
                let body = lines[i];
                // The block ends at the first line that is not indented deeper than the key.
                if !body.trim().is_empty() && !body.starts_with([' ', '\t']) {
                    break;
                }
                parts.push(body.trim().to_string());
                i += 1;
            }
            value = if folded {
                parts.join(" ").trim().to_string()
            } else {
                parts.join("\n").trim().to_string()
            };
        } else {
            value = unquote(value);
            i += 1;
        }
        match key.as_str() {
            "name" if front.name.is_none() => front.name = Some(value),
            "description" if front.description.is_none() => front.description = Some(value),
            _ => {}
        }
    }
    front
}

/// `|`, `>`, and their chomping variants: the value is on the lines that follow.
fn is_block_scalar(value: &str) -> bool {
    matches!(value, "|" | ">" | "|-" | ">-" | "|+" | ">+")
}

/// Strip one pair of matching quotes, which YAML permits around a plain scalar.
fn unquote(value: String) -> String {
    let bytes = value.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
    {
        return value[1..value.len() - 1].to_string();
    }
    value
}

/// The path the index publishes: canonical when possible, absolute otherwise.
fn absolute(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_reads_name_and_description() {
        let front = frontmatter("---\nname: hello\ndescription: say \"hi\": always\n---\nbody\n");
        assert_eq!(front.name.as_deref(), Some("hello"));
        assert_eq!(front.description.as_deref(), Some("say \"hi\": always"));
    }

    #[test]
    fn frontmatter_accepts_a_folded_description() {
        let front = frontmatter("---\nname: x\ndescription: >-\n  first line\n  second line\n---\n");
        assert_eq!(front.description.as_deref(), Some("first line second line"));
    }

    #[test]
    fn frontmatter_is_absent_without_an_opening_marker() {
        assert_eq!(frontmatter("# no frontmatter\n"), Frontmatter::default());
    }

    #[test]
    fn frontmatter_ignores_unknown_keys() {
        let front = frontmatter("---\nlicense: MIT\nname: y\n---\n");
        assert_eq!(front.name.as_deref(), Some("y"));
        assert_eq!(front.description, None);
    }
}
