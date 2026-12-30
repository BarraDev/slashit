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
//! Task branch that predates the setting still gets the route.
//!
//! SlashIt never installs mise or mbx. A route that does not exist never stops
//! a run; the project's settings say what is missing.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value};

/// The id of the mbx integration in IPC.
pub const MBX: &str = "mbx";

const OPTION: &str = "mr_boxington";

/// mise's project configuration files, the most specific first.
const MISE_FILES: &[&str] = &[
    "mise.local.toml",
    ".mise.local.toml",
    "mise.toml",
    ".mise.toml",
    "mise/config.toml",
    ".mise/config.toml",
    ".config/mise.toml",
    ".config/mise/config.toml",
];

/// How mise configurations name the Rust tool.
const RUST_KEYS: &[&str] = &["rust", "core:rust"];

/// Bound on one `mise` call.
const MISE_TIMEOUT: Duration = Duration::from_secs(30);

/// mbx and mise settings a provider child needs to use the same store, budgets
/// and wrapper as the user's own shell. The provider environment is an allowlist
/// that has none of them. Only passed while the route is active.
const ROUTE_ENV: &[&str] = &[
    "MBX_CACHE_DIR",
    "MBX_TARGET_ROOT",
    "MBX_GC_MAX_SIZE",
    "MBX_GC_MAX_TOTAL_SIZE",
    "MBX_GC_MIN_FREE_SIZE",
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
    /// What has to be installed before it can be turned on. Empty when it can.
    pub missing: Vec<String>,
    /// Why it does not, or not fully, take effect although it is on.
    pub warnings: Vec<String>,
}

/// Reads one environment variable. A parameter so the lookups are testable.
type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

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

/// The most specific mise configuration in `dir` with a Rust entry, and whether
/// that entry turns the option on. A file that does not parse is skipped: mise
/// itself reports it.
fn configured_in(dir: &Path) -> Option<(PathBuf, bool)> {
    MISE_FILES.iter().find_map(|name| {
        let path = dir.join(name);
        let doc: DocumentMut = std::fs::read_to_string(&path).ok()?.parse().ok()?;
        rust_entry(&doc).map(|entry| (path, entry_is_on(entry)))
    })
}

/// Whether the option is on for `dir`, from the nearest configuration with a
/// Rust entry between `dir` and `top`.
fn is_on(dir: &Path, top: &Path) -> bool {
    dir.ancestors()
        .take_while(|a| a.starts_with(top))
        .find_map(configured_in)
        .is_some_and(|(_, on)| on)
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

fn cargo_in(dir: &Path) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) { &["cargo.exe", "cargo.cmd"] } else { &["cargo"] };
    names.iter().map(|name| dir.join(name)).find(|path| path.is_file())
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

/// Whether the shim in `dir` can run. It execs the mbx its `mbx-target` file
/// names, else the one on PATH, and fails every Cargo command when neither
/// exists, which happens after mise prunes an old mbx.
fn shim_works(dir: &Path, env: Env) -> bool {
    let target = std::fs::read_to_string(dir.join("mbx-target")).unwrap_or_default();
    let target = target.lines().next().unwrap_or_default();
    cargo_in(dir).is_some()
        && ((!target.is_empty() && Path::new(target).is_file()) || find_program("mbx", env).is_some())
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
    mise_data_dir(env).map(|d| d.join("command-wrappers").join("bin")).filter(|dir| cargo_in(dir).is_some())
}

