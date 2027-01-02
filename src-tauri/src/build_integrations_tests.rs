// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::collections::HashMap;

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[cfg(unix)]
fn executable(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    crate::test_helpers::write_executable(path, text);
}

fn no_env(_: &str) -> Option<OsString> {
    None
}

fn put_option(dir: &Path, on: bool) -> Option<Previous> {
    write_option(dir, dir, on, "stable", &no_env).unwrap()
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
    assert!(put_option(dir, false).is_none());
    assert!(!dir.join("mise.toml").exists());

    write(&dir.join("mise.local.toml"), "[tools]\nnode = \"24\"\n");
    assert!(put_option(dir, true).is_some());
    assert!(!std::fs::read_to_string(dir.join("mise.local.toml")).unwrap().contains("rust"));
    assert!(is_on(dir, dir, &no_env), "a new entry goes to the shared mise.toml");

    write(&dir.join("mise.local.toml"), "[tools]\nrust = \"1.99\"\n");
    assert!(!is_on(dir, dir, &no_env), "the more specific entry replaces the shared one");
    put_option(dir, true);
    assert!(is_on(dir, dir, &no_env));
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
        is_on(&settings, &top, &no_env)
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
    let parent = |name: &str| {
        ["MBX_GC_MIN_FREE_SIZE", "MBX_CACHE_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "MBX_CARGO_SHIM_MODE", "SECRET"]
            .contains(&name)
            .then(|| OsString::from(format!("/user/{name}")))
    };
    let names = ["MBX_GC_MIN_FREE_SIZE", "MBX_CACHE_DIR", "MBX_CARGO_SHIM_MODE", "SECRET"].map(OsString::from);
    let old = std::env::join_paths(["/usr/bin", "/data/mise/command-wrappers/bin", "/bin"]).unwrap();
    let mut env = vec![(OsString::from("PATH"), old)];
    route.apply_from(&mut env, names.into_iter(), &parent);
    let env: HashMap<_, _> = env.into_iter().map(|(n, v)| (n.into_string().unwrap(), v)).collect();
    let path: Vec<_> = std::env::split_paths(&env["PATH"]).collect();
    assert_eq!(path, ["/data/mise/command-wrappers/bin", "/usr/bin", "/bin"].map(PathBuf::from));
    for name in ["MBX_GC_MIN_FREE_SIZE", "MBX_CACHE_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME"] {
        assert_eq!(env[name], OsString::from(format!("/user/{name}")));
    }
    assert!(!env.contains_key("SECRET") && !env.contains_key("MBX_CARGO_SHIM_MODE"));
    assert_eq!(env["MISE_DATA_DIR"], "/data/mise");
}

/// A shim in `home` whose `mbx-target` is a file that exists.
#[cfg(unix)]
fn install_shim(home: &Path) -> PathBuf {
    let shim = home.join(".local/share/mbx/bin");
    executable(&shim.join("cargo"), "#!/bin/sh\n");
    write(&shim.join("mbx-target"), &format!("{}\n", shim.join("cargo").display()));
    shim
}

#[test]
fn dotted_local_and_fragment_files_are_read_and_written_in_mises_order() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let off = "[tools]\nrust = \"1\"\n";
    // Lowest first: each one added takes over from those before it.
    let ascending = [
        ".config/mise/conf.d/a.toml",
        ".config/mise/config.toml",
        ".config/mise.toml",
        ".mise/config.toml",
        "mise/conf.d/a.toml",
        "mise/conf.d/b.toml",
        "mise/config.toml",
        "mise.toml",
        ".mise.toml",
        ".config/mise/config.local.toml",
        ".mise/config.local.toml",
        "mise/config.local.toml",
        "mise.local.toml",
        ".mise.local.toml",
    ];
    for name in ascending {
        write(&dir.join(name), off);
        assert_eq!(configured_in(dir, &no_env).unwrap().0, dir.join(name), "{name}");
        put_option(dir, true);
        assert!(std::fs::read_to_string(dir.join(name)).unwrap().contains("mr_boxington = true"), "{name}");
        write(&dir.join(name), off);
    }
}

#[test]
fn the_files_of_mise_env_are_read_and_written_in_mises_order() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let env = |name: &str| (name == "MISE_ENV").then(|| OsString::from("ci, dev"));
    // Lowest first: each one added takes over from those before it.
    let ascending = [
        "mise.toml",
        ".config/mise/config.ci.toml",
        "mise.ci.toml",
        ".mise.ci.toml",
        "mise.dev.toml",
        ".mise.dev.toml",
        ".config/mise/config.local.toml",
        ".mise.local.toml",
        ".config/mise/config.ci.local.toml",
        ".mise.ci.local.toml",
        "mise.dev.local.toml",
        ".mise.dev.local.toml",
    ];
    for name in ascending {
        write(&dir.join(name), "[tools]\nrust = \"1\"\n");
        assert_eq!(configured_in(dir, &env).unwrap().0, dir.join(name), "{name}");
        write_option(dir, dir, true, "stable", &env).unwrap();
        assert!(is_on(dir, dir, &env), "{name}");
        assert!(std::fs::read_to_string(dir.join(name)).unwrap().contains("mr_boxington = true"), "{name}");
        write(&dir.join(name), "[tools]\nrust = \"1\"\n");
    }
    assert_eq!(configured_in(dir, &no_env).unwrap().0, dir.join(".mise.local.toml"));
}

