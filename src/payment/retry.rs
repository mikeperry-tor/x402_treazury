//! Method rules are separate from transport eligibility and payment authority.
#[derive(Clone, Copy)]
pub(super) struct MethodRetryPolicy {
    pub non_read: bool,
    pub unsigned_replay: bool,
    pub unrestricted: bool,
}

impl MethodRetryPolicy {
    pub fn for_method(method: &str, private: bool) -> Self {
        let read = matches!(method, "GET" | "HEAD");
        Self {
            non_read: !read,
            unsigned_replay: read || (!private && method == "POST"),
            unrestricted: !private,
        }
    }

    // Price handoff only needs unrestricted routing. A damaged signer,
    // insufficient funds or payment through a relay also needs replay authority.
    pub fn can_retry_with_another_payer(self) -> bool {
        self.unrestricted && self.unsigned_replay
    }
}

#[test]
fn method_and_private_headers_bound_replay_independently_of_price_handoff() {
    for method in ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"] {
        let read = matches!(method, "GET" | "HEAD");
        for private in [false, true] {
            let policy = MethodRetryPolicy::for_method(method, private);
            assert_eq!(policy.non_read, !read);
            assert_eq!(policy.unrestricted, !private);
            assert_eq!(
                policy.unsigned_replay,
                read || (method == "POST" && !private)
            );
            assert_eq!(
                policy.can_retry_with_another_payer(),
                !private && (read || method == "POST")
            );
        }
    }
}