/// The route for a process started in `dir`, or `None` when the integration is
/// off there or has no route.
pub fn cargo_route(dir: &Path) -> Option<CargoRoute> {
    let (settings, top) = settings_dir(dir);
    if !is_on(&settings, &top) {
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
            wrapper_dir(env).filter(|_| is_on(dir, top))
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
        self.apply_from(env, &daily_env);
    }

    fn apply_from(&self, env: &mut Vec<(OsString, OsString)>, parent: Env) {
        let is_path = |name: &OsString| {
            name.to_str().is_some_and(|n| if cfg!(windows) { n.eq_ignore_ascii_case("PATH") } else { n == "PATH" })
        };
        match env.iter_mut().find(|(name, _)| is_path(name)) {
            Some((_, value)) => *value = self.path(Some(value)),
            None => env.push(("PATH".into(), self.path(None))),
        }
        for name in ROUTE_ENV {
            if let Some(value) = parent(name) {
                env.push((name.into(), value));
            }
        }
        // The child does not get XDG_DATA_HOME, so mise must be told where the
        // wrapper it is dispatched from lives.
        if parent("MISE_DATA_DIR").is_none() && self.dir.ends_with("command-wrappers/bin") {
            if let Some(data) = self.dir.ancestors().nth(2) {
                env.push(("MISE_DATA_DIR".into(), data.into()));
            }
        }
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
/// user's own files are read, and leaves only a prompt hook behind.
#[cfg(unix)]
const ZSH_ENV: &str = r#"# Written by SlashIt for the terminals of a project with the mbx integration on.
if [[ -n "$SLASHIT_USER_ZDOTDIR" ]]; then export ZDOTDIR="$SLASHIT_USER_ZDOTDIR"; else unset ZDOTDIR; fi
unset SLASHIT_USER_ZDOTDIR
[[ -r "${ZDOTDIR:-$HOME}/.zshenv" ]] && . "${ZDOTDIR:-$HOME}/.zshenv"
__slashit_cargo_route() {
  case ":$PATH" in ":$SLASHIT_CARGO_ROUTE:"*) ;; *) export PATH="$SLASHIT_CARGO_ROUTE:$PATH" ;; esac
}
typeset -ga precmd_functions
precmd_functions+=(__slashit_cargo_route)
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
        || mise_data_dir(env)
            .and_then(|d| std::fs::read_dir(d.join("installs/mr-boxington")).ok())
            .is_some_and(|mut versions| versions.next().is_some())
}

/// Whether `dir` is a Rust project: a manifest at its root or one level down
/// (`src-tauri/`), or a pinned toolchain.
fn is_rust(dir: &Path) -> bool {
    let root = ["Cargo.toml", "rust-toolchain.toml", "rust-toolchain"];
    root.iter().any(|name| dir.join(name).is_file())
        || std::fs::read_dir(dir)
            .is_ok_and(|entries| entries.flatten().any(|e| e.path().join("Cargo.toml").is_file()))
}

/// Whether the project fixes Cargo's target directory. mbx leaves an explicit
/// one where it is, so builds still grow there.
fn explicit_target_dir(dir: &Path) -> bool {
    [".cargo/config.toml", ".cargo/config"].iter().any(|name| {
        std::fs::read_to_string(dir.join(name))
            .ok()
            .and_then(|text| text.parse::<DocumentMut>().ok())
            .is_some_and(|doc| doc.get("build").and_then(|b| b.get("target-dir")).is_some())
    })
}

/// The integrations offered to the project at `path`. Empty when it is not a
/// Rust project.
pub fn list(path: &Path) -> Vec<BuildIntegration> {
    list_with(path, &daily_env)
}

