// SPDX-License-Identifier: MPL-2.0
//! A process tree for the Windows termination diagnostic. Never calls a model.
//!
//! Usage: `process_tree_fixture <mode> <dir>`. Modes:
//! - `leader-spawns-child`: writes its pid to `<dir>/leader.pid`, starts a
//!   `child` descendant, then sleeps.
//! - `leader-exits`: as above, but exits 0 as soon as the child is started.
//! - `child`: writes its pid to `<dir>/child.pid`, then sleeps.
//!
//! Every sleep ends after 60 seconds, so a leaked process cannot outlive a run.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

fn write_pid(dir: &Path, name: &str) {
    // Written under a temporary name and renamed, so a reader never sees a partial pid.
    let tmp = dir.join(format!("{name}.tmp"));
    fs::write(&tmp, std::process::id().to_string()).expect("write pid file");
    fs::rename(&tmp, dir.join(name)).expect("publish pid file");
}

fn hold() {
    thread::sleep(Duration::from_secs(60));
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (Some(mode), Some(dir)) = (args.get(1), args.get(2)) else {
        eprintln!("usage: process_tree_fixture <leader-spawns-child|leader-exits|child> <dir>");
        std::process::exit(2);
    };
    let dir = PathBuf::from(dir);
    match mode.as_str() {
        "child" => {
            write_pid(&dir, "child.pid");
            hold();
        }
        "leader-spawns-child" | "leader-exits" => {
            write_pid(&dir, "leader.pid");
            Command::new(std::env::current_exe().expect("own path"))
                .arg("child")
                .arg(&dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn child");
            if mode == "leader-spawns-child" {
                hold();
            }
        }
        other => {
            eprintln!("unknown mode: {other}");
            std::process::exit(2);
        }
    }
}
