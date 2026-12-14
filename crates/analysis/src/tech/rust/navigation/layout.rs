//! Conventional Cargo target roots and candidate module paths. A declaration verifies each attachment.

#[derive(Clone, Debug, Default)]
pub(super) struct Layout {
    pub(super) directory: String,
    pub(super) modern_imports: bool,
    pub(super) roots: Vec<String>,
    pub(super) modules: std::collections::BTreeMap<String, Vec<String>>,
}

impl Layout {
    pub(super) fn for_origin(path: &str) -> Self {
        let (directory, relative) = if let Some((prefix, file)) = path.rsplit_once("/src/") {
            (format!("{prefix}/src/"), file)
        } else if let Some(file) = path.strip_prefix("src/") {
            (String::from("src/"), file)
        } else {
            (String::new(), path)
        };
        let (parent, name) = relative.rsplit_once('/').unwrap_or(("", relative));
        let target_directory = |dir: &str| {
            if directory.is_empty() {
                matches!(
                    dir.rsplit('/').next(),
                    Some("examples" | "tests" | "benches")
                )
            } else {
                dir == "bin"
            }
        };
        let standalone = target_directory(parent)
            || (name == "main.rs"
                && parent
                    .rsplit_once('/')
                    .is_some_and(|(dir, _)| target_directory(dir)));
        if standalone || matches!(relative, "lib.rs" | "main.rs") {
            return Self::target(path);
        }
        Self {
            roots: vec![format!("{directory}lib.rs"), format!("{directory}main.rs")],
            directory,
            ..Self::default()
        }
    }

    pub(super) fn segments(&self, path: &str) -> Vec<String> {
        if let Some(segments) = self.modules.get(path) {
            return segments.clone();
        }
        if self.roots.iter().any(|root| root == path) {
            return Vec::new();
        }
        let relative = path
            .strip_prefix(&self.directory)
            .unwrap_or(path)
            .trim_end_matches(".rs");
        let mut segments: Vec<_> = relative.split('/').map(str::to_string).collect();
        if segments.last().is_some_and(|s| s == "mod") {
            segments.pop();
        }
        segments
    }
}

impl Layout {
    pub(super) fn target(path: &str) -> Self {
        Self {
            directory: path
                .rsplit_once('/')
                .map_or_else(String::new, |(dir, _)| format!("{dir}/")),
            roots: vec![path.to_owned()],
            ..Self::default()
        }
    }
}

const KINDS: [(&str, &str, &str); 4] = [
    ("bin", "autobins", "src/bin"),
    ("test", "autotests", "tests"),
    ("example", "autoexamples", "examples"),
    ("bench", "autobenches", "benches"),
];

pub(super) fn manifest(source: &str) -> Option<toml_edit::Document<&str>> {
    (source.len() <= 64 * 1024)
        .then(|| crate::counters::cargo::parse(source))
        .flatten()
}

pub(super) fn directories(path: &str, source: &str) -> Option<Vec<String>> {
    let prefix = path.strip_suffix("Cargo.toml")?;
    let document = manifest(source)?;
    let mut out = Vec::new();
    for (kind, flag, dir) in KINDS {
        if auto(&document, kind, flag, true)? {
            out.push(format!("{prefix}{dir}"));
        }
    }
    Some(out)
}

pub(super) fn modern_edition(edition: &str) -> Option<bool> {
    match edition {
        "2015" => Some(false),
        "2018" | "2021" | "2024" => Some(true),
        _ => None,
    }
}

fn auto(
    doc: &toml_edit::Document<&str>,
    kind: &str,
    flag: &str,
    inherited_modern: bool,
) -> Option<bool> {
    let package = doc.get("package")?.as_table_like()?;
    if let Some(value) = package.get(flag) {
        return value.as_bool();
    }
    if doc.get(kind).is_none() {
        return Some(true);
    }
    // In the 2015 edition an explicit target disables this kind's automatic discovery.
    package_modern(package, inherited_modern)
}

fn package_modern(package: &dyn toml_edit::TableLike, inherited_modern: bool) -> Option<bool> {
    match package.get("edition") {
        None => Some(false),
        Some(value) if crate::deps::inherits(value) => Some(inherited_modern),
        Some(value) => value.as_str().and_then(modern_edition),
    }
}

