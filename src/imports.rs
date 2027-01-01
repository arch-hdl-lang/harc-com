//! Strict source import resolution, independent of code generation.
use crate::{ast::*, diagnostics::CompileError, parser::parse_source_named};
use miette::{IntoDiagnostic, NamedSource, Report, Result};
use std::{
    collections::{BTreeSet, VecDeque},
    path::{Path, PathBuf},
};

fn declarations(items: &[Item], prefix: &str, names: &mut BTreeSet<String>) {
    for item in items {
        if matches!(item, Item::Use(_) | Item::Apply(_) | Item::Extend(_)) {
            continue;
        }
        let name = format!("{prefix}{}", item.as_construct().name().name);
        names.insert(name.clone());
        if let Item::Package(p) = item {
            declarations(&p.items, &format!("{name}."), names);
        }
    }
}
fn uses(items: &[Item], source: &SourceInfo, pending: &mut VecDeque<(UseDecl, SourceInfo)>) {
    for item in items {
        match item {
            Item::Use(u) => pending.push_back((u.clone(), source.clone())),
            Item::Package(p) => uses(&p.items, source, pending),
            Item::Extend(e) => {
                if let ExtendBody::Test(items) = &e.body {
                    for item in items {
                        if let TestItem::Use(u) = item {
                            pending.push_back((u.clone(), source.clone()));
                        }
                    }
                }
            }
            Item::Test(t) => {
                for item in &t.items {
                    if let TestItem::Use(u) = item {
                        pending.push_back((u.clone(), source.clone()));
                    }
                }
            }
            _ => {}
        }
    }
}
fn error(u: &UseDecl, source: &SourceInfo, message: String) -> Report {
    Report::new(CompileError::General {
        message,
        span: crate::diagnostics::span_to_source_span(u.path.span),
    })
    .with_source_code(NamedSource::new(
        source.name.to_string(),
        source.text.to_string(),
    ))
}
/// Resolve each request relative to its own importing file. Canonical file
/// identities deduplicate explicit inputs, transitive imports, and cycles.
pub fn resolve(files: &[SourceFile]) -> Result<Vec<SourceFile>> {
    let mut names = BTreeSet::new();
    let mut loaded = BTreeSet::new();
    let mut pending = VecDeque::new();
    for file in files {
        declarations(&file.items, "", &mut names);
        for source in &file.sources {
            if let Ok(path) = std::fs::canonicalize(source.name.as_ref()) {
                loaded.insert(path);
            }
        }
        for (i, item) in file.items.iter().enumerate() {
            let source = file
                .source_for_id(file.item_source(i))
                .expect("parsed item source");
            uses(std::slice::from_ref(item), source, &mut pending);
        }
    }
    let mut imported = Vec::new();
    while let Some((u, source)) = pending.pop_front() {
        let name = u
            .path
            .segments
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(".");
        if names.contains(&name) {
            continue;
        }
        let relative: PathBuf = u.path.segments.iter().map(|s| s.name.as_str()).collect();
        let parent = Path::new(source.name.as_ref())
            .parent()
            .unwrap_or(Path::new("."));
        let mut roots = vec![parent.to_path_buf(), parent.join("stdlib")];
        if let Some(paths) = std::env::var_os("HARC_LIB_PATH") {
            roots.extend(std::env::split_paths(&paths));
        }
        roots.extend([
            PathBuf::from("stdlib"),
            parent.join("../arch-com/stdlib"),
            parent.join("../arch-com/examples"),
            PathBuf::from("../arch-com/stdlib"),
            PathBuf::from("../arch-com/examples"),
        ]);
        let mut found = None;
        for root in roots {
            let mut candidates = BTreeSet::new();
            for extension in ["harc", "arch"] {
                let path = root.join(&relative).with_extension(extension);
                if path.exists() {
                    candidates.insert(std::fs::canonicalize(path).into_diagnostic()?);
                }
            }
            if candidates.len() > 1 {
                return Err(error(
                    &u,
                    &source,
                    format!(
                        "ambiguous import `{name}`: {}",
                        candidates
                            .iter()
                            .map(|p| p.display().to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                ));
            }
            if let Some(path) = candidates.into_iter().next() {
                found = Some(path);
                break;
            }
        }
        let path = found.ok_or_else(|| error(&u, &source, format!("unresolved import `{name}`; provide its source file or add its library root to HARC_LIB_PATH")))?;
        if !loaded.insert(path.clone()) {
            continue;
        }
        let text = std::fs::read_to_string(&path).into_diagnostic()?;
        let mut file = parse_source_named(path.display().to_string(), &text).map_err(|e| {
            Report::new(e)
                .with_source_code(NamedSource::new(path.display().to_string(), text.clone()))
        })?;
        if path.extension().is_some_and(|e| e == "arch") {
            let (items, sources) = file
                .items
                .into_iter()
                .zip(file.item_sources)
                .filter(|(item, _)| matches!(item, Item::Bus(_) | Item::Use(_)))
                .unzip();
            file.items = items;
            file.item_sources = sources;
        }
        for (i, item) in file.items.iter().enumerate() {
            uses(
                std::slice::from_ref(item),
                file.source_for_id(file.item_source(i)).unwrap(),
                &mut pending,
            );
        }
        imported.push(file);
    }
    Ok(imported)
}
