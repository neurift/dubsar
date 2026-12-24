//! `dubsar init`: a config that works, for a directory that has none.
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, value};

const SKIP: [&str; 9] = [
    "target",
    "node_modules",
    "build",
    "dist",
    "out",
    "bin",
    "obj",
    "vendor",
    "__pycache__",
];

/// The index can be rebuilt, but what was learned cannot, so it does not go into a cache directory.
pub fn data_dir() -> Result<PathBuf> {
    let given = |v: &str| {
        std::env::var_os(v)
            .filter(|x| !x.is_empty())
            .map(PathBuf::from)
    };
    let home =
        || std::env::home_dir().context("this computer does not say where your home directory is");
    let base = if cfg!(windows) {
        given("LOCALAPPDATA").context("no LOCALAPPDATA")?
    } else if cfg!(target_os = "macos") {
        home()?.join("Library/Application Support")
    } else {
        match given("XDG_DATA_HOME") {
            Some(d) => d,
            None => home()?.join(".local/share"),
        }
    };
    Ok(base.join("dubsar"))
}

/// Writes `dubsar.toml` into the directory and says where it is.
pub fn init(dir: &Path) -> Result<PathBuf> {
    let dir = std::path::absolute(dir)?;
    if !dir.is_dir() {
        bail!("{} is not a directory", dir.display());
    }
    let file = dir.join("dubsar.toml");
    if file.exists() {
        bail!("{} is there already", file.display());
    }
    let text = |p: &Path| p.to_string_lossy().replace('\\', "/");
    let name = dir
        .file_name()
        .map_or("project".into(), |n| n.to_string_lossy().into_owned());
    // Two projects may have the same name, but not the same path.
    let id = crate::text::plain_hash(&text(&dir)) as u32;
    let data = data_dir()?;
    std::fs::create_dir_all(&data)?;
    let mut doc = DocumentMut::new();
    doc["database"] = value(text(&data.join(format!("{name}-{id:08x}.db"))));
    doc["server"] = value(true);
    doc["skip_dirs"] = value(Array::from_iter(SKIP));
    let mut roots = ArrayOfTables::new();
    for docs in [false, true] {
        let mut t = Table::new();
        t["path"] = value(text(&dir));
        t["name"] = value(&name);
        if docs {
            t["ext"] = value(Array::from_iter(["md"]));
        }
        roots.push(t);
    }
    doc["root"] = Item::ArrayOfTables(roots);
    std::fs::write(&file, doc.to_string())?;
    Ok(file)
}
