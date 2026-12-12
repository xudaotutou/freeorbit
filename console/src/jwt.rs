//! HS256 JSON Web Token **verification** (Phase 1 — no minting, no RS256 yet).
//!
//! The console is not an identity provider. In `LIMES_CONSOLE_AUTH=jwt` it only *checks* a
//! token an upstream SSO proxy or identity provider already minted for the browser, and turns
//! `sub` / `roles` into the same [`crate::auth::Identity`] every other mode produces. There is
//! deliberately no code here that signs a token: a control plane that could mint its own
//! credentials would have to protect another secret for no gain.
//!
//! ## Why this is hand-written
//!
//! A JOSE library (`jsonwebtoken`, `josekit`, …) would be the honest choice if this crate
//! could take dependencies freely. It cannot: the console's promise is a pure-Rust static
//! musl build with no TLS stack, and the verifier needs exactly two primitives the project
//! already has a use for — SHA-256 ([`sha2`](https://crates.io/crates/sha2), the same crate
//! `host/` and `audit/` use) and, on top of it, HMAC (three lines, RFC 2104). Base64url is
//! twenty lines. So this module is the whole parser, the whole verifier and its whole test
//! suite, instead of a dependency tree.
//!
//! What that buys: the parse surface is tiny and total (no reflection, no `alg` confusion, no
//! key-type negotiation). What it costs, stated plainly:
//!
//! - **HS256 only.** `alg` must be exactly `HS256`; `none` and every asymmetric algorithm are
//!   refused, so algorithm-confusion attacks have no branch to reach.
//! - **One key, no rotation.** `LIMES_CONSOLE_JWT_SECRET` is a single shared HMAC secret.
//!   Rotating it invalidates every live token at once; a `kid`/JWKS key set is future work
//!   (see `docs/multi-user.md`, "Not here yet").
//! - **No `jti` denylist.** A token is valid until `exp`. Revocation is the issuer's problem.
//!
//! ## What is checked
//!
//! | claim | rule |
//! |---|---|
//! | `alg` (header) | exactly `HS256` |
//! | signature | HMAC-SHA256 over `header.payload`, constant-time compared |
//! | `exp` | **required**; `now >= exp` is expired (a token with no expiry never expires, so it is refused rather than trusted forever) |
//! | `nbf` | optional; `now < nbf` is "not valid yet" |
//! | `iss` | checked only when `LIMES_CONSOLE_JWT_ISSUER` is set; missing or different is refused |
//! | `aud` | checked only when `LIMES_CONSOLE_JWT_AUDIENCE` is set; string or array form accepted |
//! | `sub` | required, non-empty; becomes the identity's user name |
//! | `roles` | optional array of strings; containing `LIMES_CONSOLE_ADMIN_ROLE` (`admin`) makes the identity an administrator |
//!
//! There is no clock skew allowance: the deployment's clock and the issuer's clock are
//! assumed to agree, and a generous allowance would be a silently longer token lifetime. If a
//! deployment needs one, it is a deliberate, documented change — not a guess here.

use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

/// The only signature algorithm this build verifies.
pub const ALGORITHM: &str = "HS256";

/// The longest token accepted, in bytes. A JWT is small; a huge one is an attack or a bug.
pub const MAX_TOKEN_BYTES: usize = 8 * 1024;

/// The longest subject (`sub`) accepted. User names become file contents, environment values
/// and launch-record fields, all of which are bounded (see [`crate::auth::validate_user`]).
pub const MAX_SUBJECT_BYTES: usize = 128;

/// What a verified token says about its bearer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedJwt {
    /// The `sub` claim: the person this token speaks for.
    pub subject: String,
    /// True when `roles` contains [`JwtPolicy::admin_role`].
    pub admin: bool,
    /// The `exp` claim, echoed for logging and for tests.
    pub expires_at: u64,
}