#[test]
fn a_miserc_selects_the_environment_when_mise_env_does_not() {
    let tmp = tempfile::tempdir().unwrap();
    let (top, dir) = (tmp.path(), tmp.path().join("p"));
    let off = "[tools]\nrust = \"1\"\n";
    for name in ["mise.toml", "mise.dev.toml", "mise.ci.toml"] {
        write(&dir.join(name), off);
    }
    // Lowest first: each one added takes over from those before it.
    for (miserc, environment) in [
        (top.join(".miserc.toml"), "ci"),
        (dir.join(".config/miserc.toml"), "dev"),
        (dir.join(".miserc.toml"), "ci"),
        (dir.join(".miserc.local.toml"), "dev"),
    ] {
        write(&miserc, &format!("env = [\"{environment}\"]\n"));
        let file = dir.join(format!("mise.{environment}.toml"));
        write_option(&dir, &dir, true, "stable", &no_env).unwrap();
        assert!(is_on(&dir, &dir, &no_env), "{}", miserc.display());
        assert!(std::fs::read_to_string(&file).unwrap().contains("mr_boxington = true"), "{}", miserc.display());
        assert_eq!(std::fs::read_to_string(dir.join("mise.toml")).unwrap(), off);
        write(&file, off);
    }
    // A set `MISE_ENV` wins, also an empty one.
    for (value, file) in [("ci", "mise.ci.toml"), ("", "mise.toml")] {
        let env = |name: &str| (name == "MISE_ENV").then(|| OsString::from(value));
        assert_eq!(configured_in(&dir, &env).unwrap().0, dir.join(file));
    }
}

#[test]
fn turning_off_an_inherited_option_overrides_it_in_the_project_only() {
    let cases = [
        "[tools]\nrust = { version = \"1.99\", components = [\"clippy\"], mr_boxington = true }\n",
        "[tools]\njj = \"1\"\n\n[tools.rust]\nversion = \"1.99\" # why\ncomponents = [\"clippy\"]\nmr_boxington = true\n",
    ];
    for parent in cases {
        let tmp = tempfile::tempdir().unwrap();
        let (top, project) = (tmp.path(), tmp.path().join("project"));
        write(&top.join("mise.toml"), parent);
        write(&project.join("mise.toml"), "[tools]\nnode = \"24\"\n\n[env]\nA = \"b\"\n");
        assert!(is_on(&project, top, &no_env));

        write_option(&project, top, false, "stable", &no_env).unwrap().expect("an override");
        assert!(!is_on(&project, top, &no_env));
        assert_eq!(std::fs::read_to_string(top.join("mise.toml")).unwrap(), parent);
        let text = std::fs::read_to_string(project.join("mise.toml")).unwrap();
        let doc: toml::Table = toml::from_str(&text).expect(&text);
        assert_eq!(doc["tools"]["rust"]["version"].as_str(), Some("1.99"), "{text}");
        assert_eq!(doc["tools"]["rust"]["components"][0].as_str(), Some("clippy"), "{text}");
        assert_eq!(doc["tools"]["node"].as_str(), Some("24"), "{text}");
        assert_eq!(doc["env"]["A"].as_str(), Some("b"), "{text}");
    }
}

#[test]
fn turning_on_keeps_what_an_inherited_entry_carries() {
    let parent = "[tools]\nrust = [{ version = \"1.99\", components = [\"clippy\"], targets = \"wasm32-unknown-unknown\" }, \"nightly\"]\n";
    let tmp = tempfile::tempdir().unwrap();
    let (top, project) = (tmp.path(), tmp.path().join("project"));
    write(&top.join("mise.toml"), parent);
    write(&project.join("mise.toml"), "[tools]\nnode = \"24\"\n");

    write_option(&project, top, true, "stable", &no_env).unwrap().expect("an override");
    assert!(is_on(&project, top, &no_env));
    assert_eq!(std::fs::read_to_string(top.join("mise.toml")).unwrap(), parent);
    let text = std::fs::read_to_string(project.join("mise.toml")).unwrap();
    let doc: toml::Table = toml::from_str(&text).expect(&text);
    let rust = &doc["tools"]["rust"];
    assert_eq!(rust[0]["version"].as_str(), Some("1.99"), "{text}");
    assert_eq!(rust[0]["components"][0].as_str(), Some("clippy"), "{text}");
    assert_eq!(rust[0]["targets"].as_str(), Some("wasm32-unknown-unknown"), "{text}");
    assert_eq!(rust[0]["mr_boxington"].as_bool(), Some(true), "{text}");
    assert_eq!(rust[1].as_str(), Some("nightly"), "{text}");
    assert_eq!(doc["tools"]["node"].as_str(), Some("24"), "{text}");
}

