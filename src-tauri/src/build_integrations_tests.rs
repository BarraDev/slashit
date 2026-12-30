// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::collections::HashMap;

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[cfg(unix)]
fn executable(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    write(path, text);
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Turning on, checked to change nothing else: turning off again must give the
/// same text with `false`.
fn turned_on(text: &str) -> String {
    let on = with_option(text, true, "1.90").unwrap();
    assert!(entry_is_on(rust_entry(&on.parse().unwrap()).unwrap()), "{on}");
    let off = with_option(&on, false, "1.90").unwrap();
    assert_eq!(off, on.replace("mr_boxington = true", "mr_boxington = false"));
    assert!(!entry_is_on(rust_entry(&off.parse().unwrap()).unwrap()), "{off}");
    on
}

#[test]
fn the_option_is_added_to_each_form_of_a_rust_entry_and_keeps_the_rest() {
    let cases = [
        (
            "# mine\n[tools]\njj = \"0.42.0\"\nrust = \"1.98.1\" # pinned\n\n[env]\nA = \"b\"\n",
            "# mine\n[tools]\njj = \"0.42.0\"\nrust = { version = \"1.98.1\", mr_boxington = true } # pinned\n\n[env]\nA = \"b\"\n",
        ),
        (
            "[tools]\nrust = { version = \"1.99\", components = [\"rust-src\", \"clippy\"], profile = \"minimal\" }\n",
            "[tools]\nrust = { version = \"1.99\", components = [\"rust-src\", \"clippy\"], profile = \"minimal\", mr_boxington = true }\n",
        ),
        (
            "[tools.rust]\nversion = \"1.99\" # why\ntargets = [\"wasm32-unknown-unknown\"]\n",
            "[tools.rust]\nversion = \"1.99\" # why\ntargets = [\"wasm32-unknown-unknown\"]\nmr_boxington = true\n",
        ),
        (
            "[tools]\nrust = [\"1.99\", \"nightly\"]\n",
            "[tools]\nrust = [{ version = \"1.99\", mr_boxington = true }, \"nightly\"]\n",
        ),
        (
            "[tools]\nrust = { version = \"1.99\", mr_boxington = false }\n",
            "[tools]\nrust = { version = \"1.99\", mr_boxington = true }\n",
        ),
        (
            "[tools]\n\"core:rust\" = \"1.99\"\n",
            "[tools]\n\"core:rust\" = { version = \"1.99\", mr_boxington = true }\n",
        ),
        (
            "[tools]\njj = \"0.42.0\"\n",
            "[tools]\njj = \"0.42.0\"\nrust = { version = \"1.90\", mr_boxington = true }\n",
        ),
        ("", "[tools]\nrust = { version = \"1.90\", mr_boxington = true }\n"),
    ];
    for (before, after) in cases {
        assert_eq!(turned_on(before), after);
    }
}

#[test]
fn a_file_that_cannot_be_edited_is_refused() {
    assert!(with_option("[tools\n", true, "1").is_err());
    assert!(with_option("tools = 1\n", true, "1").is_err());
    assert!(with_option("[tools]\nrust = []\n", true, "1").is_err());
}

#[test]
fn the_option_is_written_where_the_rust_entry_is_and_off_creates_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(!write_option(dir, false, "stable").unwrap());
    assert!(!dir.join("mise.toml").exists());

    write(&dir.join("mise.local.toml"), "[tools]\nnode = \"24\"\n");
    assert!(write_option(dir, true, "stable").unwrap());
    assert!(!std::fs::read_to_string(dir.join("mise.local.toml")).unwrap().contains("rust"));
    assert!(is_on(dir, dir), "a new entry goes to the shared mise.toml");

    write(&dir.join("mise.local.toml"), "[tools]\nrust = \"1.99\"\n");
    assert!(!is_on(dir, dir), "the more specific entry replaces the shared one");
    write_option(dir, true, "stable").unwrap();
    assert!(is_on(dir, dir));
}

#[test]
fn a_task_checkout_follows_the_main_checkout() {
    let tmp = tempfile::tempdir().unwrap();
    let main = tmp.path().canonicalize().unwrap().join("repo");
    let checkout = tmp.path().join("task");
    write(&main.join(".git/worktrees/task/commondir"), "../..\n");
    write(&checkout.join(".git"), &format!("gitdir: {}\n", main.join(".git/worktrees/task").display()));
    std::fs::create_dir_all(checkout.join("src-tauri")).unwrap();
    let on = |dir: &Path| {
        let (settings, top) = settings_dir(dir);
        is_on(&settings, &top)
    };
    assert!(!on(&checkout));

    write(&main.join("mise.toml"), "[tools]\nrust = { version = \"1\", mr_boxington = true }\n");
    write(&checkout.join("mise.toml"), "[tools]\nrust = \"1\"\n");
    assert!(on(&main) && on(&checkout) && on(&checkout.join("src-tauri")));

    write(&main.join("mise.toml"), "[tools]\nrust = { version = \"1\", mr_boxington = false }\n");
    assert!(!on(&checkout));
}