/// The deployment's verification policy: the key and the optional claim constraints.
#[derive(Debug, Clone, Copy)]
pub struct JwtPolicy<'a> {
    /// The HS256 shared secret (`LIMES_CONSOLE_JWT_SECRET`), as raw bytes.
    pub secret: &'a [u8],
    /// When set, `iss` must equal this (`LIMES_CONSOLE_JWT_ISSUER`).
    pub issuer: Option<&'a str>,
    /// When set, `aud` must contain this (`LIMES_CONSOLE_JWT_AUDIENCE`).
    pub audience: Option<&'a str>,
    /// The role that grants administrator rights (`LIMES_CONSOLE_ADMIN_ROLE`, default `admin`).
    pub admin_role: &'a str,
}

/// Why a token was refused. The message is safe to log; it never contains the token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JwtError {
    message: String,
}

impl JwtError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for JwtError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for JwtError {}

/// The current Unix time in seconds, for [`verify_hs256`]'s `now` argument.
pub fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Verify a compact JWS (`header.payload.signature`) against an HS256 policy.
///
/// `now` is Unix seconds and is a parameter rather than a hidden clock read, so the expiry
/// and not-before rules are testable without sleeping.
pub fn verify_hs256(
    token: &str,
    policy: &JwtPolicy<'_>,
    now: u64,
) -> Result<VerifiedJwt, JwtError> {
    if token.len() > MAX_TOKEN_BYTES {
        return Err(JwtError::new(format!(
            "token is longer than {MAX_TOKEN_BYTES} bytes"
        )));
    }
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(JwtError::new(
            "token is not a compact JWS (expected three dot-separated parts)",
        ));
    };
    if header.is_empty() || payload.is_empty() || signature.is_empty() {
        return Err(JwtError::new("token has an empty part"));
    }

    // 1. The header must be JSON with `alg` exactly HS256. Checking this *before* the
    //    signature is what makes `alg: none` unreachable: there is no accepted path without
    //    a real HMAC check below.
    let header_bytes = base64url_decode(header).map_err(|_| JwtError::new("malformed header"))?;
    let header_json: serde_json::Value =
        serde_json::from_slice(&header_bytes).map_err(|_| JwtError::new("header is not JSON"))?;
    let algorithm = header_json
        .get("alg")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| JwtError::new("header has no `alg` string"))?;
    if algorithm != ALGORITHM {
        return Err(JwtError::new(format!(
            "unsupported `alg` {algorithm:?}: this build verifies {ALGORITHM} only"
        )));
    }
    if let Some(typ) = header_json.get("typ").and_then(serde_json::Value::as_str) {
        if !typ.eq_ignore_ascii_case("JWT") {
            return Err(JwtError::new(format!("unexpected `typ` {typ:?}")));
        }
    }

    // 2. The signature covers `header.payload` exactly as it arrived (the raw base64url
    //    text), never a re-serialization: a re-encode would accept token variants the issuer
    //    did not sign.
    let signing_input = token
        .rsplit_once('.')
        .map(|(signed, _)| signed)
        .ok_or_else(|| JwtError::new("malformed token"))?;
    let signature =
        base64url_decode(signature).map_err(|_| JwtError::new("malformed signature"))?;
    if signature.len() != 32 {
        return Err(JwtError::new("signature is not a SHA-256 HMAC (32 bytes)"));
    }
    let expected = hmac_sha256(policy.secret, signing_input.as_bytes());
    if !crate::auth::constant_time_eq(&signature, &expected) {
        return Err(JwtError::new("signature does not verify"));
    }

    // 3. Only now is the payload trusted enough to read.
    let payload_bytes =
        base64url_decode(payload).map_err(|_| JwtError::new("malformed payload"))?;
    let claims: serde_json::Value =
        serde_json::from_slice(&payload_bytes).map_err(|_| JwtError::new("payload is not JSON"))?;
    if !claims.is_object() {
        return Err(JwtError::new("payload is not a JSON object"));
    }

    // 4. Time. `exp` is required: "valid forever" is not a property this console accepts.
    let expires_at = numeric_date(&claims, "exp")?
        .ok_or_else(|| JwtError::new("token has no `exp` claim (an expiry is required)"))?;
    if now >= expires_at {
        return Err(JwtError::new(format!(
            "token expired at {expires_at} (now {now})"
        )));
    }
    if let Some(not_before) = numeric_date(&claims, "nbf")? {
        if now < not_before {
            return Err(JwtError::new(format!(
                "token is not valid before {not_before} (now {now})"
            )));
        }
    }

    // 5. Optional issuer and audience constraints, checked only when configured.
    if let Some(expected) = policy.issuer {
        match claims.get("iss").and_then(serde_json::Value::as_str) {
            Some(issuer) if issuer == expected => {}
            Some(other) => {
                return Err(JwtError::new(format!(
                    "issuer {other:?} is not the configured {expected:?}"
                )))
            }
            None => {
                return Err(JwtError::new(
                    "token has no `iss` claim but an issuer is configured",
                ))
            }
        }
    }
    if let Some(expected) = policy.audience {
        if !audience_contains(&claims, expected) {
            return Err(JwtError::new(format!(
                "audience does not contain the configured {expected:?}"
            )));
        }
    }

    // 6. The subject is the identity. Everything downstream bounds and validates it again
    //    (it becomes a file content and an environment value, not just a JSON string).
    let subject = claims
        .get("sub")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|subject| !subject.is_empty())
        .ok_or_else(|| JwtError::new("token has no non-empty `sub` claim"))?;
    if subject.len() > MAX_SUBJECT_BYTES {
        return Err(JwtError::new(format!(
            "`sub` is longer than {MAX_SUBJECT_BYTES} bytes"
        )));
    }

    let admin = roles(&claims)?
        .iter()
        .any(|role| *role == policy.admin_role);
    Ok(VerifiedJwt {
        subject: subject.to_string(),
        admin,
        expires_at,
    })
}

