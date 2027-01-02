// SPDX-License-Identifier: MPL-2.0
//! Build integrations a project can turn on, and what they change for the
//! processes SlashIt starts.
//!
//! The one integration today routes plain Cargo through mbx (mr-boxington).
//! Its only record is `mr_boxington` on the Rust tool in the project's own mise
//! configuration, so it keeps working outside SlashIt, and an edit made there is
//! what SlashIt follows. Nothing is stored in SlashIt's own state.
//!
//! While it is on, [`cargo_route`] names the directory whose `cargo` runs mbx,
//! and the agent runners and terminals put that directory first on PATH:
//!
//! 1. The Cargo shim `mbx setup` installs. It needs nothing from the checkout.
//! 2. Otherwise mise's command wrapper. mise decides per directory, so this
//!    works only where the checkout's own mise configuration carries the option
//!    too.
//!
//! The option is read from the main checkout, not from the Task Checkout: a
//! Task branch that predates the setting still gets the route. The files are
//! those mise loads, including the environment ones that `MISE_ENV`, else the
//! project's `.miserc.toml`, selects.
//!
//! SlashIt never installs mise or mbx. It refuses to turn the integration on
//! when it could not take effect, and a route that later stops existing never
//! stops a run: the project's settings say what is wrong. Windows has no route.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use serde::Serialize;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value};

/// The id of the mbx integration in IPC.
pub const MBX: &str = "mbx";

const OPTION: &str = "mr_boxington";

/// mise's project configuration files in one directory, highest precedence
/// first, as `mise config ls` reports them. A name ending in `/` is a directory
/// of fragments. Every local file outranks every shared one, and a dotted file
/// outranks its plain twin.
const MISE_FILES: &[&str] = &[
    ".mise.local.toml",
    "mise.local.toml",
    "mise/config.local.toml",
    ".mise/config.local.toml",
    ".config/mise.local.toml",
    ".config/mise/mise.local.toml",
    ".config/mise/config.local.toml",
    ".mise.toml",
    "mise.toml",
    "mise/config.toml",
    "mise/conf.d/",
    ".mise/config.toml",
    ".mise/conf.d/",
    ".config/mise.toml",
    ".config/mise/mise.toml",
    ".config/mise/config.toml",
    ".config/mise/conf.d/",
];

/// The files each `MISE_ENV` environment adds, `{}` standing for its name,
/// highest precedence first, as `mise config ls` reports them.
const MISE_ENV_LOCAL_FILES: &[&str] = &[
    ".mise.{}.local.toml",
    ".mise/config.{}.local.toml",
    "mise.{}.local.toml",
    "mise/config.{}.local.toml",
    ".config/mise.{}.local.toml",
    ".config/mise/config.{}.local.toml",
];
const MISE_ENV_FILES: &[&str] = &[
    ".mise.{}.toml",
    ".mise/config.{}.toml",
    "mise.{}.toml",
    "mise/config.{}.toml",
    ".config/mise.{}.toml",
    ".config/mise/config.{}.toml",
];

/// How mise configurations name the Rust tool.
const RUST_KEYS: &[&str] = &["rust", "core:rust"];

/// Bound on one `mise` call.
const MISE_TIMEOUT: Duration = Duration::from_secs(30);

/// What a provider child needs, besides every `MBX_*` variable, to use the same
/// store, budgets and wrapper as the user's own shell. The provider environment
/// is an allowlist that has none of them. Only passed while the route is active.
const ROUTE_ENV: &[&str] = &[
    "MISE_ENV",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "MISE_DATA_DIR",
    "MISE_CONFIG_DIR",
    "MISE_STATE_DIR",
    "MISE_CACHE_DIR",
];

/// One build integration, as the project settings show it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BuildIntegration {
    pub id: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    /// Whether this platform and the user's shell can be covered at all. When
    /// not, `blockers` says why and it is never shown as in effect.
    pub supported: bool,
    /// What keeps it from being turned on, or from doing its job while it is on.
    pub blockers: Vec<String>,
    /// What limits it although it is on.
    pub warnings: Vec<String>,
}

/// Reads one environment variable. A parameter so the lookups are testable.
type Env<'a> = &'a (dyn Fn(&str) -> Option<OsString> + Sync);

/// The environment of the user's daily shell. An isolated instance redirects
/// `XDG_*_HOME` into its own state, where neither tool is installed.
fn daily_env(name: &str) -> Option<OsString> {
    #[cfg(unix)]
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from).filter(|home| home.is_absolute()) {
        use crate::pty::terminal_env::{terminal_xdg_changes, XdgChange};
        let changes = terminal_xdg_changes(|key| std::env::var_os(key), &home);
        if let Some((_, change)) = changes.into_iter().find(|(changed, _)| *changed == name) {
            return match change {
                XdgChange::Set(value) => Some(value),
                XdgChange::Unset => None,
            };
        }
    }
    std::env::var_os(name)
}

/// `name` as an absolute directory. The XDG specification ignores relative
/// values, and so do the tools looked up here.
fn dir_var(env: Env, name: &str) -> Option<PathBuf> {
    env(name).map(PathBuf::from).filter(|path| path.is_absolute())
}

fn home(env: Env) -> Option<PathBuf> {
    dir_var(env, "HOME").or_else(|| dir_var(env, "USERPROFILE"))
}

// ---------------------------------------------------------------- the option

/// The directory whose mise configuration speaks for `dir`: the same place in
/// the main checkout when `dir` is in a linked Git worktree, else `dir`. The
/// second value is how far up a configuration is looked for.
fn settings_dir(dir: &Path) -> (PathBuf, PathBuf) {
    let own = || (dir.to_path_buf(), dir.to_path_buf());
    let Some(top) = dir.ancestors().find(|a| a.join(".git").exists()) else {
        return own();
    };
    match main_checkout(top) {
        Some(main) => (main.join(dir.strip_prefix(top).unwrap_or(Path::new(""))), main),
        None => (dir.to_path_buf(), top.to_path_buf()),
    }
}

/// The main checkout of the linked worktree at `top`, read from Git's own
/// pointer files. `None` when `top` is not a linked worktree, or its repository
/// is bare.
fn main_checkout(top: &Path) -> Option<PathBuf> {
    let pointer = std::fs::read_to_string(top.join(".git")).ok()?;
    let git_dir = top.join(pointer.trim().strip_prefix("gitdir:")?.trim());
    let common = std::fs::read_to_string(git_dir.join("commondir")).ok()?;
    let common = git_dir.join(common.trim()).canonicalize().ok()?;
    (common.file_name()? == ".git").then(|| common.parent().map(Path::to_path_buf))?
}

