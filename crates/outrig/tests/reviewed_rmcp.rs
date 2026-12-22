//! The rmcp the MCP client was reviewed against is the one the workspace
//! locks.
//!
//! The classifiers in `src/mcp.rs` -- `session_error_from_rmcp` over
//! `ServiceError` and `init_error_class` over `ClientInitializeError` -- and
//! `http_class` over `StreamableHttpError`, in `src/mcp/http.rs`, match
//! `#[non_exhaustive]` enums, so a variant an upgrade adds lands in a wildcard
//! without a compile error. The HTTP one also reads a status from the text
//! rmcp writes for a POST it could not use, `HTTP <status>: <body>`. The tolerant `tools/list` stands on the order of
//! rmcp's untagged `ServerResult`: a page its typed decode refuses arrives as
//! `CustomResult`, the last variant, unless an earlier one takes it first. And
//! some of what the client relies on is a default no variant names: the
//! revision it offers, the largest message it reads, and which failures end a
//! broken stream's resumes with the retry policy not asked. This holds the lock
//! to the release they were last read against, so the upgrade cannot land
//! without the review.
//!
//! It reads the workspace's `Cargo.lock`, which a package does not carry: in
//! an unpacked or vendored copy the path is missing, or is a consumer's lock
//! with an rmcp of its own. So it is `exclude`d from the package, as
//! `public_api_boundary.rs` is, and strict in the repo.

use std::path::Path;

/// The rmcp release the classifiers were last reviewed against.
const REVIEWED_RMCP: &str = "3.17.0";

#[test]
fn the_locked_rmcp_is_the_reviewed_one() {
    let lock = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock");
    let lock =
        std::fs::read_to_string(&lock).unwrap_or_else(|e| panic!("read {}: {e}", lock.display()));
    let locked: Vec<&str> = lock
        .split("[[package]]")
        .filter(|package| package.contains("\nname = \"rmcp\"\n"))
        .filter_map(|package| {
            package
                .lines()
                .find_map(|line| line.strip_prefix("version = \""))
                .map(|version| version.trim_end_matches('"'))
        })
        .collect();
    assert_eq!(
        locked,
        [REVIEWED_RMCP],
        "rmcp moved from the {REVIEWED_RMCP} the MCP client was reviewed against. Review, then \
         raise REVIEWED_RMCP: `session_error_from_rmcp` against `ServiceError` \
         (every_rmcp_service_error_is_classified) and `init_error_class` against \
         `ClientInitializeError` (every_rmcp_init_error_is_classified) and `http_class` \
         against `StreamableHttpError` (every_rmcp_http_error_is_classified) for variants the \
         wildcards would file away, and the `HTTP <status>` text `status_said` reads; the \
         revision a client offers (a_client_offers_a_revision_with_a_handshake); each bound on \
         the size of a message it reads (a_result_past_rmcps_own_limit_comes_through); the \
         failures a stream is not resumed after, whatever its retry policy \
         (a_standing_stream_refused_for_good_is_a_disconnect), and what a call whose stream it \
         was ends as (a_call_whose_stream_is_refused_for_good_may_have_dispatched); the statuses \
         whose JSON-RPC error rmcp drops (a_call_refused_by_status_leaves_the_service_up); what a \
         result it decodes holds for a field sent as `null` (a_null_structured_content_is_none); \
         the HTTP client's session recovery, kept off; `ServerResult`'s variants before `CustomResult` \
         against `list_every_page`'s seam (a_page_the_typed_decode_refuses_arrives_whole); \
         `SUPPORTED_PROTOCOL_VERSIONS` in mcp_proxy.rs against the revisions the release speaks; \
         and plan/next/rmcp-list-result-spec-gaps.md"
    );
}