#[test]
fn turning_on_refuses_to_copy_an_inherited_location_dependent_template() {
    let cases = [
        "[tools]\nrust = \"{{ read_file(path='rust-version') | trim }}\"\n",
        "[tools]\nrust = [{ version = \"1.99\", components = [\"{{ config_root }}\"] }]\n",
        "[tools.rust]\nversion = \"{% if 'pin' is file %}1.99{% else %}stable{% endif %}\"\n",
        "[tools]\nrust = \"{{ read_toml(path='versions.toml')['rust'] }}\"\n",
    ];
    for parent in cases {
        let tmp = tempfile::tempdir().unwrap();
        let (top, project) = (tmp.path(), tmp.path().join("project"));
        let child = "[tools]\nnode = \"24\"\n";
        write(&top.join("mise.toml"), parent);
        write(&project.join("mise.toml"), child);

        let error = write_option(&project, top, true, "stable", &no_env).err().expect(parent);
        assert!(error.contains("location-dependent template"), "{error}");
        assert_eq!(std::fs::read_to_string(project.join("mise.toml")).unwrap(), child);
    }
}

#[test]
fn only_template_code_makes_a_template_location_dependent() {
    let dependent = [
        "{{ read_json(path='v.json')['v'] }}",
        "{{ read_yaml(path='v.yaml')['v'] }}",
        "{{ config_source }}",
        "{{- cwd -}}",
        "{{ env['PWD'] }}",
        "{{ env?[ \"PWD\" ] }}",
        "{{ get_env(name='PWD') }}",
        "{{ 'a\\'b' ~ cwd }}",
        "{{ '}}' ~ cwd }}",
        "{# '#}{{ cwd }}",
        "{% raw %}{#{% endraw %}{{ cwd }}",
        "{% raw %}{#{%- endraw -%}{{ cwd }}",
        "{% raw %}{#{%-endraw-%}{{ cwd }}",
    ];
    for template in dependent {
        assert!(is_location_template(template), "{template}");
    }
    let safe = [
        "{{ arch() }}",
        "path:/opt/cwd",
        "{{ 'stable' }}{# cwd #}",
        "{# {{ read_file(path='v') }} #}{{ 'stable' }}",
        "{{ 'cwd' }} exec",
        "{{ \"config_root\" ~ `PWD is file` }}",
        "{{ 'a\\' cwd' }}",
        "{% raw %}{{ cwd }}{% endraw %}",
        "{% if false %}{% raw %}{% endraw_extra %}{{ cwd }}{% endraw %}{% endif %}stable",
        "{% raw %}{% endraw\u{a0}%}{{ cwd }}{% endraw %}",
    ];
    for template in safe {
        assert!(!is_location_template(template), "{template}");
    }
}

#[test]
fn turning_on_copies_a_template_that_only_mentions_a_location_name() {
    let tmp = tempfile::tempdir().unwrap();
    let (top, project) = (tmp.path(), tmp.path().join("project"));
    let version = "{{ 'stable' }}{# cwd #}{{ '' ~ '' }}{% if 'read_file' == 'exec' %}{% endif %}{% if false %}{% raw %}{% endraw_extra %}{{ cwd }}{% endraw %}{% endif %}{% if false %}{% raw %}{% endraw\u{a0}%}{{ cwd }}{% endraw %}{% endif %}";
    write(&top.join("mise.toml"), &format!("[tools]\nrust = \"{version}\"\n"));
    write(&project.join("mise.toml"), "[tools]\nnode = \"24\"\n");

    write_option(&project, top, true, "stable", &no_env).unwrap().expect("an override");
    assert!(is_on(&project, top, &no_env));
    let text = std::fs::read_to_string(project.join("mise.toml")).unwrap();
    let doc: toml::Table = toml::from_str(&text).expect(&text);
    assert_eq!(doc["tools"]["rust"]["version"].as_str(), Some(version), "{text}");
}