#[test]
fn the_route_goes_first_once_and_the_child_gets_the_users_mbx_settings() {
    let route = CargoRoute { dir: "/data/mise/command-wrappers/bin".into() };
    let parent = |name: &str| (name == "MBX_GC_MIN_FREE_SIZE").then(|| OsString::from("45GiB"));
    let old = std::env::join_paths(["/usr/bin", "/data/mise/command-wrappers/bin", "/bin"]).unwrap();
    let mut env = vec![(OsString::from("PATH"), old)];
    route.apply_from(&mut env, &parent);
    let env: HashMap<_, _> = env.into_iter().collect();
    let path: Vec<_> = std::env::split_paths(&env[&OsString::from("PATH")]).collect();
    assert_eq!(path, ["/data/mise/command-wrappers/bin", "/usr/bin", "/bin"].map(PathBuf::from));
    assert_eq!(env[&OsString::from("MBX_GC_MIN_FREE_SIZE")], "45GiB");
    assert_eq!(env[&OsString::from("MISE_DATA_DIR")], "/data/mise");
}

#[cfg(unix)]
#[test]
fn the_shim_is_preferred_a_broken_one_is_skipped_and_the_wrapper_needs_the_checkouts_option() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, dir) = (tmp.path().join("home"), tmp.path().join("task"));
    std::fs::create_dir_all(&dir).unwrap();
    let env = |name: &str| (name == "HOME").then(|| home.clone().into_os_string());
    assert_eq!(route_from(&dir, &env), None);

    let wrapper = home.join(".local/share/mise/command-wrappers/bin");
    executable(&wrapper.join("cargo"), "#!/bin/sh\n");
    assert_eq!(route_from(&dir, &env), None, "mise would not wrap Cargo here");
    write(&dir.join("mise.toml"), "[tools]\nrust = { version = \"1\", mr_boxington = true }\n");
    assert_eq!(route_from(&dir, &env).unwrap().dir, wrapper);

    let shim = home.join(".local/share/mbx/bin");
    executable(&shim.join("cargo"), "#!/bin/sh\n");
    write(&shim.join("mbx-target"), "/gone/mbx\n");
    assert_eq!(route_from(&dir, &env).unwrap().dir, wrapper, "the shim's mbx was removed");
    write(&shim.join("mbx-target"), &format!("{}\n", shim.join("cargo").display()));
    assert_eq!(route_from(&dir, &env).unwrap().dir, shim);
}

#[cfg(unix)]
#[test]
fn the_settings_say_what_is_missing_and_what_does_not_take_effect() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, dir) = (tmp.path().join("home"), tmp.path().join("p"));
    std::fs::create_dir_all(&dir).unwrap();
    let env = |name: &str| (name == "HOME").then(|| home.clone().into_os_string());
    assert!(list_with(&dir, &env).is_empty(), "not a Rust project");

    write(&dir.join("src-tauri/Cargo.toml"), "");
    let off = list_with(&dir, &env).pop().unwrap();
    assert!(!off.enabled);
    assert!(off.missing[0].contains("mise") && off.missing[1].contains("mbx"), "{off:?}");

    executable(&home.join(".local/bin/mise"), "#!/bin/sh\n");
    executable(&home.join(".local/bin/mbx"), "#!/bin/sh\n");
    write(&dir.join("mise.toml"), "[tools]\nrust = { version = \"1\", mr_boxington = true }\n");
    let unrouted = list_with(&dir, &env).pop().unwrap();
    assert!(unrouted.enabled && unrouted.missing.is_empty());
    assert!(unrouted.warnings[0].contains("mbx setup"), "{unrouted:?}");

    executable(&home.join(".local/share/mbx/bin/cargo"), "#!/bin/sh\n");
    assert!(list_with(&dir, &env).pop().unwrap().warnings.is_empty());
    write(&dir.join(".cargo/config.toml"), "[build]\ntarget-dir = \"target\"\n");
    assert!(list_with(&dir, &env).pop().unwrap().warnings[0].contains("target-dir"));
}

