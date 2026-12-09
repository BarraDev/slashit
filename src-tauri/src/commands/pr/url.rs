// SPDX-License-Identifier: MPL-2.0
use crate::domain::task::ExternalRef;

/// Parse a GitHub PR URL into an ExternalRef::GithubPr
pub(crate) fn parse_pr_url_to_ref(pr_url: &str) -> Option<ExternalRef> {
    let parts: Vec<&str> = pr_url_address(pr_url).trim_end_matches('/').split('/').collect();
    let pull_idx = parts.iter().position(|&p| p == "pull")?;
    let gh_idx = parts.iter().position(|&p| p == "github.com")?;
    if gh_idx + 2 >= pull_idx {
        return None;
    }
    let number: u32 = parts.get(pull_idx + 1)?.parse().ok()?;
    let repo = format!("{}/{}", parts[gh_idx + 1], parts[gh_idx + 2]);
    Some(ExternalRef::GithubPr {
        url: pr_url.to_string(),
        number,
        repo,
        state: Some("OPEN".to_string()),
        merge_commit: None,
    })
}

/// The address part of a PR URL. A query string or fragment is not part of it,
/// so `pull/42#issuecomment-1` addresses pull request 42.
fn pr_url_address(pr_url: &str) -> &str {
    pr_url.split(['?', '#']).next().unwrap_or(pr_url)
}

pub(super) fn parse_pr_url(pr_url: &str) -> Result<(String, String), String> {
    let parts: Vec<&str> = pr_url_address(pr_url).trim_end_matches('/').split('/').collect();
    let pull_idx = parts
        .iter()
        .position(|&p| p == "pull")
        .ok_or("Not a GitHub PR URL (missing /pull/ segment)")?;

    if pull_idx + 1 >= parts.len() {
        return Err("PR URL missing number after /pull/".to_string());
    }

    let number = parts[pull_idx + 1];
    if !number.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("Invalid PR number: {}", number));
    }

    let repo_idx = parts
        .iter()
        .position(|&p| p == "github.com")
        .ok_or("Not a GitHub URL")?;

    if repo_idx + 2 >= pull_idx {
        return Err("Invalid GitHub PR URL format".to_string());
    }

    Ok((
        format!("{}/{}", parts[repo_idx + 1], parts[repo_idx + 2]),
        number.to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::task::ExternalRef;

    #[test]
    fn parse_pr_url_valid() {
        let result = parse_pr_url_to_ref("https://github.com/acme/widgets/pull/42");
        assert!(result.is_some());
        let r = result.unwrap();
        match r {
            ExternalRef::GithubPr {
                url,
                number,
                repo,
                state,
                ..
            } => {
                assert_eq!(url, "https://github.com/acme/widgets/pull/42");
                assert_eq!(number, 42);
                assert_eq!(repo, "acme/widgets");
                assert_eq!(state, Some("OPEN".to_string()));
            }
            _ => panic!("Expected GithubPr variant"),
        }
    }

    #[test]
    fn parse_pr_url_trailing_slash() {
        let result = parse_pr_url_to_ref("https://github.com/org/repo/pull/7/");
        assert!(result.is_some());
        match result.unwrap() {
            ExternalRef::GithubPr { number, .. } => assert_eq!(number, 7),
            _ => panic!("Expected GithubPr"),
        }
    }

    #[test]
    fn parse_pr_url_ignores_a_query_string_and_a_fragment() {
        for url in [
            "https://github.com/org/repo/pull/42?x=1",
            "https://github.com/org/repo/pull/42#discussion_r1",
        ] {
            match parse_pr_url_to_ref(url).expect(url) {
                ExternalRef::GithubPr { number, repo, .. } => {
                    assert_eq!(number, 42, "{url}");
                    assert_eq!(repo, "org/repo", "{url}");
                }
                _ => panic!("Expected GithubPr for {url}"),
            }
            // The strict parser the head and review checks use must agree with the poll's.
            assert_eq!(parse_pr_url(url), Ok(("org/repo".to_string(), "42".to_string())), "{url}");
        }
    }

    #[test]
    fn parse_pr_url_invalid_no_pull() {
        let result = parse_pr_url_to_ref("https://github.com/org/repo/issues/42");
        assert!(result.is_none());
    }

    #[test]
    fn parse_pr_url_invalid_no_number() {
        let result = parse_pr_url_to_ref("https://github.com/org/repo/pull/");
        assert!(result.is_none());
    }
}