fn list_with(path: &Path, env: Env) -> Vec<BuildIntegration> {
    if !is_rust(path) {
        return Vec::new();
    }
    let (settings, top) = settings_dir(path);
    let enabled = is_on(&settings, &top);
    let mut missing = Vec::new();
    if find_program("mise", env).is_none() {
        missing.push("mise is not installed, or SlashIt cannot find it. See https://mise.jdx.dev.".to_string());
    }
    if !mbx_installed(env) {
        missing.push(
            "mbx (mr-boxington) is not installed, or SlashIt cannot find it. Install it, then run `mbx setup`. \
             See https://mr-boxington.jdx.dev."
                .to_string(),
        );
    }
    let mut warnings = Vec::new();
    if enabled {
        if usable_shim(env).is_none() {
            warnings.push(if route_from(path, env).is_some() {
                "mbx's Cargo shim is not installed, so mise's own Cargo wrapper is used. It works only in \
                 checkouts whose mise configuration has this option: commit it so new tasks get it, or run \
                 `mbx setup` to cover every checkout."
                    .to_string()
            } else {
                "Plain Cargo is not routed through mbx yet: there is no working Cargo shim and no mise Cargo \
                 wrapper. Run `mbx setup`."
                    .to_string()
            });
        }
        if explicit_target_dir(&settings) {
            warnings.push(
                "This project sets `build.target-dir` in .cargo/config.toml. mbx caches its builds but does not \
                 move or prune a target directory chosen that way, so it still grows in each checkout."
                    .to_string(),
            );
        }
    }
    vec![BuildIntegration {
        id: MBX.to_string(),
        name: "mbx (mr-boxington) build cache".to_string(),
        description: "Runs plain cargo through mbx in this project's tasks, reviews and terminals, so builds \
                      share one managed store instead of filling each checkout. Saved as mr_boxington on the \
                      Rust tool in the project's mise configuration."
            .to_string(),
        enabled,
        missing,
        warnings,
    }]
}

/// Turns the integration `id` on or off for the project at `path`.
pub async fn set(path: &Path, id: &str, on: bool) -> Result<(), String> {
    if id != MBX {
        return Err(format!("Unknown build integration: {id}"));
    }
    let status = list(path).pop().ok_or("This is not a Rust project, so mbx does not apply to it")?;
    if on && !status.missing.is_empty() {
        return Err(status.missing.join("\n"));
    }
    let (dir, _) = settings_dir(path);
    let version = match toolchain_channel(&dir) {
        Some(channel) => channel,
        None => mise_rust_version(&dir).await.unwrap_or_else(|| "stable".to_string()),
    };
    if !write_option(&dir, on, &version)? {
        return Ok(());
    }
    // Only mise's wrapper needs this: mise adds or removes it on reshim. The
    // setting is saved either way, and `list` reports a missing route.
    if usable_shim(&daily_env).is_none() {
        if let Err(e) = run_mise(&dir, &["reshim"]).await {
            eprintln!("[build-integrations] mise reshim failed: {e}");
        }
    }
    Ok(())
}

/// Records the option in the project's mise configuration in `dir`. `false`
/// when there was nothing to turn off.
fn write_option(dir: &Path, on: bool, version: &str) -> Result<bool, String> {
    let path = match configured_in(dir) {
        Some((path, _)) => path,
        None if !on => return Ok(false),
        // The shared file, never the personal `*.local.toml`.
        None => MISE_FILES
            .iter()
            .filter(|name| !name.contains(".local."))
            .map(|name| dir.join(name))
            .find(|path| path.exists())
            .unwrap_or_else(|| dir.join("mise.toml")),
    };
    // Through a symbolic link, so the link itself is kept.
    let path = path.canonicalize().unwrap_or(path);
    let describe = |e: String| format!("Could not update {}: {e}", path.display());
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(describe(e.to_string())),
    };
    let updated = with_option(&text, on, version).map_err(describe)?;
    slashit_durable_fs::write_atomic(&path, updated.as_bytes(), slashit_durable_fs::Permissions::Preserve)
        .map(|_| true)
        .map_err(|e| describe(e.to_string()))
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
async fn mise_rust_version(dir: &Path) -> Option<String> {
    let out = run_mise(dir, &["ls", "--current", "--json", "rust"]).await.ok()?;
    let tools: serde_json::Value = serde_json::from_str(&out).ok()?;
    tools.get(0)?.get("requested_version")?.as_str().map(str::to_string)
}

/// Runs `mise` in `dir` as the user's own shell would, installing nothing.
async fn run_mise(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mise = find_program("mise", &daily_env).ok_or("mise is not installed")?;
    let mut command = crate::host_process::tokio_command(mise);
    command.args(args).current_dir(dir).env("MISE_AUTO_INSTALL", "0").stdin(std::process::Stdio::null()).kill_on_drop(true);
    for name in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"] {
        match daily_env(name) {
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