/// The Rust entry of a parsed mise configuration.
fn rust_entry(doc: &DocumentMut) -> Option<&Item> {
    let tools = doc.get("tools")?;
    RUST_KEYS.iter().find_map(|key| tools.get(key))
}

/// The version a Rust entry records, the first when it lists several.
fn entry_version(entry: &Item) -> Option<&str> {
    match entry.as_array() {
        Some(versions) => versions.get(0).and_then(|v| v.as_str().or_else(|| v.as_inline_table()?.get("version")?.as_str())),
        None => match entry.as_array_of_tables() {
            Some(tables) => tables.get(0).and_then(|t| t.get("version")).and_then(Item::as_str),
            None => entry.as_str().or_else(|| entry.get("version").and_then(Item::as_str)),
        },
    }
}

/// Whether a Rust entry turns the option on. mise applies it to the first
/// version when an entry lists several.
fn entry_is_on(entry: &Item) -> bool {
    let first = match entry.as_array() {
        Some(versions) => versions.get(0).and_then(Value::as_inline_table).and_then(|t| t.get(OPTION)),
        None => match entry.as_array_of_tables() {
            Some(tables) => tables.get(0).and_then(|t| t.get(OPTION)).and_then(Item::as_value),
            None => entry.get(OPTION).and_then(Item::as_value),
        },
    };
    first.and_then(Value::as_bool).unwrap_or(false)
}

/// The project files that can select mise's environment, highest precedence
/// first.
const MISERC_FILES: &[&str] = &[".miserc.local.toml", ".miserc.toml", ".config/miserc.toml"];

/// The environments mise selects in `dir`, as `MISE_ENV` spells them. The
/// variable wins whenever it is set. Without it, the nearest `.miserc.toml`
/// between `dir` and the home directory that has an `env` list decides.
fn selected_environments(dir: &Path, env: Env) -> String {
    if let Some(value) = env("MISE_ENV") {
        return value.into_string().unwrap_or_default();
    }
    let home = home(env);
    let listed = dir
        .ancestors()
        .take_while(|a| home.as_deref() != Some(*a))
        .flat_map(|a| MISERC_FILES.iter().map(move |name| a.join(name)))
        .find_map(|path| {
            let doc: DocumentMut = std::fs::read_to_string(path).ok()?.parse().ok()?;
            let names = doc.get("env")?.as_array()?;
            // mise drops a name that is a path.
            Some(names.iter().filter_map(Value::as_str).filter(|n| !n.contains(['/', '\\'])).collect::<Vec<_>>().join(","))
        });
    listed.unwrap_or_default()
}

/// The mise configuration files of `dir` that may exist, highest precedence
/// first. Of the selected environments, a later one wins. Every local
/// file, of an environment or not, outranks every shared one.
fn mise_files(dir: &Path, env: Env) -> Vec<PathBuf> {
    let selected = selected_environments(dir, env);
    let environments: Vec<&str> = selected.split(',').map(str::trim).filter(|name| !name.is_empty()).rev().collect();
    let of_environments = |patterns: &[&str]| {
        environments
            .iter()
            .flat_map(|environment| patterns.iter().map(move |pattern| pattern.replace("{}", environment)))
            .collect::<Vec<_>>()
    };
    let plain = |local: bool| MISE_FILES.iter().filter(move |n| n.contains(".local.") == local).map(|n| n.to_string());
    let names = of_environments(MISE_ENV_LOCAL_FILES)
        .into_iter()
        .chain(plain(true))
        .chain(of_environments(MISE_ENV_FILES))
        .chain(plain(false));
    let mut files = Vec::new();
    for name in names {
        if !name.ends_with('/') {
            files.push(dir.join(name));
            continue;
        }
        let mut fragments: Vec<PathBuf> = std::fs::read_dir(dir.join(name))
            .map(|entries| entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "toml")).collect())
            .unwrap_or_default();
        // Of two fragments, mise lets the later name win.
        fragments.sort_by(|a, b| b.cmp(a));
        files.extend(fragments);
    }
    files
}

/// The mise configuration in `dir` whose Rust entry mise loads, and that entry.
/// A file that does not parse is skipped: mise itself reports it.
fn configured_in(dir: &Path, env: Env) -> Option<(PathBuf, Item)> {
    mise_files(dir, env).into_iter().find_map(|path| {
        let doc: DocumentMut = std::fs::read_to_string(&path).ok()?.parse().ok()?;
        rust_entry(&doc).map(|entry| (path, entry.clone()))
    })
}

/// The Rust entry that applies in `dir`, from the nearest configuration with one
/// between `dir` and `top`.
fn effective_entry(dir: &Path, top: &Path, env: Env) -> Option<Item> {
    // mise selects the environment once, from where it runs, not per parent.
    let selected = OsString::from(selected_environments(dir, env));
    let env = |name: &str| if name == "MISE_ENV" { Some(selected.clone()) } else { env(name) };
    dir.ancestors().take_while(|a| a.starts_with(top)).find_map(|a| configured_in(a, &env)).map(|(_, entry)| entry)
}

/// Whether the option is on for `dir`.
fn is_on(dir: &Path, top: &Path, env: Env) -> bool {
    effective_entry(dir, top, env).is_some_and(|entry| entry_is_on(&entry))
}

/// Names in a mise template whose result depends on the directory it is
/// rendered for, or on the file it is written in. Relative paths given to the
/// file functions and filters resolve from there.
const LOCATION_NAMES: &[&str] = &[
    "config_root", "config_source", "cwd", "PWD", "__tera_context", "exec", "read_file", "read_toml", "read_json",
    "read_yaml", "hash_file", "file_size", "last_modified", "absolute", "canonicalize", "task_source_files",
];
/// mise's template tests that look a path up.
const PATH_TESTS: &[&str] = &["dir", "file", "exists"];

