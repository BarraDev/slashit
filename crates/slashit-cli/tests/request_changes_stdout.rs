//! `slashit request-changes --json` leaves exactly one parseable JSON answer on
//! stdout; the confirmation text for the person goes to stderr.
#![cfg(unix)]

use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::process::Command;
use std::time::Duration;

const TASK: &str = "7fb94290-211e-4f51-82d4-f5d1c4541e34";
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

#[test]
fn the_json_answer_is_the_only_thing_on_stdout() {
    let dir = std::env::temp_dir().join(format!("slashit-reqchg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch directory");
    let socket = dir.join("ipc.sock");
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).expect("bind fake endpoint");

    // A fake instance: answers the two reads, then the filed request, and
    // records the commands it saw.
    let server = std::thread::spawn(move || {
        let mut seen = Vec::new();
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().expect("client connects");
            stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
            let mut request = String::new();
            let _ = stream.read_to_string(&mut request);
            let data = if request.contains("\"get_review_state\"") {
                seen.push("review");
                serde_json::json!({"title": "T", "status": "human_review", "decisions": [],
                    "approval": {"coverage": "not_applicable", "branch_tip": COMMIT}})
            } else if request.contains("\"get_delivery_state\"") {
                seen.push("delivery");
                serde_json::json!({})
            } else {
                assert!(request.contains("\"request_operation\""), "{request}");
                assert!(request.contains("\"slashit-cli\""), "{request}");
                seen.push("request");
                serde_json::json!({"request": {"id": "r1"}, "state": "pending"})
            };
            let reply = serde_json::json!({"ok": true, "data": data});
            writeln!(stream, "{reply}").expect("reply");
        }
        seen
    });

    let output = Command::new(env!("CARGO_BIN_EXE_slashit"))
        .args(["--endpoint", &format!("unix:{}", socket.display()), "--timeout", "5", "--json"])
        .args(["request-changes", TASK, "--feedback", "fix the edge case"])
        .output()
        .expect("run slashit request-changes");
    let seen = server.join().expect("fake endpoint finished");
    let _ = std::fs::remove_dir_all(&dir);

    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(seen, ["review", "delivery", "request"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut answers = serde_json::Deserializer::from_str(&stdout).into_iter::<serde_json::Value>();
    let answer = answers.next().expect("one JSON value").expect("parseable JSON");
    assert!(answers.next().is_none(), "exactly one JSON value on stdout:\n{stdout}");
    assert_eq!(answer["state"], "pending");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(COMMIT) && stderr.contains("only a proposal"), "{stderr}");
    assert!(!stdout.contains("only a proposal") && !stdout.contains(COMMIT), "{stdout}");
}
