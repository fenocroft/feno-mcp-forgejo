use anyhow::Result;
use globset::{GlobBuilder, GlobMatcher};
use pulldown_cmark::{Event, Parser};
use serde_json::Value;
use std::fmt::Write;

pub(crate) const TEXT_LIMIT: usize = 48 * 1024;

pub(crate) fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}

pub(crate) fn trim(input: &str, max: usize) -> &str {
    &input[..input.floor_char_boundary(max.min(input.len()))]
}

pub(crate) fn bounded(mut output: String, max: usize) -> String {
    const NOTE: &str = "\n[output truncated]\n";
    if output.len() > max {
        if max < NOTE.len() {
            output.truncate(output.floor_char_boundary(max));
        } else {
            output.truncate(output.floor_char_boundary(max - NOTE.len()));
            output.push_str(NOTE);
        }
    }
    output
}

pub(crate) fn markdown(input: &str, max: usize) -> String {
    let input = trim(input, max);
    let mut output = String::new();
    let mut copied = 0;
    for (event, range) in Parser::new(input).into_offset_iter() {
        if matches!(event, Event::Html(_) | Event::InlineHtml(_)) && range.start >= copied {
            output.push_str(&input[copied..range.start]);
            copied = range.end;
        }
    }
    output.push_str(&input[copied..]);
    output.retain(|c| !c.is_control() || matches!(c, '\r' | '\n' | '\t'));
    output
}

pub(crate) fn cell(input: &str) -> String {
    markdown(input, 256)
        .replace(['\n', '\r', '\t'], " ")
        .replace('|', "\\|")
}

pub(crate) fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().map(Vec::as_slice).unwrap_or(&[])
}

pub(crate) fn names(value: &Value, list_key: &str, name_key: &str) -> String {
    list(value, list_key)
        .iter()
        .take(30)
        .map(|row| cell(text(row, name_key)))
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn matcher(glob: &str) -> Result<GlobMatcher> {
    Ok(GlobBuilder::new(glob)
        .literal_separator(true)
        .build()?
        .compile_matcher())
}

// Git emits C-quoted paths for special bytes; unquoted names can contain spaces.
fn git_path(raw: &str) -> String {
    let raw = raw.trim_end_matches(['\r', '\n', '\t']);
    let Some(quoted) = raw.strip_prefix('"').and_then(|raw| raw.strip_suffix('"')) else {
        return raw.into();
    };
    let mut bytes = Vec::new();
    let mut input = quoted.bytes();
    while let Some(b) = input.next() {
        match (b, input.clone().next()) {
            (b'\\', Some(b'0'..=b'3')) => {
                let mut value = input.next().unwrap() - b'0';
                for _ in 0..2 {
                    if let Some(d @ b'0'..=b'7') = input.clone().next() {
                        input.next();
                        value = value * 8 + (d - b'0');
                    }
                }
                bytes.push(value);
            }
            (b'\\', Some(_)) => bytes.push(match input.next().unwrap() {
                b't' => b'\t',
                b'n' => b'\n',
                b'r' => b'\r',
                other => other,
            }),
            _ => bytes.push(b),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn diff_paths(section: &str) -> (String, String) {
    let mut lines = section.lines();
    let header = lines.next().unwrap_or("");
    let (a, b) = header
        .strip_prefix("diff --git ")
        .and_then(|raw| {
            raw.split_once(" b/")
                .map(|(a, b)| (a.to_owned(), format!("b/{b}")))
                .or_else(|| {
                    raw.split_once(" \"b/")
                        .map(|(a, b)| (a.to_owned(), format!("\"b/{b}")))
                })
        })
        .unwrap_or_default();
    let a = git_path(&a);
    let b = git_path(&b);
    let mut old = a.strip_prefix("a/").unwrap_or(&a).to_owned();
    let mut new = b.strip_prefix("b/").unwrap_or(&b).to_owned();
    for line in lines.take_while(|line| !line.starts_with("@@")) {
        if let Some(path) = line
            .strip_prefix("rename from ")
            .or_else(|| line.strip_prefix("copy from "))
        {
            old = git_path(path);
        } else if let Some(path) = line
            .strip_prefix("rename to ")
            .or_else(|| line.strip_prefix("copy to "))
        {
            new = git_path(path);
        } else if let Some(path) = line.strip_prefix("--- ") {
            let path = git_path(path);
            old = path.strip_prefix("a/").unwrap_or(&path).into();
        } else if let Some(path) = line.strip_prefix("+++ ") {
            let path = git_path(path);
            new = path.strip_prefix("b/").unwrap_or(&path).into();
        }
    }
    (old, new)
}

pub(crate) fn diff(raw: &str, glob: Option<&GlobMatcher>, max: usize) -> String {
    let mut starts = raw
        .match_indices("\ndiff --git ")
        .map(|(i, _)| i + 1)
        .collect::<Vec<_>>();
    if raw.starts_with("diff --git ") {
        starts.insert(0, 0);
    }
    starts.push(raw.len());
    let mut output = String::new();
    let mut notes = String::new();
    for range in starts.windows(2) {
        let section = &raw[range[0]..range[1]];
        let (old, new) = diff_paths(section);
        let paths = [new.as_str(), old.as_str()];
        if let Some(glob) = glob {
            if !paths.iter().any(|path| glob.is_match(path)) {
                continue;
            }
        } else if let Some(path) = paths.iter().find(|path| {
            matches!(
                path.rsplit('/').next(),
                Some("Cargo.lock" | "package-lock.json" | "pnpm-lock.yaml" | "yarn.lock")
            )
        }) {
            let mut changes = section.lines().skip_while(|line| !line.starts_with("@@"));
            let (added, removed) = changes.by_ref().fold((0, 0), |(added, removed), line| {
                (
                    added + usize::from(line.starts_with('+')),
                    removed + usize::from(line.starts_with('-')),
                )
            });
            if notes.len() < max {
                writeln!(notes, "[omitted lockfile {path} (+{added}/-{removed}); pass path_glob={path:?} to view]").unwrap();
            }
            continue;
        }
        if output.len() < max {
            output.push_str(trim(section, max - output.len() + 1));
        }
    }
    notes.push_str(&output);
    if notes.is_empty() {
        notes.push_str("No matching diff.");
    }
    bounded(notes, max)
}