/// The code mise evaluates in `template`: what its tags hold, without comments,
/// raw blocks and string literals. A literal that names an environment variable
/// is kept.
fn template_code(template: &str) -> String {
    let mut code = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        rest = &rest[start..];
        let close = match rest.get(..2) {
            Some("{{") => "}}",
            Some("{%") => "%}",
            Some("{#") => {
                rest = rest[2..].split_once("#}").map_or("", |(_, after)| after);
                continue;
            }
            _ => {
                rest = &rest[1..];
                continue;
            }
        };
        let tag = code.len();
        let mut end = rest.len();
        let mut chars = rest.char_indices().skip(2);
        while let Some((at, c)) = chars.next() {
            if rest[at..].starts_with(close) {
                end = at + close.len();
                break;
            }
            if !matches!(c, '\'' | '"' | '`') {
                code.push(c);
                continue;
            }
            let mut literal = String::new();
            while let Some((_, next)) = chars.next() {
                match next {
                    '\\' => literal.extend(chars.next().map(|(_, escaped)| escaped)),
                    _ if next == c => break,
                    _ => literal.push(next),
                }
            }
            // `env['PWD']`, `env?['PWD']` and `get_env(name='PWD')`.
            let before: String = code[tag..].split_whitespace().collect();
            let names_variable = before.ends_with("env[")
                || before.ends_with("env?[")
                || before.contains("get_env(") && before.ends_with("name=");
            code.push(' ');
            if names_variable {
                code.push_str(&literal);
                code.push(' ');
            }
        }
        rest = &rest[end..];
        if close == "%}" && code[tag..].trim_matches(|c: char| c == '-' || c.is_ascii_whitespace()) == "raw" {
            while let Some((_, after)) = rest.split_once("{%") {
                rest = after;
                // Only the whole `endraw` tag closes the block. Tera takes only
                // ASCII whitespace inside it.
                let name = after.strip_prefix('-').unwrap_or(after).trim_ascii_start();
                let end = name.strip_prefix("endraw").map(str::trim_ascii_start);
                if let Some(following) = end.and_then(|end| end.strip_prefix('-').unwrap_or(end).strip_prefix("%}")) {
                    rest = following;
                    break;
                }
            }
        }
        code.push(' ');
    }
    code
}

/// Whether `value` is a template that can render differently from another
/// directory or file.
fn is_location_template(value: &str) -> bool {
    let code = template_code(value);
    let words: Vec<&str> = code.split(|c: char| !c.is_alphanumeric() && c != '_').filter(|w| !w.is_empty()).collect();
    words.iter().any(|word| LOCATION_NAMES.contains(word))
        || words.windows(2).any(|pair| matches!(pair[0], "is" | "not") && PATH_TESTS.contains(&pair[1]))
}

/// The first version or option of a Rust entry that [`is_location_template`].
fn location_template(entry: &Item) -> Option<&str> {
    fn in_value(value: &Value) -> Option<&str> {
        match value {
            Value::String(text) => Some(text.value().as_str()).filter(|text| is_location_template(text)),
            Value::Array(values) => values.iter().find_map(in_value),
            Value::InlineTable(table) => table.iter().find_map(|(_, value)| in_value(value)),
            _ => None,
        }
    }
    let in_table = |table| Table::iter(table).find_map(|(_, item)| location_template(item));
    match entry {
        Item::Value(value) => in_value(value),
        Item::Table(table) => in_table(table),
        Item::ArrayOfTables(tables) => tables.iter().find_map(in_table),
        Item::None => None,
    }
}

/// `text`, which has no Rust entry, with a copy of the one inherited from a
/// parent directory. mise replaces an inherited entry whole, so an override has
/// to carry its version and options.
fn with_inherited(text: &str, entry: &Item) -> Result<String, String> {
    // A fresh table: a copied one keeps its position in the file it came from.
    let copy = |table: &Table| {
        let mut new = Table::new();
        for (key, value) in table.iter() {
            new.insert(key, value.clone());
        }
        new
    };
    let entry = match entry {
        Item::Table(table) => Item::Table(copy(table)),
        Item::ArrayOfTables(tables) => Item::ArrayOfTables(tables.iter().map(copy).collect()),
        other => other.clone(),
    };
    let mut doc: DocumentMut = text.parse().map_err(|e| format!("it is not valid TOML: {e}"))?;
    doc.entry("tools")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .ok_or("its [tools] is not a table")?
        .insert("rust", entry);
    Ok(doc.to_string())
}

/// `text` with the option set to `on` on its Rust entry. Every other option,
/// comment and tool is kept. `version` is the Rust version to record when there
/// is no Rust entry yet.
fn with_option(text: &str, on: bool, version: &str) -> Result<String, String> {
    let mut doc: DocumentMut = text.parse().map_err(|e| format!("it is not valid TOML: {e}"))?;
    let tools = doc
        .entry("tools")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .ok_or("its [tools] is not a table")?;
    let key = RUST_KEYS.iter().find(|key| tools.contains_key(key)).copied();
    match key.and_then(|key| tools.get_mut(key)) {
        None => {
            tools.insert("rust", Item::Value(Value::InlineTable(versioned(version.into(), on))));
        }
        Some(Item::Value(Value::Array(versions))) => set_on_first(versions, on)?,
        Some(Item::Value(value)) => set_on_value(value, on)?,
        Some(Item::Table(table)) => set_on_table(table, on),
        Some(Item::ArrayOfTables(tables)) => {
            set_on_table(tables.get_mut(0).ok_or("its Rust entry lists no version")?, on)
        }
        Some(Item::None) => return Err("its Rust entry is empty".to_string()),
    }
    Ok(doc.to_string())
}

fn versioned(version: Value, on: bool) -> InlineTable {
    let mut table = InlineTable::new();
    table.insert("version", version.decorated(" ", ""));
    table.insert(OPTION, on.into());
    table
}

fn set_on_table(table: &mut Table, on: bool) {
    match table.get_mut(OPTION).and_then(Item::as_value_mut) {
        Some(value) => replace_value(value, on.into()),
        None => {
            table.insert(OPTION, Item::Value(on.into()));
        }
    }
}

fn set_on_first(versions: &mut Array, on: bool) -> Result<(), String> {
    set_on_value(versions.get_mut(0).ok_or("its Rust entry lists no version")?, on)
}

fn set_on_value(value: &mut Value, on: bool) -> Result<(), String> {
    match value {
        Value::InlineTable(table) => {
            if let Some(existing) = table.get_mut(OPTION) {
                replace_value(existing, on.into());
                return Ok(());
            }
            // The space before `}` belongs to the last value. Move it to the new
            // one, so the entry does not read `{ version = "1" , ... }`.
            let last = table.iter().last().map(|(key, _)| key.to_string());
            let mut new: Value = on.into();
            if let Some(last) = last.and_then(|key| table.get_mut(&key)) {
                let suffix = last.decor().suffix().and_then(|s| s.as_str()).unwrap_or("").to_string();
                if suffix.trim().is_empty() {
                    last.decor_mut().set_suffix("");
                    new = new.decorated(" ", &suffix);
                }
            }
            table.insert(OPTION, new);
            Ok(())
        }
        // A bare version: `rust = "1.90"`.
        Value::String(_) | Value::Integer(_) | Value::Float(_) => {
            let mut version = value.clone();
            version.decor_mut().clear();
            replace_value(value, Value::InlineTable(versioned(version, on)));
            Ok(())
        }
        _ => Err("its Rust entry has a form SlashIt does not know".to_string()),
    }
}