/// Candidate target files in one pinned Cargo package.
pub(super) fn targets<'a>(
    work: &super::Work,
    manifest: &str,
    source: &str,
    entries: impl Iterator<Item = &'a str>,
    inherited_modern: bool,
) -> Option<Vec<(String, bool)>> {
    use std::collections::BTreeSet;
    let prefix = manifest.strip_suffix("Cargo.toml")?;
    let document = self::manifest(source)?;
    let package = document.get("package")?.as_table_like()?;
    let package_name = package.get("name")?.as_str()?;
    let package_modern = package_modern(package, inherited_modern)?;
    let entries: Vec<_> = entries.filter_map(|p| p.strip_prefix(prefix)).collect();
    let mut roots = BTreeSet::new();
    let mut add = |relative: &str, edition: Option<&toml_edit::Item>| -> Option<()> {
        let directory = prefix.trim_end_matches('/');
        let path = relative_to(directory, relative, directory)?;
        if roots.len() >= 24 {
            return None;
        }
        let modern = match edition {
            Some(edition) => modern_edition(edition.as_str()?)?,
            None => package_modern,
        };
        roots.insert((path, modern));
        Some(())
    };
    match package.get("build") {
        None => add("build.rs", None)?,
        Some(value) if value.as_bool() == Some(false) => {}
        Some(value) if value.as_bool() == Some(true) => add("build.rs", None)?,
        Some(value) => add(value.as_str()?, None)?,
    }
    if let Some(lib) = document.get("lib") {
        add(
            lib.as_table_like()?
                .get("path")
                .map(|v| v.as_str())
                .unwrap_or(Some("src/lib.rs"))?,
            lib.get("edition"),
        )?;
    } else if package
        .get("autolib")
        .map(|v| v.as_bool())
        .unwrap_or(Some(true))?
    {
        add("src/lib.rs", None)?;
    }
    for (kind, flag, directory) in KINDS {
        let table = document.get(kind);
        let explicit = table.and_then(|v| v.as_array_of_tables());
        if table.is_some() && explicit.is_none() {
            return None;
        }
        let mut names = BTreeSet::new();
        if let Some(targets) = explicit {
            for target in targets {
                work.visit().then_some(())?;
                let name = target.get("name")?.as_str()?;
                if !names.insert(name) || name.contains('/') {
                    return None;
                }
                let edition = target.get("edition");
                if let Some(path) = target.get("path") {
                    add(path.as_str()?, edition)?;
                } else {
                    if kind == "bin" && name == package_name {
                        add("src/main.rs", edition)?;
                    }
                    add(&format!("{directory}/{name}.rs"), edition)?;
                    add(&format!("{directory}/{name}/main.rs"), edition)?;
                }
            }
        }
        if !auto(&document, kind, flag, inherited_modern)? {
            continue;
        }
        if kind == "bin" && !names.contains(package_name) {
            add("src/main.rs", None)?;
        }
        for relative in &entries {
            work.visit().then_some(())?;
            let Some(tail) = relative
                .strip_prefix(directory)
                .and_then(|s| s.strip_prefix('/'))
            else {
                continue;
            };
            let Some(name) = tail
                .strip_suffix("/main.rs")
                .or_else(|| tail.strip_suffix(".rs"))
            else {
                continue;
            };
            if !name.is_empty()
                && !name.starts_with('.')
                && !name.contains('/')
                && !names.contains(name)
            {
                add(relative, None)?;
            }
        }
    }
    Some(roots.into_iter().collect())
}

// Parent components can only cancel directories proven by the pinned manifest or declaring
// source file. A newly descended or inline directory could be a symlink.
pub(super) fn relative_to(directory: &str, relative: &str, verified: &str) -> Option<String> {
    if relative.is_empty()
        || relative.ends_with('/')
        || relative.starts_with('/')
        || relative.contains('\\')
        || relative.chars().any(char::is_control)
    {
        return None;
    }
    let mut parts: Vec<_> = directory.split('/').filter(|p| !p.is_empty()).collect();
    let mut proven = parts
        .iter()
        .copied()
        .zip(verified.split('/'))
        .take_while(|(a, b)| a == b)
        .count();
    for part in relative.split('/') {
        match part {
            "." | "" => {}
            ".." => {
                if parts.len() > proven {
                    return None;
                }
                parts.pop()?;
                proven = parts.len();
            }
            _ => parts.push(part),
        }
    }
    let path = parts.join("/");
    crate::blob::is_tree_path(&path).then_some(path)
}