#[test]
fn taking_a_write_back_keeps_a_newer_edit() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("mise.toml");
    for before in [Some("[tools]\nrust = \"1\"\n"), None] {
        let _ = std::fs::remove_file(&path);
        if let Some(text) = before {
            write(&path, text);
        }
        put_option(tmp.path(), true).unwrap().restore().unwrap();
        assert_eq!(std::fs::read_to_string(&path).ok().as_deref(), before);

        let previous = put_option(tmp.path(), true).unwrap();
        write(&path, "# newer\n");
        assert!(previous.restore().unwrap_err().contains("newer content was kept"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# newer\n");
    }
}

/// A user's `.zshrc` adds its prompt hook after SlashIt's `.zshenv` did.
#[cfg(unix)]
#[test]
fn a_zsh_terminal_keeps_the_route_first_after_the_users_prompt_hooks() {
    let Ok(zsh) = which::which("zsh") else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let route = CargoRoute { dir: tmp.path().join("shim") };
    executable(&route.dir.join("cargo"), "#!/bin/sh\n");
    executable(&tmp.path().join("plain/cargo"), "#!/bin/sh\n");
    write(
        &tmp.path().join(".zshrc"),
        "rustup_first() { PATH=\"$HOME/plain:$PATH\" }\nprecmd_functions+=(rustup_first)\n",
    );
    let mut terminal = portable_pty::CommandBuilder::new(&zsh);
    terminal.env_remove("ZDOTDIR");
    route_terminal(&mut terminal, &route, tmp.path()).unwrap();
    let mut child = std::process::Command::new(zsh)
        .args(["-d", "-i"])
        .env_clear()
        .env("HOME", tmp.path())
        .env("PATH", terminal.get_env("PATH").unwrap())
        .env("ZDOTDIR", terminal.get_env("ZDOTDIR").unwrap())
        .env("SLASHIT_CARGO_ROUTE", &route.dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    use std::io::Write;
    child.stdin.take().unwrap().write_all(b"command -v cargo\ncommand -v cargo\n").unwrap();
    let output = child.wait_with_output().unwrap();
    let cargo = route.dir.join("cargo").display().to_string();
    assert_eq!(String::from_utf8_lossy(&output.stdout).lines().collect::<Vec<_>>(), [&cargo, &cargo]);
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
    // Where SlashIt looks for programs, but not on the child's PATH.
    executable(&home.join(".local/bin/mbx"), "#!/bin/sh\n");
    assert_eq!(route_from(&dir, &env).unwrap().dir, wrapper, "the shim cannot reach that mbx");
    let on_path = |name: &str| match name {
        "PATH" => Some(home.join(".local/bin").into_os_string()),
        _ => env(name),
    };
    assert_eq!(route_from(&dir, &on_path).unwrap().dir, shim);
    install_shim(&home);
    assert_eq!(route_from(&dir, &env).unwrap().dir, shim);
}

/// A HOME with a stub mise that declares mbx where the project's `mise.toml`
/// mentions it, and whose `reshim` creates a wrapper when `HOME/wraps` exists.
#[cfg(unix)]
fn stub_tools(home: &Path) {
    executable(
        &home.join(".local/bin/mise"),
        "#!/bin/sh\ncase \"$1\" in\n\
         config) if /usr/bin/grep -q mr-boxington mise.toml 2>/dev/null; then echo '[{\"tools\":[\"rust\",\"mr-boxington\"]}]'; \
         elif /usr/bin/grep -q '^mbx ' mise.toml 2>/dev/null; then echo '[{\"tools\":[\"rust\",\"mbx\"]}]'; \
         else echo '[{\"tools\":[\"rust\"]}]'; fi ;;\n\
         reshim) if [ -e \"$HOME/wraps\" ]; then d=\"$HOME/.local/share/mise/command-wrappers/bin\"; \
         /usr/bin/mkdir -p \"$d\"; printf '#!/bin/sh\\n' > \"$d/cargo\"; /usr/bin/chmod 755 \"$d/cargo\"; fi ;;\n\
         *) echo '[]' ;;\nesac\n",
    );
    executable(&home.join(".local/bin/mbx"), "#!/bin/sh\n");
}

#[cfg(unix)]
#[tokio::test]
async fn the_settings_say_what_blocks_it_and_enabling_then_saves_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, dir) = (tmp.path().join("home"), tmp.path().join("p"));
    std::fs::create_dir_all(&dir).unwrap();
    let env = |name: &str| match name {
        "HOME" => Some(home.clone().into_os_string()),
        "SHELL" => Some("/bin/bash".into()),
        _ => None,
    };
    let status = || async { list_with(&dir, &env).await.pop().unwrap() };
    let mise_toml = || std::fs::read_to_string(dir.join("mise.toml")).unwrap();
    let refused = |why: &'static str| {
        let (dir, env) = (&dir, &env);
        async move {
            let before = std::fs::read_to_string(dir.join("mise.toml")).ok();
            let error = set_with(dir, MBX, true, env).await.expect_err(why);
            assert!(error.contains(why), "{error}");
            assert_eq!(std::fs::read_to_string(dir.join("mise.toml")).ok(), before, "nothing is saved");
        }
    };
    assert!(list_with(&dir, &env).await.is_empty(), "not a Rust project");

    write(&dir.join("src-tauri/Cargo.toml"), "");
    refused("mise is not installed").await;
    refused("mbx (mr-boxington) is not installed").await;

    stub_tools(&home);
    refused("mise use mr-boxington").await;

    // Declared with `mise use mbx`: only the missing route is left.
    write(&dir.join("mise.toml"), "[tools]\nmbx = \"latest\"\n");
    let blockers = status().await.blockers;
    assert!(blockers.is_empty(), "{blockers:?}");
    refused("no Cargo shim or mise Cargo wrapper").await;

    write(&dir.join("mise.toml"), "[tools]\nmr-boxington = \"latest\"\n");
    // mbx is installed, but there is neither a shim nor a wrapper to run.
    refused("no Cargo shim or mise Cargo wrapper").await;

    write(&home.join("wraps"), "");
    set_with(&dir, MBX, true, &env).await.unwrap();
    assert!(mise_toml().contains("mr_boxington = true"));
    let wrapped = status().await;
    assert!(wrapped.enabled && wrapped.supported && wrapped.blockers.is_empty(), "{wrapped:?}");
    assert!(wrapped.warnings[0].contains("mbx setup"), "{wrapped:?}");
    set_with(&dir, MBX, false, &env).await.unwrap();

    install_shim(&home);
    assert!(status().await.warnings.is_empty());
    write(&dir.join("src-tauri/.cargo/config.toml"), "[build]\ntarget-dir = \"../target\"\n");
    refused("Build output stays in the checkout").await;
    write(&dir.join("src-tauri/.cargo/config.toml"), "[build]\ntarget-dir = \"../../elsewhere\"\n");
    let outside = status().await;
    assert!(outside.blockers.is_empty() && outside.warnings[0].contains("not to mbx"), "{outside:?}");

    let dash = |name: &str| match name {
        "SHELL" => Some("/bin/dash".into()),
        _ => env(name),
    };
    let unsupported = list_with(&dir, &dash).await.pop().unwrap();
    assert!(!unsupported.supported && unsupported.blockers[0].contains("/bin/dash"), "{unsupported:?}");
    assert!(set_with(&dir, MBX, true, &dash).await.is_err());
}

