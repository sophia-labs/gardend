//! `loopback_self_host` in the app: the engine's, plus `test_support` (a real RSA key pair and Cloudflare-Access-shaped tokens),
//! which only the app's tests use and which needs the dev-dependency `rsa`.

pub use garden_engine::loopback_self_host::*;

#[cfg(test)]
pub mod test_support {
    //! A real RSA key pair (generated per test run), its JWKS document, and
    //! RS256 tokens signed with it in Cloudflare Access's claim shape.
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    use jsonwebtoken::{EncodingKey, Header};
    use rsa::{pkcs1::EncodeRsaPrivateKey, traits::PublicKeyParts, RsaPrivateKey};

    pub const TEAM: &str = "selfhost-test.cloudflareaccess.com";
    pub const AUD: &str = "4714c1358e65fe4b408ad6d432a5f878f08194bdb4752441fd56faefa9b2b6f2";

    pub struct TestKey {
        pub kid: String,
        encoding: EncodingKey,
        n: String,
        e: String,
    }

    impl TestKey {
        pub fn generate(kid: &str) -> Self {
            let private =
                RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).expect("generate RSA key");
            let der = private.to_pkcs1_der().expect("encode RSA key");
            Self {
                kid: kid.to_string(),
                encoding: EncodingKey::from_rsa_der(der.as_bytes()),
                n: URL_SAFE_NO_PAD.encode(private.n().to_bytes_be()),
                e: URL_SAFE_NO_PAD.encode(private.e().to_bytes_be()),
            }
        }

        pub fn jwk(&self) -> serde_json::Value {
            serde_json::json!({
                "kid": self.kid, "kty": "RSA", "alg": "RS256", "use": "sig",
                "n": self.n, "e": self.e,
            })
        }

        pub fn sign(&self, claims: &serde_json::Value) -> String {
            let mut header = Header::new(jsonwebtoken::Algorithm::RS256);
            header.kid = Some(self.kid.clone());
            jsonwebtoken::encode(&header, claims, &self.encoding).expect("sign token")
        }
    }

    /// A JWKS document in the shape Cloudflare serves (with its extra fields).
    pub fn jwks(keys: &[&TestKey]) -> String {
        serde_json::json!({
            "keys": keys.iter().map(|key| key.jwk()).collect::<Vec<_>>(),
            "public_cert": { "kid": "ignored", "cert": "-----BEGIN CERTIFICATE-----" },
            "public_certs": [],
        })
        .to_string()
    }

    pub fn now() -> u64 {
        jsonwebtoken::get_current_timestamp()
    }

    /// Claims of a person Access admitted.
    pub fn person_claims(email: &str) -> serde_json::Value {
        let now = now();
        serde_json::json!({
            "aud": [AUD], "email": email, "exp": now + 600, "iat": now, "nbf": now - 5,
            "iss": format!("https://{TEAM}"), "type": "app", "identity_nonce": "nonce",
            "sub": "7335d417-61da-459d-899c-0a01c76a2f94", "country": "UY",
        })
    }

    /// Claims of a Cloudflare service token.
    pub fn service_claims(client_id: &str) -> serde_json::Value {
        let now = now();
        serde_json::json!({
            "aud": [AUD], "common_name": client_id, "exp": now + 600, "iat": now,
            "nbf": now - 5, "iss": format!("https://{TEAM}"), "type": "app", "sub": "",
        })
    }
}