/// A NumericDate claim, or `None` when absent. A present but non-integer claim is an error:
/// silently ignoring a malformed `exp` would accept a token the issuer meant to bound.
fn numeric_date(claims: &serde_json::Value, name: &str) -> Result<Option<u64>, JwtError> {
    match claims.get(name) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| JwtError::new(format!("`{name}` is not a non-negative integer"))),
    }
}

/// The `roles` claim as strings. Absent means no roles; a present non-array is an error.
fn roles(claims: &serde_json::Value) -> Result<Vec<&str>, JwtError> {
    match claims.get("roles") {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::Array(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| JwtError::new("`roles` must be an array of strings"))
            })
            .collect(),
        Some(_) => Err(JwtError::new("`roles` must be an array of strings")),
    }
}

/// `aud` may be a single string or an array of strings (RFC 7519 §4.1.3).
fn audience_contains(claims: &serde_json::Value, expected: &str) -> bool {
    match claims.get("aud") {
        Some(serde_json::Value::String(audience)) => audience == expected,
        Some(serde_json::Value::Array(values)) => {
            values.iter().any(|value| value.as_str() == Some(expected))
        }
        _ => false,
    }
}

// --- base64url ----------------------------------------------------------------------------
//
// RFC 4648 §5, unpadded, which is what a JWS uses. Decoding is strict: a token is not the
// place to be forgiving about characters, padding or length.

/// Encode bytes as unpadded base64url. Used by the verifier's tests (and by nobody at runtime:
/// the console never mints a token), which is why it is public.
pub fn base64url_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let value = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(ALPHABET[((value >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((value >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((value >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(value & 0x3f) as usize] as char);
        }
    }
    out
}

/// Decode unpadded base64url. Trailing `=` padding is tolerated (some issuers emit it);
/// anything else outside the alphabet is refused.
pub fn base64url_decode(input: &str) -> Result<Vec<u8>, JwtError> {
    let trimmed = input.trim_end_matches('=');
    if trimmed.len() != input.len() && input[trimmed.len()..].len() > 2 {
        return Err(JwtError::new("malformed base64url padding"));
    }
    if trimmed.len() % 4 == 1 {
        return Err(JwtError::new("malformed base64url length"));
    }
    let mut out = Vec::with_capacity(trimmed.len() * 3 / 4);
    let mut accumulator: u32 = 0;
    let mut bits = 0u32;
    for byte in trimmed.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return Err(JwtError::new("invalid base64url character")),
        };
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((accumulator >> bits) as u8);
        }
    }
    // Leftover bits must be zero padding, as RFC 4648 requires of a canonical encoding.
    if bits > 0 && (accumulator & ((1 << bits) - 1)) != 0 {
        return Err(JwtError::new("non-canonical base64url padding bits"));
    }
    Ok(out)
}