/// Runs this same test again in a child process whose HOME is a fresh directory
/// with an mbx shim and shell startup files that put another `cargo` first, and
/// there starts a Claude run and a terminal in a Task Checkout.
#[cfg(unix)]
#[test]
fn a_run_and_a_terminal_in_a_task_checkout_resolve_cargo_to_the_shim_only_while_it_is_on() {
    const CHILD: &str = "SLASHIT_TEST_CARGO_ROUTE_HOME";
    if let Some(home) = std::env::var_os(CHILD) {
        return in_child(Path::new(&home));
    }
    if !Path::new("/bin/bash").exists() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    executable(&home.join(".local/share/mbx/bin/cargo"), "#!/bin/sh\n");
    write(&home.join(".local/share/mbx/bin/mbx-target"), &format!("{}\n", home.join("mbx").display()));
    executable(&home.join("mbx"), "#!/bin/sh\n");
    executable(&home.join(".cargo/bin/cargo"), "#!/bin/sh\n");
    write(
        &home.join(".bash_profile"),
        "export PATH=\"$HOME/.cargo/bin:$PATH\"\nPROMPT_COMMAND='PATH=\"$HOME/.cargo/bin:$PATH\"'\n",
    );
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "build_integrations::tests::a_run_and_a_terminal_in_a_task_checkout_resolve_cargo_to_the_shim_only_while_it_is_on",
            "--nocapture",
        ])
        .env_clear()
        .env(CHILD, &home)
        .env("HOME", &home)
        .env("XDG_RUNTIME_DIR", home.join("run"))
        .env("SHELL", "/bin/bash")
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
fn in_child(home: &Path) {
    let main = home.join("repo");
    let checkout = home.join("task");
    write(&main.join(".git/worktrees/task/commondir"), "../..\n");
    write(&checkout.join(".git"), &format!("gitdir: {}\n", main.join(".git/worktrees/task").display()));
    let shim = home.join(".local/share/mbx/bin/cargo").display().to_string();
    let plain = home.join(".cargo/bin/cargo").display().to_string();

    write(&main.join("mise.toml"), "[tools]\nrust = { version = \"1\", mr_boxington = true }\n");
    assert_eq!(agent_cargo(home, &checkout), shim);
    assert_eq!(terminal_cargo(&checkout), shim);

    write(&main.join("mise.toml"), "[tools]\nrust = { version = \"1\", mr_boxington = false }\n");
    assert_eq!(agent_cargo(home, &checkout), plain);
    assert_eq!(terminal_cargo(&checkout), plain);
}

/// The whole path with the real mbx: a run SlashIt starts in the Task Checkout
/// `SLASHIT_TEST_MBX_CHECKOUT` builds with plain Cargo. The project has to have
/// the integration on, and HOME the shim `mbx setup` installs. Run it by name
/// with `--ignored --exact`.
#[cfg(unix)]
#[test]
#[ignore] // Needs mbx, a Rust toolchain and a prepared checkout
fn a_real_build_from_a_run_goes_to_the_mbx_store() {
    let checkout = PathBuf::from(std::env::var_os("SLASHIT_TEST_MBX_CHECKOUT").expect("a prepared checkout"));
    let route = cargo_route(&checkout).expect("the integration is on and has a route");
    let tmp = tempfile::tempdir().unwrap();
    let answer = tmp.path().join("answer");
    let stub = tmp.path().join("claude-stub");
    executable(
        &stub,
        &format!(
            "#!/bin/bash\ncat > /dev/null\n. \"$CLAUDE_ENV_FILE\"\n{{ command -v cargo; cargo build && cargo test && cargo clippy; \
             echo \"exit=$?\"; \"$(head -1 '{}')\" doctor; }} > '{}' 2>&1\n\
             echo '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\",\"session_id\":\"s\"}}'\n",
            route.dir.join("mbx-target").display(),
            answer.display()
        ),
    );
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        crate::agents::runner::start_stub_in(&stub, &checkout).await.wait().await.expect("the stub succeeds");
    });
    let answer = std::fs::read_to_string(answer).unwrap();
    println!("{answer}");
    assert_eq!(answer.lines().next(), route.dir.join("cargo").to_str());
    assert!(answer.contains("exit=0"));
    assert!(answer.contains("Cargo shim is active and current"));
    let target = checkout.join("target");
    assert!(!target.exists() || target.is_symlink(), "the build grew a target directory in the checkout");
    assert_eq!(terminal_cargo(&checkout), route.dir.join("cargo").to_str().unwrap());
}

/// What a Claude run's Bash resolves `cargo` to: after the user's startup files
/// changed PATH, and after the file the CLI sources before each command.
#[cfg(unix)]
fn agent_cargo(home: &Path, checkout: &Path) -> String {
    let answer = home.join("answer");
    let stub = home.join("claude-stub");
    executable(
        &stub,
        "#!/bin/bash\ncat > /dev/null\n. \"$HOME/.bash_profile\"\n[ -n \"$CLAUDE_ENV_FILE\" ] && . \"$CLAUDE_ENV_FILE\"\ncommand -v cargo > \"$HOME/answer\"\necho '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\",\"session_id\":\"s\"}'\n",
    );
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let runner = crate::agents::runner::start_stub_in(&stub, checkout).await;
        runner.wait().await.expect("the stub succeeds");
    });
    std::fs::read_to_string(answer).unwrap().trim().to_string()
}

#[cfg(unix)]
fn terminal_cargo(checkout: &Path) -> String {
    use std::io::{BufRead, BufReader};
    let dir = checkout.to_str().unwrap().to_string();
    let (mut session, reader) =
        crate::pty::manager::spawn_pty_session("t".into(), 200, 50, Some(dir)).expect("the terminal starts");
    session.write(b"echo \"CAR\"GO=\"$(command -v cargo)\"=END\n").unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(reader).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    loop {
        let line = rx.recv_timeout(Duration::from_secs(20)).expect("the shell answers");
        if let Some((_, rest)) = line.split_once("CARGO=/") {
            return format!("/{}", rest.split_once("=END").expect("one whole answer").0);
        }
    }
}