/// Replaces `value`, keeping the whitespace and comment around it.
fn replace_value(value: &mut Value, mut new: Value) {
    *new.decor_mut() = value.decor().clone();
    *value = new;
}

// ----------------------------------------------------------------- the route

/// How plain Cargo reaches mbx from a process SlashIt starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoRoute {
    /// The directory whose `cargo` runs mbx.
    pub dir: PathBuf,
}

/// Whether a process with `path` as its PATH can execute `program`.
fn runs_from(path: &std::ffi::OsStr, program: &str) -> bool {
    which::which_in(program, Some(path), "/").is_ok()
}

/// Where `mbx setup` puts its Cargo shim.
fn shim_dirs(env: Env) -> Vec<PathBuf> {
    let data = [
        dir_var(env, "XDG_DATA_HOME"),
        home(env).map(|h| h.join(".local/share")),
        home(env).filter(|_| cfg!(target_os = "macos")).map(|h| h.join("Library/Application Support")),
        dir_var(env, "LOCALAPPDATA"),
        dir_var(env, "APPDATA"),
    ];
    data.into_iter().flatten().map(|dir| dir.join("mbx").join("bin")).collect()
}

/// Whether a spawned child can run the shim in `dir`. The shim execs the mbx its
/// `mbx-target` file names, else the `mbx` on its own PATH, and fails every Cargo
/// command when neither exists, which happens after mise prunes an old mbx. The
/// child's PATH is SlashIt's with `dir` first, so nothing else is searched.
fn shim_works(dir: &Path, env: Env) -> bool {
    let target = std::fs::read_to_string(dir.join("mbx-target")).unwrap_or_default();
    let target = Path::new(target.lines().next().unwrap_or_default());
    let child_path = CargoRoute { dir: dir.to_path_buf() }.path(env("PATH").as_deref());
    runs_from(dir.as_os_str(), "cargo")
        && ((target.is_absolute() && which::which(target).is_ok()) || runs_from(&child_path, "mbx"))
}

/// mise's data directory.
fn mise_data_dir(env: Env) -> Option<PathBuf> {
    dir_var(env, "MISE_DATA_DIR")
        .or_else(|| dir_var(env, "XDG_DATA_HOME").map(|d| d.join("mise")))
        .or_else(|| dir_var(env, "LOCALAPPDATA").filter(|_| cfg!(windows)).map(|d| d.join("mise")))
        .or_else(|| home(env).map(|h| h.join(".local/share/mise")))
}

fn usable_shim(env: Env) -> Option<PathBuf> {
    shim_dirs(env).into_iter().find(|dir| shim_works(dir, env))
}

/// The mise wrapper directory, when it wraps Cargo.
fn wrapper_dir(env: Env) -> Option<PathBuf> {
    mise_data_dir(env).map(|d| d.join("command-wrappers").join("bin")).filter(|dir| runs_from(dir.as_os_str(), "cargo"))
}

/// The route for a process started in `dir`, or `None` when the integration is
/// off there or has no route.
pub fn cargo_route(dir: &Path) -> Option<CargoRoute> {
    // Terminals cannot be routed there, so nothing is: see `unsupported`.
    if cfg!(windows) {
        return None;
    }
    let (settings, top) = settings_dir(dir);
    if !is_on(&settings, &top, &daily_env) {
        return None;
    }
    let route = route_from(dir, &daily_env);
    if route.is_none() {
        eprintln!(
            "[build-integrations] mbx is on for this project, but plain Cargo is not routed through it: \
             no usable Cargo shim and no active mise wrapper (see the project's Repository settings)"
        );
    }
    route
}

/// The route in `dir`, given that the integration is on.
fn route_from(dir: &Path, env: Env) -> Option<CargoRoute> {
    usable_shim(env)
        .or_else(|| {
            // mise reads the checkout's own configuration, not the main one.
            let top = dir.ancestors().find(|a| a.join(".git").exists()).unwrap_or(dir);
            wrapper_dir(env).filter(|_| is_on(dir, top, env))
        })
        .map(|dir| CargoRoute { dir })
}

impl CargoRoute {
    /// `path` with the route's directory first, and nowhere else.
    pub fn path(&self, path: Option<&std::ffi::OsStr>) -> OsString {
        let rest = path.map(|p| std::env::split_paths(p).collect::<Vec<_>>()).unwrap_or_default();
        let dirs = std::iter::once(self.dir.clone()).chain(rest.into_iter().filter(|d| *d != self.dir));
        // A directory that cannot be on PATH (it contains the separator) cannot
        // carry a route either.
        std::env::join_paths(dirs).unwrap_or_else(|_| path.unwrap_or_default().to_os_string())
    }

    /// Applies the route to a provider child's environment.
    pub fn apply(&self, env: &mut Vec<(OsString, OsString)>) {
        self.apply_from(env, std::env::vars_os().map(|(name, _)| name), &daily_env);
    }

    /// [`CargoRoute::apply`], with the parent's variable names and values given.
    fn apply_from(&self, env: &mut Vec<(OsString, OsString)>, names: impl Iterator<Item = OsString>, parent: Env) {
        let is_path = |name: &OsString| {
            name.to_str().is_some_and(|n| if cfg!(windows) { n.eq_ignore_ascii_case("PATH") } else { n == "PATH" })
        };
        match env.iter_mut().find(|(name, _)| is_path(name)) {
            Some((_, value)) => *value = self.path(Some(value)),
            None => env.push(("PATH".into(), self.path(None))),
        }
        // Every mbx setting. The shim sets its own `MBX_CARGO_SHIM_*`.
        let mbx = names.filter(|name| {
            name.to_str().is_some_and(|n| n.starts_with("MBX_") && !n.starts_with("MBX_CARGO_SHIM_"))
        });
        for name in ROUTE_ENV.iter().map(OsString::from).chain(mbx) {
            if let Some(value) = name.to_str().and_then(parent) {
                env.retain(|(existing, _)| *existing != name);
                env.push((name, value));
            }
        }
        // Without XDG_DATA_HOME or MISE_DATA_DIR, name the directory the wrapper
        // was found in.
        if parent("MISE_DATA_DIR").is_none() && self.dir.ends_with("command-wrappers/bin") {
            if let Some(data) = self.dir.ancestors().nth(2) {
                env.push(("MISE_DATA_DIR".into(), data.into()));
            }
        }
    }