#[tokio::test]
async fn a_recorded_version_that_differs_from_the_toolchain_file_is_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write(&dir.join("rust-toolchain.toml"), "[toolchain]\nchannel = \"1.91\"\n");
    let warnings = |entry: &str| {
        write(&dir.join("mise.toml"), entry);
        async { list_with(dir, &no_env).await.pop().unwrap().warnings }
    };
    for entry in [
        "[tools]\nrust = \"1.90\"\n",
        "[tools]\nrust = { version = \"1.90\", mr_boxington = false }\n",
        "[tools.rust]\nversion = \"1.90\"\n",
        "[tools]\nrust = [\"1.90\", \"1.91\"]\n",
        "[[tools.rust]]\nversion = \"1.90\"\n",
    ] {
        let found = warnings(entry).await;
        assert_eq!(found.len(), 1, "{entry}: {found:?}");
        assert!(
            found[0].starts_with("mise.toml records Rust \"1.90\"") && found[0].contains("names \"1.91\""),
            "{found:?}"
        );
    }
    for entry in ["[tools]\nrust = { version = \"1.91\", mr_boxington = false }\n", "[tools]\njj = \"0.42.0\"\n"] {
        let found = warnings(entry).await;
        assert!(found.is_empty(), "{entry}: {found:?}");
    }
}

