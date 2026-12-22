//! What Codacy doesn't say about pull requests, asked of the Git host.
//! Codacy reports a merged pull request and one closed without merging alike
//! ("Closed"); GitHub says which were merged.

use crate::cloud::{Repository, encode_path_segment};
use serde::Deserialize;
use std::collections::BTreeMap;
use zed_extension_api::{self as zed, serde_json};

/// GitHub's largest page.
const PAGE_SIZE: u32 = 100;

/// Whether each of the repository's most recently updated closed pull
/// requests was merged, by number. Asks GitHub without a token, which works
/// for public repositories. `None` when the repository isn't on GitHub.
pub fn closed_pull_requests_merged(
    repository: &Repository,
) -> Option<Result<BTreeMap<u32, bool>, String>> {
    if repository.provider != "gh" {
        return None;
    }
    let result = zed::http_client::HttpRequest::builder()
        .method(zed::http_client::HttpMethod::Get)
        .url(closed_pull_requests_url(repository))
        .header("Accept", "application/vnd.github+json")
        // GitHub refuses requests without a User-Agent.
        .header("User-Agent", "codacy-for-lathe")
        .build()
        .and_then(|request| request.fetch().map_err(|error| explain_http_error(&error)))
        .and_then(|response| parse_closed_pull_requests(&response.body));
    Some(result)
}

fn closed_pull_requests_url(repository: &Repository) -> String {
    format!(
        "https://api.github.com/repos/{}/{}/pulls?state=closed&sort=updated&direction=desc&per_page={PAGE_SIZE}",
        encode_path_segment(&repository.organization),
        encode_path_segment(&repository.name)
    )
}

fn parse_closed_pull_requests(body: &[u8]) -> Result<BTreeMap<u32, bool>, String> {
    #[derive(Deserialize)]
    struct ClosedPullRequest {
        number: u32,
        merged_at: Option<String>,
    }
    let closed: Vec<ClosedPullRequest> = serde_json::from_slice(body)
        .map_err(|error| format!("GitHub sent an unexpected pull request list: {error}"))?;
    Ok(closed
        .into_iter()
        .map(|pull_request| (pull_request.number, pull_request.merged_at.is_some()))
        .collect())
}

/// Lathe reports failed requests as "failed to fetch '<url>': status code
/// <n>". Turns the codes with a likely cause into one.
fn explain_http_error(error: &str) -> String {
    let status = error
        .rsplit_once("status code ")
        .and_then(|(_, code)| code.trim().parse::<u16>().ok());
    match status {
        Some(404) => "GitHub doesn't show this repository's pull requests without signing \
                      in (it may be private)"
            .to_string(),
        Some(403 | 429) => {
            "GitHub's limit for requests without signing in was reached; try again later"
                .to_string()
        }
        _ => format!("GitHub couldn't be reached ({error})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_which_closed_pull_requests_were_merged() {
        let body = serde_json::json!([
            { "number": 70, "state": "closed", "merged_at": null },
            { "number": 69, "state": "closed", "merged_at": "2026-12-21T20:41:08Z" },
        ]);
        let merged = parse_closed_pull_requests(body.to_string().as_bytes()).expect("parsing");
        assert_eq!(merged.get(&70), Some(&false));
        assert_eq!(merged.get(&69), Some(&true));
        assert!(
            parse_closed_pull_requests(br#"{"message":"Not Found"}"#)
                .expect_err("an object isn't a list")
                .contains("unexpected")
        );
    }

    #[test]
    fn asks_for_the_newest_closed_pull_requests() {
        let repository = Repository {
            provider: "gh",
            organization: "paterschris".to_string(),
            name: "lathe".to_string(),
        };
        assert_eq!(
            closed_pull_requests_url(&repository),
            "https://api.github.com/repos/paterschris/lathe/pulls?state=closed&sort=updated&direction=desc&per_page=100"
        );
        let gitlab = Repository {
            provider: "gl",
            ..repository
        };
        assert!(closed_pull_requests_merged(&gitlab).is_none());
        assert!(explain_http_error("status code 404").contains("private"));
        assert!(explain_http_error("status code 403").contains("limit"));
    }
}