// --- HMAC-SHA256 ---------------------------------------------------------------------------

/// HMAC-SHA256 (RFC 2104) on top of `sha2`. Three lines of construction, so no `hmac` crate.
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }

    let mut inner = Sha256::new();
    inner.update(block.map(|byte| byte ^ 0x36));
    inner.update(message);
    let inner = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(block.map(|byte| byte ^ 0x5c));
    outer.update(inner);
    outer.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"a-test-secret-that-is-long-enough-0123456789";

    fn policy() -> JwtPolicy<'static> {
        JwtPolicy {
            secret: SECRET,
            issuer: None,
            audience: None,
            admin_role: "admin",
        }
    }

    /// Mint a token the way the test suite's "issuer" does. The console itself never signs.
    fn sign(payload: &str) -> String {
        let header = base64url_encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let body = base64url_encode(payload.as_bytes());
        let signed = format!("{header}.{body}");
        let signature = base64url_encode(&hmac_sha256(SECRET, signed.as_bytes()));
        format!("{signed}.{signature}")
    }

    #[test]
    fn hmac_sha256_matches_rfc_4231_vectors() {
        // RFC 4231 test case 1 and 2.
        let key = [0x0b; 20];
        assert_eq!(
            hex(&hmac_sha256(&key, b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // A key longer than the block is hashed first; RFC 4231 test case 6.
        let long = [0xaa; 131];
        assert_eq!(
            hex(&hmac_sha256(
                &long,
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn base64url_round_trips_and_matches_rfc_4648_vectors() {
        for text in ["", "f", "fo", "foo", "foob", "fooba", "foobar"] {
            assert_eq!(
                base64url_decode(&base64url_encode(text.as_bytes())).unwrap(),
                text.as_bytes()
            );
        }
        // The RFC 4648 vectors, in the URL-safe alphabet.
        assert_eq!(base64url_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64url_decode("Zm9vYmFy").unwrap(), b"foobar");
        assert_eq!(base64url_decode("Zm9vYmFy==").unwrap(), b"foobar");
        assert!(base64url_decode("Zm9v+YmFy").is_err(), "+ is not base64url");
        assert!(
            base64url_decode("Z").is_err(),
            "length %4 == 1 is impossible"
        );
        assert!(
            base64url_decode("Zh").is_err(),
            "non-zero padding bits are not canonical"
        );
    }

    #[test]
    fn a_valid_token_yields_its_subject_and_expiry() {
        let token = sign(r#"{"sub":"alice","exp":2000000000,"nbf":1000}"#);
        let now = 1_700_000_000;
        let verified = verify_hs256(&token, &policy(), now).unwrap();
        assert_eq!(verified.subject, "alice");
        assert!(!verified.admin);
        assert_eq!(verified.expires_at, 2_000_000_000);
    }

    #[test]
    fn expiry_and_not_before_are_enforced() {
        let expired = sign(r#"{"sub":"alice","exp":100}"#);
        let error = verify_hs256(&expired, &policy(), 100).unwrap_err();
        assert!(error.message().contains("expired"), "{error}");

        let future = sign(r#"{"sub":"alice","exp":9000,"nbf":5000}"#);
        let error = verify_hs256(&future, &policy(), 4000).unwrap_err();
        assert!(error.message().contains("not valid before"), "{error}");

        // No exp at all: refused, because "never expires" is worse than an expiry.
        let no_exp = sign(r#"{"sub":"alice"}"#);
        let error = verify_hs256(&no_exp, &policy(), 1).unwrap_err();
        assert!(error.message().contains("exp"), "{error}");

        // A non-integer exp is refused instead of being ignored.
        let float_exp = sign(r#"{"sub":"alice","exp":1.5}"#);
        assert!(verify_hs256(&float_exp, &policy(), 1).is_err());
    }

    #[test]
    fn a_wrong_signature_algorithm_or_encoding_is_refused() {
        let token = sign(r#"{"sub":"alice","exp":2000000000}"#);
        let mut wrong = token.clone();
        // Flip the last character of the signature.
        let last = wrong.pop().unwrap();
        wrong.push(if last == 'A' { 'B' } else { 'A' });
        let error = verify_hs256(&wrong, &policy(), 1_700_000_000).unwrap_err();
        assert!(error.message().contains("signature"), "{error}");

        // A token signed with another key is refused.
        let other = JwtPolicy {
            secret: b"another-secret-that-is-long-enough-000",
            ..policy()
        };
        assert!(verify_hs256(&token, &other, 1_700_000_000).is_err());

        // `alg: none` has no accepted branch.
        // `alg: none` has no accepted branch (the signature part is present and ignored, so
        // the refusal is about the algorithm, not a malformed token).
        let header = base64url_encode(br#"{"alg":"none"}"#);
        let payload = base64url_encode(br#"{"sub":"alice","exp":2000000000}"#);
        let none = format!("{header}.{payload}.c2ln");
        let error = verify_hs256(&none, &policy(), 1).unwrap_err();
        assert!(error.message().contains("alg"), "{error}");

        // A genuinely empty part is still refused before the algorithm is examined.
        assert!(verify_hs256(&format!("{header}.{payload}."), &policy(), 1).is_err());

        // A token with two parts or four is not a compact JWS.
        assert!(verify_hs256("a.b", &policy(), 1).is_err());
        assert!(verify_hs256("a.b.c.d", &policy(), 1).is_err());
    }

    #[test]
    fn issuer_audience_and_admin_role_are_checked_when_configured() {
        let token = sign(
            r#"{"sub":"alice","exp":2000000000,"iss":"https://sso.example","aud":["console","other"],"roles":["reader","admin"]}"#,
        );
        let strict = JwtPolicy {
            issuer: Some("https://sso.example"),
            audience: Some("console"),
            ..policy()
        };
        let verified = verify_hs256(&token, &strict, 1_700_000_000).unwrap();
        assert!(verified.admin, "roles containing admin grants the role");

        let wrong_issuer = JwtPolicy {
            issuer: Some("https://elsewhere.example"),
            ..strict
        };
        assert!(verify_hs256(&token, &wrong_issuer, 1_700_000_000).is_err());

        let wrong_audience = JwtPolicy {
            audience: Some("not-in-the-token"),
            ..strict
        };
        assert!(verify_hs256(&token, &wrong_audience, 1_700_000_000).is_err());

        // A configured constraint with the claim missing is a refusal, not a pass.
        let no_claims = sign(r#"{"sub":"alice","exp":2000000000}"#);
        assert!(verify_hs256(&no_claims, &strict, 1_700_000_000).is_err());

        // A string `aud` is allowed by the RFC and accepted here.
        let string_aud = sign(r#"{"sub":"alice","exp":2000000000,"aud":"console"}"#);
        let only_audience = JwtPolicy {
            audience: Some("console"),
            ..policy()
        };
        assert!(verify_hs256(&string_aud, &only_audience, 1_700_000_000).is_ok());
    }

    #[test]
    fn the_subject_is_required_and_the_roles_claim_must_be_an_array() {
        let no_subject = sign(r#"{"exp":2000000000}"#);
        assert!(verify_hs256(&no_subject, &policy(), 1).is_err());

        let blank_subject = sign(r#"{"sub":"   ","exp":2000000000}"#);
        assert!(verify_hs256(&blank_subject, &policy(), 1).is_err());

        let bad_roles = sign(r#"{"sub":"alice","exp":2000000000,"roles":"admin"}"#);
        let error = verify_hs256(&bad_roles, &policy(), 1).unwrap_err();
        assert!(error.message().contains("roles"), "{error}");
    }

    #[test]
    fn a_custom_admin_role_is_respected() {
        let token = sign(r#"{"sub":"alice","exp":2000000000,"roles":["operator"]}"#);
        let custom = JwtPolicy {
            admin_role: "operator",
            ..policy()
        };
        assert!(verify_hs256(&token, &custom, 1).unwrap().admin);
        assert!(!verify_hs256(&token, &policy(), 1).unwrap().admin);
    }
}