/// A main checkout and its linked worktree are two projects saving one file. A
/// save that fails takes its own write back, never the other's successful one.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_save_does_not_undo_one_made_from_a_linked_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (home, main, linked) = (root.join("home"), root.join("repo"), root.join("linked"));
    write(&main.join(".git/worktrees/linked/commondir"), "../..\n");
    write(&linked.join(".git"), &format!("gitdir: {}\n", main.join(".git/worktrees/linked").display()));
    write(&main.join("Cargo.toml"), "");
    write(&linked.join("Cargo.toml"), "");
    write(&main.join("mise.toml"), "[tools]\nmr-boxington = \"latest\"\n");
    write(&linked.join("mise.toml"), "[tools]\nrust = { version = \"1\", mr_boxington = true }\n");
    stub_tools(&home);
    // The first reshim is slow and fails, the next one adds the wrapper.
    executable(
        &home.join(".local/bin/mise"),
        "#!/bin/sh\ncase \"$1\" in\n\
         config) echo '[{\"tools\":[\"rust\",\"mr-boxington\"]}]' ;;\n\
         reshim) if /usr/bin/mkdir \"$HOME/first\" 2>/dev/null; then /usr/bin/sleep 1; exit 1; fi; \
         d=\"$HOME/.local/share/mise/command-wrappers/bin\"; /usr/bin/mkdir -p \"$d\"; \
         printf '#!/bin/sh\\n' > \"$d/cargo\"; /usr/bin/chmod 755 \"$d/cargo\" ;;\n\
         *) echo '[]' ;;\nesac\n",
    );
    let env = |name: &str| match name {
        "HOME" => Some(home.clone().into_os_string()),
        "SHELL" => Some("/bin/bash".into()),
        _ => None,
    };

    let (first, second) = tokio::join!(set_with(&main, MBX, true, &env), set_with(&linked, MBX, true, &env));
    assert!(first.is_ok() != second.is_ok(), "one save fails: {first:?} {second:?}");
    let saved = std::fs::read_to_string(main.join("mise.toml")).unwrap();
    assert!(saved.contains("mr_boxington = true"), "{saved}");
}

/// mise can declare the tool under either name, and installs it under that one.
#[cfg(unix)]
#[tokio::test]
async fn a_declared_tool_counts_as_installed_only_once_mise_installed_it() {
    for key in ["mbx", "mr-boxington"] {
        let tmp = tempfile::tempdir().unwrap();
        let (home, dir) = (tmp.path().join("home"), tmp.path().join("p"));
        write(&dir.join("Cargo.toml"), "");
        write(&dir.join("mise.toml"), &format!("[tools]\n{key} = \"latest\"\n"));
        stub_tools(&home);
        std::fs::remove_file(home.join(".local/bin/mbx")).unwrap();
        let env = |name: &str| match name {
            "HOME" => Some(home.clone().into_os_string()),
            "SHELL" => Some("/bin/bash".into()),
            _ => None,
        };

        let blockers = list_with(&dir, &env).await.pop().unwrap().blockers;
        assert!(blockers.len() == 1 && blockers[0].contains("is not installed"), "{key}: {blockers:?}");
        std::fs::create_dir_all(home.join(".local/share/mise/installs").join(key).join("1.0.0")).unwrap();
        let blockers = list_with(&dir, &env).await.pop().unwrap().blockers;
        assert!(blockers.is_empty(), "{key}: {blockers:?}");
    }
}

/// Turning it on fails after a wait in `mise reshim`. A process that takes the
/// lock edits after the file is put back; one that does not is kept as it wrote.
#[cfg(unix)]
#[tokio::test]
async fn an_edit_made_while_a_failing_save_waits_is_not_discarded() {
    const BEFORE: &str = "[tools]\nmr-boxington = \"latest\"\n";
    for takes_the_lock in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (home, dir) = (root.join("home"), root.join("p"));
        let file = dir.join("mise.toml");
        write(&dir.join("Cargo.toml"), "");
        write(&file, BEFORE);
        stub_tools(&home);
        executable(
            &home.join(".local/bin/mise"),
            "#!/bin/sh\ncase \"$1\" in\n\
             config) echo '[{\"tools\":[\"rust\",\"mr-boxington\"]}]' ;;\n\
             reshim) : > \"$HOME/waiting\"; while [ ! -e \"$HOME/go\" ]; do /usr/bin/sleep 0.05; done; exit 1 ;;\n\
             *) echo '[]' ;;\nesac\n",
        );
        let env = |name: &str| match name {
            "HOME" => Some(home.clone().into_os_string()),
            "SHELL" => Some("/bin/bash".into()),
            _ => None,
        };
        let append = || {
            let text = std::fs::read_to_string(&file).unwrap();
            std::fs::write(&file, format!("{text}# theirs\n")).unwrap();
        };
        let other = async {
            for _ in 0..1000 {
                if home.join("waiting").exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if takes_the_lock {
                let held = std::fs::File::open(&file).unwrap().try_lock();
                assert!(matches!(held, Err(std::fs::TryLockError::WouldBlock)), "{held:?}");
                write(&home.join("go"), "");
                let _lock = lock_on_disk(&file).await.unwrap();
                append();
            } else {
                append();
                write(&home.join("go"), "");
            }
        };

        let (saved, ()) = tokio::join!(set_with(&dir, MBX, true, &env), other);
        let error = saved.unwrap_err();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.ends_with("# theirs\n"), "{text}");
        assert_eq!(text == format!("{BEFORE}# theirs\n"), takes_the_lock, "{text}");
        assert_eq!(error.contains("newer content was kept"), !takes_the_lock, "{error}");
    }
}

/// What the filesystem under this test's thread does with an exclusive lock.
#[cfg(unix)]
#[derive(Clone, Copy)]
enum Locks {
    Local,
    /// Only a handle open for writing can take one.
    Nfs,
    /// Every attempt fails with this error number.
    Refused(i32),
}