    /// Keeps the route first in the commands an agent runs through `$SHELL -c`,
    /// which is how OpenCode runs them. zsh reads `.zshenv` even then, and it
    /// often prepends another `cargo`, so the shell is set to bash, which then
    /// reads only the file `BASH_ENV` names. That file is written to `files`,
    /// which must outlive the run.
    #[cfg(unix)]
    pub fn reassert_in_shell(&self, env: &mut Vec<(OsString, OsString)>, files: &Path) -> std::io::Result<()> {
        let Some(script) = self.posix_reassert() else {
            return Ok(());
        };
        let path = env.iter().find(|(name, _)| name == "PATH").map(|(_, value)| value.clone());
        let bash = which::which_in("bash", path, "/").unwrap_or_else(|_| "/bin/bash".into());
        let file = files.join("slashit-cargo-route.sh");
        replace_file(&file, &script)?;
        env.retain(|(name, _)| name != "SHELL" && name != "BASH_ENV");
        env.push(("SHELL".into(), bash.into()));
        env.push(("BASH_ENV".into(), file.into()));
        Ok(())
    }

    /// A POSIX shell line that puts the route first again. Shell startup files
    /// often prepend their own directories (rustup, mise), after the child got
    /// its PATH.
    #[cfg(unix)]
    pub fn posix_reassert(&self) -> Option<String> {
        let dir = format!("'{}'", self.dir.to_str()?.replace('\'', r"'\''"));
        Some(format!("case \":$PATH\" in \":\"{dir}:*) ;; *) PATH={dir}:\"$PATH\"; export PATH ;; esac\n"))
    }
}

// ---------------------------------------------------------------- terminals

/// The start-up file of a routed bash terminal. bash does not run a command
/// after a login shell's files, so this one reads them itself, in bash's order,
/// and then adds the route to the prompt hooks: tools such as mise rewrite PATH
/// at every prompt.
#[cfg(unix)]
const BASH_INIT: &str = r#"# Written by SlashIt for the terminals of a project with the mbx integration on.
[ -r /etc/profile ] && . /etc/profile
for __slashit_file in ~/.bash_profile ~/.bash_login ~/.profile; do
  [ -r "$__slashit_file" ] && { . "$__slashit_file"; break; }
done
unset __slashit_file
__slashit_cargo_route() {
  local status=$?
  case ":$PATH" in ":$SLASHIT_CARGO_ROUTE:"*) ;; *) export PATH="$SLASHIT_CARGO_ROUTE:$PATH" ;; esac
  return $status
}
case "$(declare -p PROMPT_COMMAND 2>/dev/null)" in
  "declare -a"*) PROMPT_COMMAND+=(__slashit_cargo_route) ;;
  *) PROMPT_COMMAND="${PROMPT_COMMAND:+$PROMPT_COMMAND
}__slashit_cargo_route" ;;
esac
__slashit_cargo_route
"#;

