//! Port of senpi `packages/coding-agent/src/modes/rpc/path-identity-status.ts`.
//!
//! What `mhc host status` says about the path identity resolver: `not_started` until a worker
//! has published its first mount snapshot, `ready` after it, or `unavailable` with why the
//! worker could not start.

pub use maho_rpc_proto::path_identity_status::*;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct MockResolver {
        unavailable: Option<String>,
        snapshot: bool,
    }

    impl PathIdentityResolverView for MockResolver {
        fn unavailable_detail(&self) -> Option<&str> {
            self.unavailable.as_deref()
        }
        fn has_snapshot(&self) -> bool {
            self.snapshot
        }
    }

    #[test]
    fn maps_states_and_parses_wire_shape() {
        let s1 = path_identity_resolver_status(&MockResolver {
            unavailable: None,
            snapshot: false,
        });
        assert_eq!(s1.state, PathIdentityResolverState::NotStarted);
        assert_eq!(s1.detail, None);

        let s2 = path_identity_resolver_status(&MockResolver {
            unavailable: None,
            snapshot: true,
        });
        assert_eq!(s2.state, PathIdentityResolverState::Ready);

        let s3 = path_identity_resolver_status(&MockResolver {
            unavailable: Some("spawn failed".to_owned()),
            snapshot: false,
        });
        assert_eq!(s3.state, PathIdentityResolverState::Unavailable);
        assert_eq!(s3.detail.as_deref(), Some("spawn failed"));

        let parsed = parse_path_identity_resolver_status(&json!({"state":"ready","detail":null}))
            .expect("valid status");
        assert_eq!(parsed, s2);
        assert!(parse_path_identity_resolver_status(&json!({"state":"bogus"})).is_none());
    }
}