#[cfg(unix)]
thread_local! {
    static LOCKS_HERE: std::cell::Cell<Locks> = const { std::cell::Cell::new(Locks::Local) };
}

#[cfg(unix)]
pub(super) fn try_lock(file: &std::fs::File) -> Result<(), std::fs::TryLockError> {
    use std::os::fd::AsRawFd;
    let refused = match LOCKS_HERE.get() {
        Locks::Local => None,
        // SAFETY: F_GETFL only reads the flags of a descriptor `file` keeps open.
        Locks::Nfs => (unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) } & libc::O_ACCMODE == libc::O_RDONLY)
            .then_some(libc::EBADF),
        Locks::Refused(errno) => Some(errno),
    };
    match refused {
        Some(errno) => Err(std::fs::TryLockError::Error(std::io::Error::from_raw_os_error(errno))),
        None => file.try_lock(),
    }
}

/// Turns the option on, then off, in a project on such a filesystem, and gives
/// back the lock then taken on the saved file.
#[cfg(unix)]
async fn saved_on(locks: Locks, mode: u32) -> Option<std::fs::File> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let (home, dir) = (tmp.path().join("home"), tmp.path().join("p"));
    let file = dir.join("mise.toml");
    write(&dir.join("Cargo.toml"), "");
    write(&file, "[tools]\nmr-boxington = \"latest\"\n");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
    stub_tools(&home);
    install_shim(&home);
    let env = |name: &str| match name {
        "HOME" => Some(home.clone().into_os_string()),
        "SHELL" => Some("/bin/bash".into()),
        _ => None,
    };
    LOCKS_HERE.set(locks);
    let state = || (std::fs::read_to_string(&file).unwrap(), std::fs::metadata(&file).unwrap().permissions().mode());

    for on in [true, false] {
        set_with(&dir, MBX, on, &env).await.unwrap();
        let (text, saved_mode) = state();
        assert!(text.contains(&format!("mr_boxington = {on}")), "{text}");
        assert_eq!(saved_mode & 0o777, mode);
    }
    let before = state();
    let lock = lock_on_disk(&file).await.unwrap();
    assert_eq!(state(), before);
    if lock.is_some() {
        let other = std::fs::File::open(&file).unwrap().try_lock();
        assert!(matches!(other, Err(std::fs::TryLockError::WouldBlock)), "{other:?}");
    }
    lock
}

