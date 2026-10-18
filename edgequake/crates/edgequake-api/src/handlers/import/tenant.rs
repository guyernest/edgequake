//! Tenant resolution for the import routes (spec section 4: MUSTs).
//!
//! The tenant is `UUIDv5(trimmed custom:organizationId claim)` under the admin proxy's
//! namespace. The claim comes from the API Gateway request context's validated JWT claims;
//! `X-Tenant-ID` is only ever compared against it, never trusted, and the `"default"`
//! fallback of the older handlers is never used.

use uuid::Uuid;

use super::error::ImportError;

/// Namespace of the admin proxy's `orgToTenantUuid`.
const TENANT_NAMESPACE: &str = "742d0474-e7a6-4584-8a29-e30577a46aba";

/// JWT claim carrying the organisation id.
const ORGANIZATION_CLAIM: &str = "custom:organizationId";

/// `UUIDv5` of the trimmed claim, lowercase hyphenated.
pub fn tenant_from_claim(claim: &str) -> String {
    let ns = Uuid::parse_str(TENANT_NAMESPACE).expect("tenant namespace is a valid UUID");
    Uuid::new_v5(&ns, claim.trim().as_bytes()).to_string()
}

/// Read `authorizer.jwt.claims["custom:organizationId"]` from the JSON in the
/// `x-amzn-request-context` header. `None` when absent, unparseable, not a string or blank.
pub fn organization_claim(request_context: Option<&str>) -> Option<String> {
    let ctx: serde_json::Value = serde_json::from_str(request_context?).ok()?;
    let claim = ctx
        .get("authorizer")?
        .get("jwt")?
        .get("claims")?
        .get(ORGANIZATION_CLAIM)?
        .as_str()?;
    (!claim.trim().is_empty()).then(|| claim.to_string())
}

/// Resolve the caller's tenant, or `invalid_tenant` (400) before any S3 call.
///
/// `x_tenant_id` is `None` when the header is absent; a present header (even blank, which
/// the caller also passes for a value that is not valid text) must equal the claim-derived
/// UUID, compared case-insensitively.
pub fn resolve_tenant(
    request_context: Option<&str>,
    x_tenant_id: Option<&str>,
) -> Result<String, ImportError> {
    let claim = organization_claim(request_context).ok_or_else(ImportError::invalid_tenant)?;
    let tenant = tenant_from_claim(&claim);
    if let Some(header) = x_tenant_id {
        if !header.eq_ignore_ascii_case(&tenant) {
            return Err(ImportError::invalid_tenant());
        }
    }
    Ok(tenant)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::import::fixtures::contract;

    fn context(claim: Option<&str>) -> Option<String> {
        let claims = match claim {
            Some(c) => serde_json::json!({ ORGANIZATION_CLAIM: c, "sub": "u" }),
            None => serde_json::json!({ "sub": "u" }),
        };
        Some(serde_json::json!({ "authorizer": { "jwt": { "claims": claims } } }).to_string())
    }

    #[test]
    fn fixture_tenant_resolution_cases() {
        let c = contract();
        let res = &c["tenant_resolution"];
        assert_eq!(res["namespace_uuid"], TENANT_NAMESPACE);
        assert_eq!(res["claim"], ORGANIZATION_CLAIM);
        let cases = res["cases"].as_array().unwrap();
        assert!(cases.len() >= 10);
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let ctx = context(case["claim"].as_str());
            let header = case["header"].as_str();
            let got = resolve_tenant(ctx.as_deref(), header);
            let expected = &case["expected"];
            if let Some(tenant) = expected["tenant"].as_str() {
                assert_eq!(got.as_deref(), Ok(tenant), "{name}");
            } else {
                let err = got.expect_err(name);
                assert_eq!(
                    err.status.as_u16(),
                    expected["status"].as_u64().unwrap() as u16,
                    "{name}"
                );
                assert_eq!(err.code, expected["code"].as_str().unwrap(), "{name}");
                assert_eq!(err.reason, Some("invalid_tenant"), "{name}");
                assert_eq!(expected["reason"], "invalid_tenant", "{name}");
            }
        }
    }

    #[test]
    fn missing_request_context_is_invalid_tenant() {
        assert!(resolve_tenant(None, None).is_err());
        assert!(resolve_tenant(Some("not json"), None).is_err());
    }

    #[test]
    fn non_string_claim_is_invalid_tenant() {
        let ctx = serde_json::json!({"authorizer":{"jwt":{"claims":{ORGANIZATION_CLAIM: 42}}}})
            .to_string();
        assert!(resolve_tenant(Some(&ctx), None).is_err());
    }

    #[test]
    fn blank_header_is_a_conflict() {
        let ctx = context(Some("org-example-1"));
        assert!(resolve_tenant(ctx.as_deref(), Some("")).is_err());
    }
}
