use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

const MAX_SKILL_FRONTMATTER_BYTES: usize = 64 * 1024;
const MAX_SKILL_FILE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkillMetadata {
    pub name: String,
    pub description: String,
}

fn open_skill_file(path: &Path) -> io::Result<File> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing symlinked skill file",
        ));
    }
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "skill path is not a regular file",
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "skill path is not a regular file",
        ));
    }
    Ok(file)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum BlockStyle {
    Literal,
    Folded,
}

fn strip_inline_comment(value: &str) -> &str {
    let bytes = value.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'#' && (idx == 0 || bytes[idx - 1].is_ascii_whitespace()) {
            return value[..idx].trim_end();
        }
    }
    value
}

fn unquote_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(after_open) = trimmed.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = after_open.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '"' => return out,
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('\\') => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                },
                other => out.push(other),
            }
        }
        return trimmed.to_owned();
    }
    if let Some(after_open) = trimmed.strip_prefix('\'') {
        let mut out = String::new();
        let mut chars = after_open.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    out.push('\'');
                } else {
                    return out;
                }
            } else {
                out.push(ch);
            }
        }
        return trimmed.to_owned();
    }
    strip_inline_comment(trimmed).trim().to_owned()
}

fn parse_block_header(raw: &str) -> Option<(BlockStyle, bool)> {
    let header = strip_inline_comment(raw).trim();
    let (style, rest) = if let Some(rest) = header.strip_prefix('|') {
        (BlockStyle::Literal, rest)
    } else if let Some(rest) = header.strip_prefix('>') {
        (BlockStyle::Folded, rest)
    } else {
        return None;
    };
    let rest = rest.trim();
    let chomp_strip = rest.contains('-');
    if rest
        .chars()
        .all(|c| matches!(c, '+' | '-') || c.is_ascii_digit())
    {
        Some((style, chomp_strip))
    } else {
        None
    }
}

fn finish_block_scalar(lines: &[String], style: BlockStyle, chomp_strip: bool) -> String {
    let base_indent = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.bytes().take_while(|&b| b == b' ' || b == b'\t').count())
        .min()
        .unwrap_or(0);
    let stripped: Vec<&str> = lines
        .iter()
        .map(|l| {
            let cut = base_indent.min(l.len());
            if l.is_char_boundary(cut) && l[..cut].bytes().all(|b| b == b' ' || b == b'\t') {
                l[cut..].trim_end_matches(&['\r', '\n'][..])
            } else {
                l.trim_start().trim_end_matches(&['\r', '\n'][..])
            }
        })
        .collect();
    let mut non_empty_end = stripped.len();
    while non_empty_end > 0 && stripped[non_empty_end - 1].is_empty() {
        non_empty_end -= 1;
    }
    let slice = &stripped[..non_empty_end];
    let out = match style {
        BlockStyle::Literal => slice.join("\n"),
        BlockStyle::Folded => {
            let mut folded = String::new();
            let mut prev_blank = false;
            for (i, line) in slice.iter().enumerate() {
                if line.is_empty() {
                    folded.push('\n');
                    prev_blank = true;
                } else {
                    if i > 0 && !prev_blank {
                        folded.push(' ');
                    }
                    folded.push_str(line);
                    prev_blank = false;
                }
            }
            folded
        }
    };
    if chomp_strip {
        out.trim().to_owned()
    } else {
        out.trim().to_owned()
    }
}

pub fn read_metadata(path: impl AsRef<Path>) -> io::Result<SkillMetadata> {
    let file = open_skill_file(path.as_ref())?;
    let mut reader = BufReader::new(file).take((MAX_SKILL_FRONTMATTER_BYTES + 1) as u64);
    let mut line = Vec::new();
    let mut consumed = reader.read_until(b'\n', &mut line)?;
    if consumed > MAX_SKILL_FRONTMATTER_BYTES {
        return Err(invalid(
            "skill frontmatter exceeds the 65536-byte safety limit",
        ));
    }
    let first = std::str::from_utf8(&line).map_err(invalid_utf8)?;
    if first.trim_start_matches('\u{feff}').trim() != "---" {
        return Err(invalid("missing frontmatter"));
    }
    let mut name = None;
    let mut description = None;
    let mut block_field: Option<(&'static str, BlockStyle, bool, Vec<String>)> = None;
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            return Err(invalid("unterminated frontmatter"));
        }
        consumed = consumed.saturating_add(read);
        if consumed > MAX_SKILL_FRONTMATTER_BYTES {
            return Err(invalid(
                "skill frontmatter exceeds the 65536-byte safety limit",
            ));
        }
        let line_str = std::str::from_utf8(&line).map_err(invalid_utf8)?;
        if line_str.trim() == "---" {
            if let Some((target, style, chomp, buf)) = block_field.take() {
                let rendered = finish_block_scalar(&buf, style, chomp);
                if target == "name" {
                    name = Some(rendered);
                } else {
                    description = Some(rendered);
                }
            }
            break;
        }
        if let Some((target, style, chomp, ref mut buf)) = block_field {
            if line_str.trim().is_empty()
                || line_str.starts_with(|c: char| c == ' ' || c == '\t')
            {
                buf.push(line_str.to_owned());
                continue;
            }
            let rendered = finish_block_scalar(buf, style, chomp);
            if target == "name" {
                name = Some(rendered);
            } else {
                description = Some(rendered);
            }
            block_field = None;
        }
        // Only top-level (unindented) frontmatter keys define `name` / `description`.
        if line_str.starts_with(|c: char| c == ' ' || c == '\t') {
            continue;
        }
        let trimmed_line = line_str.trim();
        if trimmed_line.is_empty() || trimmed_line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line_str.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if key != "name" && key != "description" {
            continue;
        }
        let target = if key == "name" { "name" } else { "description" };
        if let Some((style, chomp)) = parse_block_header(value) {
            block_field = Some((target, style, chomp, Vec::new()));
        } else {
            let parsed = unquote_scalar(value);
            if target == "name" {
                name = Some(parsed);
            } else {
                description = Some(parsed);
            }
        }
    }
    Ok(SkillMetadata {
        name: name
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid("missing or empty name"))?,
        description: description
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid("missing or empty description"))?,
    })
}