/// NFS refuses an exclusive lock on a read-only handle, so both the file saved
/// over and the one written must be opened for writing.
#[cfg(unix)]
#[tokio::test]
async fn the_lock_is_taken_where_a_read_only_handle_is_refused() {
    assert!(saved_on(Locks::Nfs, 0o644).await.is_some());
    // A read-only file can still be saved. Root opens it for writing anyway.
    saved_on(Locks::Nfs, 0o444).await;

    // The file written is locked too, not only the one saved over.
    let tmp = tempfile::tempdir().unwrap();
    let written = put_option(tmp.path(), true).unwrap();
    let other = std::fs::File::open(&written.path).unwrap().try_lock();
    assert!(matches!(other, Err(std::fs::TryLockError::WouldBlock)), "{other:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_filesystem_that_cannot_lock_does_not_stop_a_save() {
    for errno in [libc::EBADF, libc::ENOLCK, libc::EOPNOTSUPP, libc::ENOTSUP, libc::ENOSYS] {
        assert!(saved_on(Locks::Refused(errno), 0o644).await.is_none(), "{errno}");
    }
    LOCKS_HERE.set(Locks::Refused(libc::EIO));
    let tmp = tempfile::tempdir().unwrap();
    write(&tmp.path().join("mise.toml"), "");
    let error = lock_on_disk(&tmp.path().join("mise.toml")).await.unwrap_err();
    assert!(error.starts_with("Could not lock"), "{error}");
}

/// OpenCode runs each command with `$SHELL -c`, after its environment was set.
#[cfg(unix)]
#[test]
fn the_shell_of_an_agent_command_keeps_the_route_first() {
    if !Path::new("/bin/bash").exists() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let route = CargoRoute { dir: tmp.path().join("shim") };
    executable(&route.dir.join("cargo"), "#!/bin/sh\n");
    // What the user's zsh would read for `zsh -c`, and put first.
    write(&tmp.path().join(".zshenv"), "export PATH=/elsewhere:$PATH\n");
    let mut env = vec![
        (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
        (OsString::from("SHELL"), OsString::from("/usr/bin/zsh")),
        (OsString::from("HOME"), tmp.path().into()),
    ];
    route.reassert_in_shell(&mut env, tmp.path()).unwrap();
    let shell = env.iter().find(|(name, _)| name == "SHELL").unwrap().1.clone();
    let output = std::process::Command::new(shell)
        .args(["-c", "command -v cargo"])
        .env_clear()
        .envs(env)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), route.dir.join("cargo").to_str().unwrap());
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
        .env("MBX_CACHE_DIR", home.join("store"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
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
    let kept = std::fs::read_to_string(home.join("child-env")).unwrap();
    let expected = [home.join("store"), home.join("config"), home.join(".local/share")].map(|p| p.display().to_string());
    assert_eq!(kept.lines().collect::<Vec<_>>(), expected);

    write(&main.join("mise.toml"), "[tools]\nrust = { version = \"1\", mr_boxington = false }\n");
    assert_eq!(agent_cargo(home, &checkout), plain);
    assert_eq!(terminal_cargo(&checkout), plain);
}

/// The whole path with the real mise and mbx: a run SlashIt starts in the
/// checkout `SLASHIT_TEST_MBX_CHECKOUT` builds with plain Cargo, and turning the
/// integration off gives new runs their Cargo back. The checkout has to have the
/// integration on, and HOME the shim `mbx setup` installs. It edits that
/// checkout's mise configuration. Run it by name with `--ignored --exact`.
#[cfg(unix)]
#[test]
#[ignore] // Needs mise, mbx, a Rust toolchain and a prepared checkout
fn a_real_build_from_a_run_goes_through_mbx() {
    let checkout = PathBuf::from(std::env::var_os("SLASHIT_TEST_MBX_CHECKOUT").expect("a prepared checkout"));
    let route = cargo_route(&checkout).expect("the integration is on and has a route");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let run = |script: String| {
        let tmp = tempfile::tempdir().unwrap();
        let (answer, stub) = (tmp.path().join("answer"), tmp.path().join("claude-stub"));
        executable(
            &stub,
            &format!(
                "#!/bin/bash\ncat > /dev/null\n[ -n \"$CLAUDE_ENV_FILE\" ] && . \"$CLAUDE_ENV_FILE\"\n\
                 {{ {script}; }} > '{}' 2>&1\n\
                 echo '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\",\"session_id\":\"s\"}}'\n",
                answer.display()
            ),
        );
        runtime.block_on(async {
            crate::agents::runner::start_stub_in(&stub, &checkout).await.wait().await.expect("the stub succeeds");
        });
        std::fs::read_to_string(answer).unwrap()
    };
    let answer = run(format!(
        "command -v cargo; cargo build && cargo test && cargo clippy; echo \"exit=$?\"; \"$(head -1 '{}')\" doctor",
        route.dir.join("mbx-target").display()
    ));
    println!("{answer}");
    let routed = route.dir.join("cargo").display().to_string();
    assert_eq!(answer.lines().next(), Some(routed.as_str()));
    assert!(answer.contains("exit=0"));
    assert!(answer.contains("Cargo shim is active and current"));
    assert!(answer.contains("0 failures, 0 warnings"));
    assert_eq!(terminal_cargo(&checkout), routed);

    let target = checkout.join("target");
    let status = runtime.block_on(list(&checkout)).pop().unwrap();
    println!("target: symlink={} directory={}; blockers={:?}", target.is_symlink(), target.is_dir(), status.blockers);
    if pinned_target(&checkout).is_some_and(|pin| pin.inside_checkout) {
        // mbx leaves a pinned target where it is, and the settings say so.
        assert!(target.is_dir() && !target.is_symlink());
        assert!(status.blockers.iter().any(|b| b.starts_with("Build output stays in the checkout")));
    } else {
        assert!(!target.exists() || target.is_symlink(), "the build grew a target directory in the checkout");
    }

    runtime.block_on(set(&checkout, MBX, false)).unwrap();
    assert_eq!(cargo_route(&checkout), None);
    assert_ne!(run("command -v cargo".to_string()).trim(), routed);
}

/// What a Claude run's Bash resolves `cargo` to: after the user's startup files
/// changed PATH, and after the file the CLI sources before each command.
#[cfg(unix)]
fn agent_cargo(home: &Path, checkout: &Path) -> String {
    let answer = home.join("answer");
    let stub = home.join("claude-stub");
    executable(
        &stub,
        "#!/bin/bash\ncat > /dev/null\n. \"$HOME/.bash_profile\"\n[ -n \"$CLAUDE_ENV_FILE\" ] && . \"$CLAUDE_ENV_FILE\"\ncommand -v cargo > \"$HOME/answer\"\nprintf '%s\\n' \"$MBX_CACHE_DIR\" \"$XDG_CONFIG_HOME\" \"$XDG_DATA_HOME\" > \"$HOME/child-env\"\necho '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\",\"session_id\":\"s\"}'\n",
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