/// The `.zshenv` of a routed zsh terminal. It gives `ZDOTDIR` back before the
/// user's own files are read, and leaves only hooks behind. Those files add their
/// hooks after this one, so it moves itself back to the end each time it runs:
/// from the second prompt it runs after theirs, and before every command,
/// including the first, it runs after their prompt hooks.
#[cfg(unix)]
const ZSH_ENV: &str = r#"# Written by SlashIt for the terminals of a project with the mbx integration on.
if [[ -n "$SLASHIT_USER_ZDOTDIR" ]]; then export ZDOTDIR="$SLASHIT_USER_ZDOTDIR"; else unset ZDOTDIR; fi
unset SLASHIT_USER_ZDOTDIR
[[ -r "${ZDOTDIR:-$HOME}/.zshenv" ]] && . "${ZDOTDIR:-$HOME}/.zshenv"
__slashit_cargo_route() {
  precmd_functions=(${precmd_functions:#__slashit_cargo_route} __slashit_cargo_route)
  preexec_functions=(${preexec_functions:#__slashit_cargo_route} __slashit_cargo_route)
  case ":$PATH" in ":$SLASHIT_CARGO_ROUTE:"*) ;; *) export PATH="$SLASHIT_CARGO_ROUTE:$PATH" ;; esac
}
typeset -ga precmd_functions preexec_functions
precmd_functions+=(__slashit_cargo_route)
preexec_functions+=(__slashit_cargo_route)
"#;

/// Run by fish after its configuration.
#[cfg(unix)]
const FISH_INIT: &str = r#"function __slashit_cargo_route --on-event fish_prompt
  if test "$PATH[1]" != "$SLASHIT_CARGO_ROUTE"
    set -gx PATH $SLASHIT_CARGO_ROUTE (string match -v -- $SLASHIT_CARGO_ROUTE $PATH)
  end
end
__slashit_cargo_route"#;

/// Routes the terminal `cmd`: PATH for the shell itself, and a hook that keeps
/// the route first after the shell's own startup files. Another shell gets PATH
/// only. `files` is an owner-only directory the start-up files are written to.
#[cfg(unix)]
pub fn route_terminal(cmd: &mut portable_pty::CommandBuilder, route: &CargoRoute, files: &Path) -> std::io::Result<()> {
    let path = route.path(cmd.get_env("PATH"));
    cmd.env("PATH", path);
    cmd.env("SLASHIT_CARGO_ROUTE", &route.dir);
    let shell = cmd.get_argv().first().map(PathBuf::from).unwrap_or_default();
    match shell.file_name().and_then(|name| name.to_str()) {
        Some("bash") => {
            let init = files.join("cargo-route.bash");
            replace_file(&init, BASH_INIT)?;
            // `--init-file` is ignored by a login shell.
            *cmd.get_argv_mut() = vec![shell.into(), "--init-file".into(), init.into(), "-i".into()];
        }
        Some("zsh") => {
            let dir = files.join("cargo-route-zsh");
            std::fs::create_dir_all(&dir)?;
            replace_file(&dir.join(".zshenv"), ZSH_ENV)?;
            let user = cmd.get_env("ZDOTDIR").map(OsString::from).unwrap_or_default();
            cmd.env("SLASHIT_USER_ZDOTDIR", user);
            cmd.env("ZDOTDIR", dir);
        }
        Some("fish") => cmd.args(["-C", FISH_INIT]),
        _ => {}
    }
    Ok(())
}

/// Replaces `path` whole, so a shell starting now never reads half of it.
#[cfg(unix)]
fn replace_file(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(text.as_bytes())?;
    file.persist(path).map(|_| ()).map_err(|e| e.error)
}

// ----------------------------------------------------------------- settings

/// `program` on PATH, or where its installer puts it: a desktop launcher often
/// has a shorter PATH than the user's shell.
fn find_program(program: &str, env: Env) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = env("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if let Some(home) = home(env) {
        dirs.extend([home.join(".local/bin"), home.join(".cargo/bin")]);
    }
    if cfg!(target_os = "macos") {
        dirs.extend(["/opt/homebrew/bin".into(), "/usr/local/bin".into()]);
    }
    which::which_in(program, std::env::join_paths(dirs).ok(), "/").ok()
}

/// Whether mbx is installed: on PATH, behind its shim, or as a mise tool.
fn mbx_installed(env: Env) -> bool {
    usable_shim(env).is_some()
        || find_program("mbx", env).is_some()
        || mise_data_dir(env).is_some_and(|d| {
            ["mr-boxington", "mbx"].iter().any(|tool| {
                std::fs::read_dir(d.join("installs").join(tool)).is_ok_and(|mut versions| versions.next().is_some())
            })
        })
}

/// Whether `dir` is a Rust project: a manifest at its root or one level down
/// (`src-tauri/`), or a pinned toolchain.
fn is_rust(dir: &Path) -> bool {
    let root = ["Cargo.toml", "rust-toolchain.toml", "rust-toolchain"];
    root.iter().any(|name| dir.join(name).is_file())
        || std::fs::read_dir(dir)
            .is_ok_and(|entries| entries.flatten().any(|e| e.path().join("Cargo.toml").is_file()))
}

/// `path` with `.` and `..` resolved by name.
fn lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

/// A `build.target-dir` the project's Cargo configuration sets, at its root or
/// one level down.
struct PinnedTarget {
    /// The configuration file, relative to the project.
    file: String,
    value: String,
    inside_checkout: bool,
}

/// The pinned target directories of the project at `dir`, those inside it first.
/// mbx leaves an explicit one where it is, so builds still grow there.
fn pinned_target(dir: &Path) -> Option<PinnedTarget> {
    let mut roots = vec![dir.to_path_buf()];
    if let Ok(entries) = std::fs::read_dir(dir) {
        roots.extend(entries.flatten().map(|e| e.path()).filter(|p| p.join("Cargo.toml").is_file()));
    }
    let mut pins: Vec<PinnedTarget> = roots
        .iter()
        .filter_map(|root| {
            // Of the two names, Cargo reads `config` when both exist.
            let file = [".cargo/config", ".cargo/config.toml"].iter().map(|n| root.join(n)).find(|p| p.is_file())?;
            let doc: DocumentMut = std::fs::read_to_string(&file).ok()?.parse().ok()?;
            let value = doc.get("build")?.get("target-dir")?.as_str()?.to_string();
            Some(PinnedTarget {
                inside_checkout: lexical(&root.join(&value)).starts_with(lexical(dir)),
                file: file.strip_prefix(dir).unwrap_or(&file).display().to_string(),
                value,
            })
        })
        .collect();
    pins.sort_by_key(|pin| !pin.inside_checkout);
    pins.into_iter().next()
}

/// A warning when the mise configuration in `dir` records another Rust version
/// than the rust-toolchain file there names. The recorded one outranks the file,
/// and enabling the integration may have recorded it.
fn ignored_toolchain(dir: &Path, env: Env) -> Option<String> {
    let channel = toolchain_channel(dir)?;
    let (path, entry) = configured_in(dir, env)?;
    let version = entry_version(&entry).filter(|version| *version != channel)?;
    Some(format!(
        "{} records Rust \"{version}\", but the rust-toolchain file names \"{channel}\". The recorded version is the \
         one in force, and the toolchain file is ignored until the two are brought back in step.",
        path.strip_prefix(dir).unwrap_or(&path).display()
    ))
}

/// Why the integration cannot cover this platform or the shell terminals start.
fn unsupported(env: Env) -> Option<String> {
    if cfg!(windows) {
        return Some(
            "Not supported on Windows: SlashIt cannot route its terminals or agent runs through mbx there. A \
             mr_boxington setting in the project's mise configuration is left as it is."
                .to_string(),
        );
    }
    // As the terminals pick it.
    let shell = env("SHELL").map(PathBuf::from).unwrap_or_else(|| "/bin/sh".into());
    let covered = matches!(shell.file_name().and_then(|n| n.to_str()), Some("bash" | "zsh" | "fish"));
    (!covered).then(|| {
        format!(
            "Not supported with {}: SlashIt cannot keep its terminals on the mbx route. It can with bash, zsh or \
             fish.",
            shell.display()
        )
    })
}

/// Whether mise has mbx declared in a configuration it loads for `dir`. mise
/// refuses the option without that, and `mbx` on PATH does not count. mise
/// lists the tool as `mbx` or `mr-boxington`.
async fn mise_declares_mbx(dir: &Path, env: Env<'_>) -> Result<bool, String> {
    let out = run_mise(dir, env, &["config", "ls", "--json"]).await?;
    let files: serde_json::Value = serde_json::from_str(&out).map_err(|e| e.to_string())?;
    let tools = files.as_array().into_iter().flatten().filter_map(|file| file.get("tools")?.as_array());
    Ok(tools.flatten().any(|tool| matches!(tool.as_str(), Some("mbx" | "mr-boxington"))))
}

/// The integrations offered to the project at `path`. Empty when it is not a
/// Rust project.
pub async fn list(path: &Path) -> Vec<BuildIntegration> {
    list_with(path, &daily_env).await
}

async fn list_with(path: &Path, env: Env<'_>) -> Vec<BuildIntegration> {
    if !is_rust(path) {
        return Vec::new();
    }
    let (settings, top) = settings_dir(path);
    let enabled = is_on(&settings, &top, env);
    let unsupported = unsupported(env);
    let supported = unsupported.is_none();
    let mut blockers: Vec<String> = unsupported.into_iter().collect();
    if find_program("mise", env).is_none() {
        blockers.push("mise is not installed, or SlashIt cannot find it. See https://mise.jdx.dev.".to_string());
    } else {
        match mise_declares_mbx(&settings, env).await {
            Ok(true) => {}
            Ok(false) => blockers.push(
                "mise does not have mr-boxington declared for this project, so it cannot honor the mr_boxington \
                 option. Declare it first, for example with `mise use mr-boxington`."
                    .to_string(),
            ),
            Err(e) => blockers.push(format!("mise cannot read this project's configuration: {e}")),
        }
    }
    if !mbx_installed(env) {
        blockers.push(
            "mbx (mr-boxington) is not installed, or SlashIt cannot find it. Install it, then run `mbx setup`. \
             See https://mr-boxington.jdx.dev."
                .to_string(),
        );
    }
    let mut warnings = Vec::new();
    match pinned_target(&settings) {
        Some(PinnedTarget { file, value, inside_checkout: true }) => blockers.push(format!(
            "Build output stays in the checkout: {file} sets build.target-dir to \"{value}\", and mbx does not move \
             a target directory chosen that way. mbx would cache the compilations, but would not protect the disk. \
             Remove that setting to use this."
        )),
        Some(PinnedTarget { file, value, .. }) => warnings.push(format!(
            "{file} sets build.target-dir to \"{value}\". Build output goes there, not to mbx's managed store, \
             and mbx does not prune it."
        )),
        None => {}
    }
    warnings.extend(ignored_toolchain(&settings, env));
    if enabled && usable_shim(env).is_none() {
        warnings.push(if route_from(path, env).is_some() {
            "mbx's Cargo shim is not installed, so mise's own Cargo wrapper is used. It works only in checkouts \
             whose mise configuration has this option: commit it so new tasks get it, or run `mbx setup` to cover \
             every checkout."
                .to_string()
        } else {
            "Plain Cargo is not routed through mbx: there is no Cargo shim and no mise Cargo wrapper that runs. \
             Run `mbx setup`."
                .to_string()
        });
    }
    vec![BuildIntegration {
        id: MBX.to_string(),
        name: "mbx (mr-boxington) build cache".to_string(),
        description: "Runs plain cargo through mbx in this project's tasks, reviews and terminals. Saved as \
                      mr_boxington on the Rust tool in the project's mise configuration."
            .to_string(),
        enabled,
        supported,
        blockers,
        warnings,
    }]
}

/// Turns the integration `id` on or off for the project at `path`.
pub async fn set(path: &Path, id: &str, on: bool) -> Result<(), String> {
    set_with(path, id, on, &daily_env).await
}

async fn set_with(path: &Path, id: &str, on: bool, env: Env<'_>) -> Result<(), String> {
    if id != MBX {
        return Err(format!("Unknown build integration: {id}"));
    }
    let (dir, top) = settings_dir(path);
    // Held until the file is saved, or put back as it was.
    let _file = lock_file(&option_file(&dir, env)).await;
    let status = list_with(path, env).await.pop().ok_or("This is not a Rust project, so mbx does not apply to it")?;
    if on && !status.blockers.is_empty() {
        return Err(status.blockers.join("\n"));
    }
    let version = match toolchain_channel(&dir) {
        Some(channel) => channel,
        None => mise_rust_version(&dir, env).await.unwrap_or_else(|| "stable".to_string()),
    };
    // Held, with the lock on what is written, until this save is settled.
    let _on_disk = lock_on_disk(&option_file(&dir, env)).await?;
    let Some(previous) = write_option(&dir, &top, on, &version, env)? else {
        return Ok(());
    };
    // Only mise's wrapper needs this: mise adds or removes it on reshim.
    if usable_shim(env).is_some() {
        return Ok(());
    }
    let reshim = run_mise(&dir, env, &["reshim"]).await;
    if !on {
        if let Err(e) = reshim {
            eprintln!("[build-integrations] mise reshim failed: {e}");
        }
        return Ok(());
    }
    let reason = match reshim {
        Err(e) => format!("`mise reshim` failed: {e}"),
        Ok(_) if route_from(path, env).is_some() => return Ok(()),
        Ok(_) => "there is no Cargo shim or mise Cargo wrapper that a task could run".to_string(),
    };
    previous.restore().map_err(|e| format!("Turning it on failed, because {reason}. {e}"))?;
    if let Err(e) = run_mise(&dir, env, &["reshim"]).await {
        eprintln!("[build-integrations] mise reshim failed: {e}");
    }
    Err(format!("The setting was not saved, because {reason}. Run `mbx setup`, then try again."))
}

/// Waits for any other save of `file`. A main checkout and its linked worktrees
/// are separate projects that save one file, so a project's own gate is not
/// enough.
async fn lock_file(file: &Path) -> tokio::sync::OwnedMutexGuard<()> {
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(Default::default);
    let lock = LOCKS.lock().unwrap_or_else(PoisonError::into_inner).entry(file.to_path_buf()).or_default().clone();
    lock.lock_owned().await
}

/// An exclusive OS lock on the file now at `path`, which makes other processes
/// that take it wait, another SlashIt among them. It is advisory: an editor that
/// takes no lock is only caught by [`Previous::restore`]'s content check.
/// `None` when there is no file, when its filesystem cannot lock it, and on
/// Windows, where a lock would also stop mise from reading it.
async fn lock_on_disk(path: &Path) -> Result<Option<std::fs::File>, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let describe = |e: std::io::Error| format!("Could not lock {}: {e}", path.display());
        let inode = |m: std::fs::Metadata| (m.dev(), m.ino());
        // Longer than a holder's two reshims.
        let deadline = tokio::time::Instant::now() + MISE_TIMEOUT * 3;
        loop {
            let file = match open_to_lock(path) {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(describe(e)),
            };
            match try_exclusive(&file) {
                Ok(false) => return Ok(None),
                // A save replaces the file, so the one locked may be gone.
                Ok(true) => {
                    let locked = file.metadata().map(inode).map_err(describe)?;
                    if std::fs::metadata(path).map(inode).ok() == Some(locked) {
                        return Ok(Some(file));
                    }
                }
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(e)) => return Err(describe(e)),
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("{} stayed locked by another process. Try again.", path.display()));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(None)
    }
}

