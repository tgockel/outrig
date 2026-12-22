# rmcp negotiates protocol revisions it does not fully satisfy

> **Evidence for `plan/todo/0002-47-narrow-or-freeze-the-low-level-surfaces.md`.** This entry is the
> concrete measurement of what an rmcp major costs outrig, which is the input to 0002-47's
> verdict on whether `ProxyServer`'s rmcp coupling is frozen as supported 0.2.x surface or
> narrowed.

`rmcp` 3.1.0 lists every revision it knows in `ProtocolVersion::KNOWN_VERSIONS`, and
`ServerHandler::supported_protocol_versions` defaults to exactly that list. A server that does not
override it therefore agrees to speak whatever the SDK knows -- including, then, revisions whose
*required* response fields rmcp's own constructors leave unset.

That is not hypothetical. `2026-07-28` adopted SEP-2549, which makes `ttlMs` and `cacheScope`
mandatory on paginated list results, but `ListToolsResult::with_all_items` leaves both `None` and
both are `skip_serializing_if = "Option::is_none"`. Upgrading rmcp 2.2 -> 3.1 (`9cd2b83b`) silently
moved outrig onto that revision, and every conforming client -- Claude Code among them -- began
rejecting `tools/list` outright and loading zero tools. No outrig source changed; the ceiling moved
underneath it. Fixed by emitting the fields and pinning
`outrig::mcp_proxy::SUPPORTED_PROTOCOL_VERSIONS`.

rmcp has since closed both gaps itself, which 3.17.0 was read for:

1. **Required fields.** Since 3.5.1 it fills in a cache field a `2026-07-28` result leaves out, as
   already stale (`ttlMs: 0`) and private; since 3.12 it leaves both out for a client on an older
   revision. Both servers still set their own, which say more than the filling does. Whoever adds
   resources or prompts for real gets a valid listing without a tag, and one no client caches.
2. **The other list methods.** Since 3.11 its default handlers answer a list whose capability the
   server does not advertise with method-not-found, so the overrides `c70e37d` added are gone.
   `crates/outrig-cli/tests/mcp_self.rs` holds `outrig mcp self` to it on the wire, and
   `a_list_the_proxy_does_not_advertise_is_no_method` the proxy.

What is left is the review. `SUPPORTED_PROTOCOL_VERSIONS` needs one on every rmcp upgrade: adding an
entry is an assertion that both servers meet that revision's requirements. The regression test in
`crates/outrig-cli/tests/mcp_self.rs` speaks raw JSON-RPC precisely because a typed rmcp client
deserializes the fields into `Option` and cannot see them missing.

The client needs the same, and for the same kind of reason: an upgrade changes it with no compile
error. `session_error_from_rmcp` (`crates/outrig/src/mcp.rs`) classifies
`rmcp::service::ServiceError`, which is `#[non_exhaustive]`, so a variant a later rmcp adds
classifies as `Other` and compiles silently. `every_rmcp_service_error_is_classified` names all
eleven variants rmcp 3.17.0 declares. Defaults move too: 3.4.1 -> 3.17.0 changed the revision a
client offers, bounded each message it reads at 16 MiB, and gave up on some broken streams without
asking the retry policy, none of which a build shows. `crates/outrig/tests/reviewed_rmcp.rs` fails
on an rmcp nobody reviewed, and lists what to read and the test that holds each part.