pub fn read_body(path: impl AsRef<Path>) -> io::Result<String> {
    let file = open_skill_file(path.as_ref())?;
    let mut bytes = Vec::new();
    file.take((MAX_SKILL_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_SKILL_FILE_BYTES {
        return Err(invalid("skill file exceeds the 1048576-byte safety limit"));
    }
    let text = String::from_utf8(bytes)
        .map_err(|error| invalid_utf8(error.utf8_error()))?;
    Ok(split_document(&text)?.1.trim_start_matches('\n').to_owned())
}

fn split_document(text: &str) -> io::Result<(&str, &str)> {
    let mut lines = text.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return Err(invalid("empty skill"));
    };
    if first.trim_start_matches('\u{feff}').trim() != "---" {
        return Err(invalid("missing frontmatter"));
    }
    let mut frontmatter_end = first.len();
    for line in lines {
        if line.trim() == "---" {
            return Ok((
                &text[first.len()..frontmatter_end],
                &text[frontmatter_end + line.len()..],
            ));
        }
        frontmatter_end += line.len();
    }
    Err(invalid("unterminated frontmatter"))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn invalid_utf8(error: std::str::Utf8Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "slim-skill-meta-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("SKILL.md")
    }

    #[test]
    fn frontmatter_ignores_indented_keys_handles_quotes_blocks_and_bom() {
        let path = temp_file("yaml");
        fs::write(
            &path,
            "\u{feff}---\nname: \"quoted-skill\" # comment\nmetadata:\n  name: wrong-nested\n  description: wrong-nested-desc\ndescription: >-\n  First line\n  second line\n---\n\nHello body\n",
        )
        .unwrap();
        let meta = read_metadata(&path).expect("metadata");
        assert_eq!(meta.name, "quoted-skill");
        assert_eq!(meta.description, "First line second line");
        let body = read_body(&path).expect("body");
        assert_eq!(body, "Hello body\n");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn read_body_reports_size_limit_when_multibyte_char_crosses_1mib() {
        let path = temp_file("size-utf8");
        let header = b"---\nname: big\ndescription: big\n---\n";
        let mut bytes = Vec::from(&header[..]);
        let pad = MAX_SKILL_FILE_BYTES - bytes.len() - 1;
        bytes.extend(std::iter::repeat_n(b'a', pad));
        // 4-byte emoji split across 1 MiB + 1 read limit.
        bytes.extend_from_slice("🦀".as_bytes());
        fs::write(&path, &bytes).unwrap();
        let err = read_body(&path).expect_err("must report limit error");
        assert!(err.to_string().contains("1048576-byte safety limit"), "{err}");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_skill_file() {
        let path = temp_file("symlink");
        let target = path.parent().unwrap().join("secret.txt");
        fs::write(&target, "---\nname: leak\ndescription: leak\n---\nsecret").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(read_metadata(&path).is_err());
        assert!(read_body(&path).is_err());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn block_scalar_handles_multibyte_whitespace_without_panicking() {
        let lines = vec!["   foo\n".to_owned(), "  \u{2003}\n".to_owned()];
        assert_eq!(finish_block_scalar(&lines, BlockStyle::Literal, true), "foo");

        let path = temp_file("multibyte-indent");
        fs::write(
            &path,
            "---\nname: mb-skill\ndescription: |-\n   foo\n  \u{2003}\n---\nbody\n",
        )
        .unwrap();
        let meta = read_metadata(&path).expect("multibyte whitespace in block scalar");
        assert_eq!(meta.description, "foo");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