/// Opens `path` to lock it. NFS gives an exclusive lock only on a handle open
/// for writing; nothing is written through it. A file that cannot be opened so
/// is opened to read.
#[cfg(unix)]
fn open_to_lock(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new().read(true).write(true).open(path).or_else(|_| std::fs::File::open(path))
}

/// Tries for an exclusive lock on `file` without waiting. `false` when this
/// filesystem or handle cannot be locked at all, which is no reason to refuse a
/// save: [`Previous::restore`] still checks the content.
#[cfg(unix)]
fn try_exclusive(file: &std::fs::File) -> Result<bool, std::fs::TryLockError> {
    #[cfg(not(test))]
    let locked = file.try_lock();
    // A test stands in for a filesystem that local disks cannot imitate.
    #[cfg(test)]
    let locked = tests::try_lock(file);
    match locked {
        Ok(()) => Ok(true),
        // EBADF is NFS refusing a handle not open for writing, ENOLCK a mount
        // with no lock service. The others mean there are no such locks. A list,
        // not a pattern: ENOTSUP and EOPNOTSUPP are one value on Linux only.
        Err(std::fs::TryLockError::Error(e))
            if e.raw_os_error().is_some_and(|errno| {
                [libc::EBADF, libc::ENOLCK, libc::EOPNOTSUPP, libc::ENOTSUP, libc::ENOSYS].contains(&errno)
            }) =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// A mise configuration as it was before SlashIt edited it.
struct Previous {
    path: PathBuf,
    /// `None` when the file did not exist.
    text: Option<String>,
    /// What SlashIt wrote over it.
    written: String,
    /// The OS lock on the written file.
    _lock: Option<std::fs::File>,
}

impl Previous {
    /// Puts the file back, unless it changed since SlashIt wrote it.
    fn restore(&self) -> Result<(), String> {
        if std::fs::read_to_string(&self.path).ok().as_deref() != Some(self.written.as_str()) {
            return Err(format!(
                "{} changed after SlashIt wrote it, so the newer content was kept. Check mr_boxington there.",
                self.path.display()
            ));
        }
        match &self.text {
            Some(text) => {
                slashit_durable_fs::write_atomic(&self.path, text.as_bytes(), slashit_durable_fs::Permissions::Preserve)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
            None => std::fs::remove_file(&self.path).map_err(|e| e.to_string()),
        }
        .map_err(|e| format!("Could not restore {}: {e}", self.path.display()))
    }
}

/// The file [`write_option`] edits for `dir`.
fn option_file(dir: &Path, env: Env) -> PathBuf {
    // One spelling of the directory, also while the file does not exist yet.
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    // A new entry goes to a shared file, never a personal `*.local.toml`.
    let path = configured_in(&dir, env).map(|(path, _)| path).unwrap_or_else(|| {
        MISE_FILES
            .iter()
            .filter(|name| !name.contains(".local.") && !name.ends_with('/'))
            .map(|name| dir.join(name))
            .find(|path| path.exists())
            .unwrap_or_else(|| dir.join("mise.toml"))
    });
    // Through a symbolic link, so the link itself is kept.
    path.canonicalize().unwrap_or(path)
}

/// Records the option in the project's mise configuration in `dir`. `None` when
/// there was nothing to turn off. A Rust entry inherited from a parent directory,
/// up to `top`, is copied into `dir` and changed there, which leaves the parent's
/// other projects as they are. Turning it on refuses an entry whose copy could
/// mean something else in `dir`.
fn write_option(dir: &Path, top: &Path, on: bool, version: &str, env: Env) -> Result<Option<Previous>, String> {
    let inherited = match configured_in(dir, env) {
        None => {
            let entry = effective_entry(dir, top, env);
            if !on && !entry.as_ref().is_some_and(entry_is_on) {
                return Ok(None);
            }
            entry
        }
        Some(_) => None,
    };
    let path = option_file(dir, env);
    let describe = |e: String| format!("Could not update {}: {e}", path.display());
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(describe(e.to_string())),
    };
    let current = text.as_deref().unwrap_or_default();
    if let Some(template) = inherited.as_ref().filter(|_| on).and_then(location_template) {
        return Err(describe(format!(
            "the Rust entry inherited from a parent directory has the location-dependent template \"{template}\", \
             which could resolve differently if copied here. Add a Rust entry to this project's mise configuration, \
             then turn the integration on again."
        )));
    }
    let updated = match &inherited {
        Some(entry) => with_inherited(current, entry).and_then(|base| with_option(&base, on, version)),
        None => with_option(current, on, version),
    }
    .map_err(describe)?;
    let staged = slashit_durable_fs::stage(&path, updated.as_bytes(), slashit_durable_fs::Permissions::Preserve)
        .map_err(|e| describe(e.to_string()))?;
    // Locked before it is published, so the new file is never there unlocked.
    #[cfg(unix)]
    let lock = {
        let file = open_to_lock(staged.temp_path()).map_err(|e| describe(e.to_string()))?;
        match try_exclusive(&file) {
            Ok(_) => Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => file.lock(),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
        .map_err(|e| describe(e.to_string()))?;
        Some(file)
    };
    #[cfg(not(unix))]
    let lock = None;
    // A file another process created meanwhile is not replaced.
    let published = if text.is_some() { staged.publish() } else { staged.publish_new() };
    published.map_err(|e| describe(e.to_string()))?;
    Ok(Some(Previous { path, text, written: updated, _lock: lock }))
}

/// The toolchain a rust-toolchain file pins.
fn toolchain_channel(dir: &Path) -> Option<String> {
    ["rust-toolchain.toml", "rust-toolchain"].iter().find_map(|name| {
        let text = std::fs::read_to_string(dir.join(name)).ok()?;
        match text.parse::<DocumentMut>() {
            Ok(doc) => doc.get("toolchain")?.get("channel")?.as_str().map(str::to_string),
            // The legacy form is the bare channel name.
            Err(_) => text.lines().next().map(|line| line.trim().to_string()).filter(|line| !line.is_empty()),
        }
    })
}

/// The Rust version mise already selects in `dir`, for example from the global
/// configuration. A project entry replaces that one, so it is carried over.
async fn mise_rust_version(dir: &Path, env: Env<'_>) -> Option<String> {
    let out = run_mise(dir, env, &["ls", "--current", "--json", "rust"]).await.ok()?;
    let tools: serde_json::Value = serde_json::from_str(&out).ok()?;
    tools.get(0)?.get("requested_version")?.as_str().map(str::to_string)
}

/// Runs `mise` in `dir` as the user's own shell would, installing nothing.
async fn run_mise(dir: &Path, env: Env<'_>, args: &[&str]) -> Result<String, String> {
    let mise = find_program("mise", env).ok_or("mise is not installed")?;
    let mut command = crate::host_process::tokio_command(mise);
    command.args(args).current_dir(dir).env("MISE_AUTO_INSTALL", "0").stdin(std::process::Stdio::null()).kill_on_drop(true);
    for name in ["HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"] {
        match env(name) {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    let output = tokio::time::timeout(MISE_TIMEOUT, command.output())
        .await
        .map_err(|_| "mise did not answer in time".to_string())?
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
#[path = "build_integrations_tests.rs"]
mod tests;
