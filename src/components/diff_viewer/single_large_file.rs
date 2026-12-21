//! A deterministic fixture for the large-diff workload that matters in
//! practice: ONE exceptionally large changed file next to a few normal ones.
//!
//! A many-files-of-moderate-size patch is not that workload. The reproduction
//! case behind this fixture was a 7.4 MiB patch of 124,240 added lines in 8
//! new files, 115,126 of them in a single generated text file. Use it with
//! `scripts/measure-diff-responsiveness.sh`, which documents the validation
//! runbook. The fixture is fixed-seed, so every run and machine sees the same
//! bytes. It contains no data from any real Task.

use super::parse_diff;

/// Added lines of the one large file, matching the reproduction case.
pub(super) const LARGE_FILE_LINES: usize = 115_126;
/// Added lines spread over the normal files, matching the reproduction case.
pub(super) const NORMAL_FILE_LINES: [usize; 7] = [184, 480, 8_384, 5, 29, 32, 0];
pub(super) const FIXTURE_SEED: u64 = 2026;

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn new_file(patch: &mut String, path: &str, lines: usize, state: &mut u64) {
    patch.push_str(&format!(
        "diff --git a/{path} b/{path}\nnew file mode 100644\nindex 0000000..1111111\n--- /dev/null\n+++ b/{path}\n"
    ));
    if lines == 0 {
        return;
    }
    patch.push_str(&format!("@@ -0,0 +1,{lines} @@\n"));
    for line in 0..lines {
        let a = splitmix(state);
        // Lines of varying width (about 40 to 90 bytes), like generated text.
        let pad = "x".repeat((a % 40) as usize);
        patch.push_str(&format!("+src/mod{:04}/item_{line:06}.rs:{} {pad}\n", a % 9973, a >> 40));
    }
}

/// The patch, and the number of added lines it holds.
/// `large_lines` goes into one file; `normal_lines` gives one new file each.
pub(super) fn single_large_file_patch(large_lines: usize, normal_lines: &[usize], seed: u64) -> (String, usize) {
    let mut state = seed;
    let mut patch = String::with_capacity(large_lines * 64);
    new_file(&mut patch, ".task-scratch/fmt_all.txt", large_lines, &mut state);
    for (index, lines) in normal_lines.iter().enumerate() {
        new_file(&mut patch, &format!("fixture/normal/file{index:02}.txt"), *lines, &mut state);
    }
    (patch, large_lines + normal_lines.iter().sum::<usize>())
}

#[test]
fn the_single_large_file_patch_is_the_same_bytes_every_time() {
    let (first, _) = single_large_file_patch(500, &[3, 9], 7);
    let (second, _) = single_large_file_patch(500, &[3, 9], 7);
    assert_eq!(first, second);
    assert_ne!(first, single_large_file_patch(500, &[3, 9], 8).0);
}

#[test]
fn one_file_holds_nearly_every_added_line() {
    let (patch, additions) = single_large_file_patch(2_000, &[10, 20, 0], 1);
    let files = parse_diff(&patch);
    assert_eq!(files.len(), 4);
    assert_eq!(files.iter().map(|f| f.additions).sum::<usize>(), additions);
    let largest = files.iter().map(|f| f.additions).max().unwrap();
    assert_eq!(largest, 2_000);
    assert!(largest * 10 > additions * 9, "one file must dominate the diff");
}

#[test]
fn the_full_size_fixture_has_the_shape_of_the_reproduction_case() {
    let (patch, additions) = single_large_file_patch(LARGE_FILE_LINES, &NORMAL_FILE_LINES, FIXTURE_SEED);
    assert_eq!(additions, 124_240);
    let mib = patch.len() as f64 / (1024.0 * 1024.0);
    assert!((5.0..=9.0).contains(&mib), "fixture is {mib:.2} MiB, expected about 7");
    let files = parse_diff(&patch);
    assert_eq!(files.len(), 1 + NORMAL_FILE_LINES.len());
    assert_eq!(files.iter().map(|f| f.additions).sum::<usize>(), additions);
}

/// Writes the full-size fixture to the file named by `SLASHIT_FIXTURE_OUT`, for
/// `scripts/measure-diff-responsiveness.sh`. Without the variable it does nothing.
#[test]
#[ignore = "fixture writer; run by scripts/measure-diff-responsiveness.sh"]
fn write_single_large_file_patch() {
    let Ok(out) = std::env::var("SLASHIT_FIXTURE_OUT") else {
        return;
    };
    let (patch, _) = single_large_file_patch(LARGE_FILE_LINES, &NORMAL_FILE_LINES, FIXTURE_SEED);
    std::fs::write(&out, patch).expect("the fixture output path is writable");
}

/// Times the full-size fixture's parse on this host. Never runs in CI.
#[test]
#[ignore = "measurement only; run by scripts/measure-diff-responsiveness.sh"]
fn single_large_file_parse_timing() {
    let (patch, additions) = single_large_file_patch(LARGE_FILE_LINES, &NORMAL_FILE_LINES, FIXTURE_SEED);
    let started = std::time::Instant::now();
    let files = parse_diff(&patch);
    let elapsed = started.elapsed();
    println!(
        "single-large-file bytes={} files={} additions={} parse_ms={:.2}",
        patch.len(),
        files.len(),
        additions,
        elapsed.as_secs_f64() * 1000.0
    );
}
