//! Service tokens scoped per calling role, plus optional mutual TLS for internal gRPC.
//!
//! Tokens: `MUNINN_RPC_API_TOKEN` and `MUNINN_RPC_SEARCH_TOKEN` must be set together and differ.
//! `MUNINN_RPC_TOKEN` is a legacy shared token honoured only when neither role token is set.
//! The Vault never calls out, so it has no outbound token.
//!
//! TLS: `MUNINN_RPC_TLS_CA`, `MUNINN_RPC_TLS_CERT` and `MUNINN_RPC_TLS_KEY` are PEM file paths.
//! `MUNINN_RPC_TLS_BIND` enables a dedicated mTLS gRPC listener and requires all three files.
//! `MUNINN_RPC_TLS_DOMAIN` optionally overrides the server name clients verify.
//! Empty variables count as unset.
use anyhow::{Context, Result, bail, ensure};
use std::net::SocketAddr;
use tonic::transport::{Certificate, ClientTlsConfig, Endpoint, Identity, ServerTlsConfig};

pub const TOKEN_HEADER: &str = "x-muninn-token";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Api,
    #[cfg(test)]
    Vault,
    Search,
}

#[derive(Debug, PartialEq, Eq)]
enum Tokens {
    Scoped { api: String, search: String },
    Legacy(String),
}

impl Tokens {
    fn load(env: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let api = env("MUNINN_RPC_API_TOKEN");
        let search = env("MUNINN_RPC_SEARCH_TOKEN");
        match (api, search) {
            (Some(api), Some(search)) => {
                check("MUNINN_RPC_API_TOKEN", &api)?;
                check("MUNINN_RPC_SEARCH_TOKEN", &search)?;
                ensure!(api != search, "API and Search RPC tokens must differ");
                Ok(Self::Scoped { api, search })
            }
            (None, None) => {
                let legacy = env("MUNINN_RPC_TOKEN").context(
                    "set MUNINN_RPC_API_TOKEN and MUNINN_RPC_SEARCH_TOKEN (or legacy MUNINN_RPC_TOKEN)",
                )?;
                check("MUNINN_RPC_TOKEN", &legacy)?;
                Ok(Self::Legacy(legacy))
            }
            _ => bail!("MUNINN_RPC_API_TOKEN and MUNINN_RPC_SEARCH_TOKEN must be set together"),
        }
    }

    fn of(&self, role: Role) -> Result<&str> {
        match (self, role) {
            #[cfg(test)]
            (_, Role::Vault) => bail!("the Vault role has no outbound RPC token"),
            (Self::Legacy(token), _) => Ok(token),
            (Self::Scoped { api, .. }, Role::Api) => Ok(api),
            (Self::Scoped { search, .. }, Role::Search) => Ok(search),
        }
    }

    fn admits(&self, presented: &[u8], allowed: &[Role]) -> bool {
        allowed
            .iter()
            .filter_map(|role| self.of(*role).ok())
            .fold(false, |hit, token| hit | same(presented, token.as_bytes()))
    }
}

fn check(name: &str, value: &str) -> Result<()> {
    ensure!(
        value.bytes().all(|b| b.is_ascii_graphic()),
        "{name} must be printable ASCII without spaces"
    );
    Ok(())
}

/// Compares without short-circuiting on the first differing byte; only length leaks.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Outbound token this process presents when acting as `role`.
pub fn token(role: Role) -> Result<String> {
    if role == Role::Api
        && env("MUNINN_RPC_SEARCH_TOKEN").is_none()
        && let Some(api) = env("MUNINN_RPC_API_TOKEN")
    {
        check("MUNINN_RPC_API_TOKEN", &api)?;
        return Ok(api);
    }
    Tokens::load(env)?.of(role).map(str::to_owned)
}

/// True when the request carries the token of one of `allowed`; any config error denies.
pub fn authorize<T>(req: &tonic::Request<T>, allowed: &[Role]) -> bool {
    authorize_with(req, allowed, env)
}

fn authorize_with<T>(
    req: &tonic::Request<T>,
    allowed: &[Role],
    env: impl Fn(&str) -> Option<String>,
) -> bool {
    let Some(presented) = req.metadata().get(TOKEN_HEADER) else {
        return false;
    };
    Tokens::load(env).is_ok_and(|tokens| tokens.admits(presented.as_bytes(), allowed))
}

struct Material {
    ca: Certificate,
    identity: Identity,
}

impl Material {
    /// None when no TLS file is configured; an error when only some are.
    fn load(env: &impl Fn(&str) -> Option<String>) -> Result<Option<Self>> {
        let names = [
            "MUNINN_RPC_TLS_CA",
            "MUNINN_RPC_TLS_CERT",
            "MUNINN_RPC_TLS_KEY",
        ];
        let [ca, cert, key] = names.map(|name| env(name).map(|path| (name, path)));
        match (ca, cert, key) {
            (None, None, None) => Ok(None),
            (Some(ca), Some(cert), Some(key)) => {
                let read = |(name, path): (&str, String)| {
                    std::fs::read(&path).with_context(|| format!("read {name} at {path}"))
                };
                Ok(Some(Self {
                    ca: Certificate::from_pem(read(ca)?),
                    identity: Identity::from_pem(read(cert)?, read(key)?),
                }))
            }
            _ => bail!("MUNINN_RPC_TLS_CA, MUNINN_RPC_TLS_CERT and MUNINN_RPC_TLS_KEY go together"),
        }
    }
}

/// Client endpoint; `https` URLs use mTLS and TLS material forbids plaintext `http` URLs.
pub fn endpoint(url: String) -> Result<Endpoint> {
    endpoint_with(url, env)
}

fn endpoint_with(url: String, env: impl Fn(&str) -> Option<String>) -> Result<Endpoint> {
    let endpoint = Endpoint::from_shared(url).context("invalid RPC URL")?;
    let secure = match endpoint.uri().scheme_str() {
        Some("https") => true,
        Some("http") => false,
        _ => bail!("RPC URL must use http or https"),
    };
    match (Material::load(&env)?, secure) {
        (None, false) => Ok(endpoint),
        (None, true) => bail!("https RPC URL requires MUNINN_RPC_TLS_CA, _CERT and _KEY"),
        (Some(_), false) => bail!("TLS is configured, so RPC URLs must use https"),
        (Some(material), true) => {
            let mut tls = ClientTlsConfig::new()
                .ca_certificate(material.ca)
                .identity(material.identity);
            if let Some(domain) = env("MUNINN_RPC_TLS_DOMAIN") {
                tls = tls.domain_name(domain);
            }
            Ok(endpoint.tls_config(tls)?)
        }
    }
}

/// Dedicated mTLS listener requiring client certificates signed by `MUNINN_RPC_TLS_CA`.
pub fn server_tls() -> Result<Option<(SocketAddr, ServerTlsConfig)>> {
    server_tls_with(env)
}

fn server_tls_with(
    env: impl Fn(&str) -> Option<String>,
) -> Result<Option<(SocketAddr, ServerTlsConfig)>> {
    let Some(bind) = env("MUNINN_RPC_TLS_BIND") else {
        return Ok(None);
    };
    let bind: SocketAddr = bind.parse().context("invalid MUNINN_RPC_TLS_BIND")?;
    let material = Material::load(&env)?
        .context("MUNINN_RPC_TLS_BIND requires MUNINN_RPC_TLS_CA, _CERT and _KEY")?;
    let tls = ServerTlsConfig::new()
        .identity(material.identity)
        .client_ca_root(material.ca);
    Ok(Some((bind, tls)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| map.get(name).filter(|v| !v.is_empty()).cloned()
    }

    fn request(token: Option<&str>) -> tonic::Request<u32> {
        let mut req = tonic::Request::new(7);
        if let Some(token) = token {
            req.metadata_mut()
                .insert(TOKEN_HEADER, token.parse().unwrap());
        }
        req
    }

    const SCOPED: &[(&str, &str)] = &[
        ("MUNINN_RPC_API_TOKEN", "api-secret"),
        ("MUNINN_RPC_SEARCH_TOKEN", "search-secret"),
    ];

    #[test]
    fn scoped_tokens_only_admit_their_roles() {
        let env = vars(SCOPED);
        assert!(authorize_with(
            &request(Some("api-secret")),
            &[Role::Api],
            &env
        ));
        assert!(authorize_with(
            &request(Some("search-secret")),
            &[Role::Search],
            &env
        ));
        assert!(authorize_with(
            &request(Some("search-secret")),
            &[Role::Api, Role::Search],
            &env
        ));
        assert!(!authorize_with(
            &request(Some("api-secret")),
            &[Role::Search],
            &env
        ));
        assert!(!authorize_with(
            &request(Some("search-secret")),
            &[Role::Api],
            &env
        ));
        assert!(!authorize_with(
            &request(Some("api-secret")),
            &[Role::Vault],
            &env
        ));
        assert!(!authorize_with(&request(Some("api-secret")), &[], &env));
    }

    #[test]
    fn missing_or_wrong_tokens_are_rejected() {
        let env = vars(SCOPED);
        let all = [Role::Api, Role::Vault, Role::Search];
        assert!(!authorize_with(&request(None), &all, &env));
        assert!(!authorize_with(&request(Some("api-secreT")), &all, &env));
        assert!(!authorize_with(&request(Some("api-secret-")), &all, &env));
        assert!(!authorize_with(&request(Some("")), &all, &env));
    }

    #[test]
    fn partial_scoped_config_fails_closed() {
        for pairs in [
            &[("MUNINN_RPC_API_TOKEN", "a")][..],
            &[
                ("MUNINN_RPC_SEARCH_TOKEN", "s"),
                ("MUNINN_RPC_TOKEN", "legacy"),
            ],
            &[
                ("MUNINN_RPC_API_TOKEN", "a"),
                ("MUNINN_RPC_SEARCH_TOKEN", ""),
            ],
        ] {
            let env = vars(pairs);
            assert!(Tokens::load(&env).is_err(), "{pairs:?}");
            for token in ["a", "s", "legacy"] {
                assert!(!authorize_with(
                    &request(Some(token)),
                    &[Role::Api, Role::Search],
                    &env
                ));
            }
        }
    }

    #[test]
    fn invalid_scoped_config_fails_closed() {
        let same = vars(&[
            ("MUNINN_RPC_API_TOKEN", "x"),
            ("MUNINN_RPC_SEARCH_TOKEN", "x"),
        ]);
        assert!(Tokens::load(&same).is_err());
        assert!(!authorize_with(&request(Some("x")), &[Role::Api], &same));
        let spaced = vars(&[
            ("MUNINN_RPC_API_TOKEN", "a b"),
            ("MUNINN_RPC_SEARCH_TOKEN", "s"),
        ]);
        assert!(Tokens::load(&spaced).is_err());
        assert!(Tokens::load(vars(&[])).is_err());
    }

    #[test]
    fn legacy_token_only_without_role_tokens() {
        let legacy = vars(&[("MUNINN_RPC_TOKEN", "shared")]);
        assert_eq!(
            Tokens::load(&legacy).unwrap(),
            Tokens::Legacy("shared".into())
        );
        assert!(authorize_with(
            &request(Some("shared")),
            &[Role::Api],
            &legacy
        ));
        assert!(authorize_with(
            &request(Some("shared")),
            &[Role::Search],
            &legacy
        ));
        assert!(!authorize_with(
            &request(Some("shared")),
            &[Role::Vault],
            &legacy
        ));

        let mut pairs = SCOPED.to_vec();
        pairs.push(("MUNINN_RPC_TOKEN", "shared"));
        let both = vars(&pairs);
        assert!(!authorize_with(
            &request(Some("shared")),
            &[Role::Api, Role::Search],
            &both
        ));
        assert!(authorize_with(
            &request(Some("api-secret")),
            &[Role::Api],
            &both
        ));
    }

    #[test]
    fn outbound_tokens_per_role() {
        let tokens = Tokens::load(vars(SCOPED)).unwrap();
        assert_eq!(tokens.of(Role::Api).unwrap(), "api-secret");
        assert_eq!(tokens.of(Role::Search).unwrap(), "search-secret");
        assert!(tokens.of(Role::Vault).is_err());
        let legacy = Tokens::load(vars(&[("MUNINN_RPC_TOKEN", "shared")])).unwrap();
        assert_eq!(legacy.of(Role::Api).unwrap(), "shared");
        assert!(legacy.of(Role::Vault).is_err());
    }

    #[test]
    fn constant_time_compare_matches_equality() {
        for (a, b) in [
            ("", ""),
            ("a", "a"),
            ("a", "b"),
            ("ab", "a"),
            ("abc", "abd"),
        ] {
            assert_eq!(same(a.as_bytes(), b.as_bytes()), a == b);
        }
    }

    fn pem_files() -> (tempfile::TempDir, Vec<(&'static str, String)>) {
        let dir = tempfile::tempdir().unwrap();
        let mut pairs = Vec::new();
        for name in [
            "MUNINN_RPC_TLS_CA",
            "MUNINN_RPC_TLS_CERT",
            "MUNINN_RPC_TLS_KEY",
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, "-----BEGIN PLACEHOLDER-----\n").unwrap();
            pairs.push((name, path.to_string_lossy().into_owned()));
        }
        (dir, pairs)
    }

    fn borrowed<'a>(pairs: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
        pairs.iter().map(|(k, v)| (*k, v.as_str())).collect()
    }

    #[test]
    fn server_tls_is_optional_and_complete() {
        assert!(server_tls_with(vars(&[])).unwrap().is_none());
        let (_dir, files) = pem_files();
        assert!(server_tls_with(vars(&borrowed(&files))).unwrap().is_none());

        let mut pairs = borrowed(&files);
        pairs.push(("MUNINN_RPC_TLS_BIND", "127.0.0.1:9443"));
        let (bind, _) = server_tls_with(vars(&pairs)).unwrap().unwrap();
        assert_eq!(bind, "127.0.0.1:9443".parse().unwrap());

        assert!(server_tls_with(vars(&[("MUNINN_RPC_TLS_BIND", "127.0.0.1:9443")])).is_err());
        let mut partial = borrowed(&files[..2]);
        partial.push(("MUNINN_RPC_TLS_BIND", "127.0.0.1:9443"));
        assert!(server_tls_with(vars(&partial)).is_err());
        let mut bad = borrowed(&files);
        bad.push(("MUNINN_RPC_TLS_BIND", "not-an-addr"));
        assert!(server_tls_with(vars(&bad)).is_err());
        let missing = vars(&[
            ("MUNINN_RPC_TLS_BIND", "127.0.0.1:9443"),
            ("MUNINN_RPC_TLS_CA", "/nonexistent/ca.pem"),
            ("MUNINN_RPC_TLS_CERT", "/nonexistent/cert.pem"),
            ("MUNINN_RPC_TLS_KEY", "/nonexistent/key.pem"),
        ]);
        assert!(server_tls_with(missing).is_err());
    }

    #[test]
    fn endpoint_scheme_must_match_tls_config() {
        assert!(endpoint_with("http://vault:8080".into(), vars(&[])).is_ok());
        assert!(endpoint_with("https://vault:8443".into(), vars(&[])).is_err());
        assert!(endpoint_with("ftp://vault".into(), vars(&[])).is_err());

        let (_dir, files) = pem_files();
        let tls = borrowed(&files);
        assert!(endpoint_with("http://vault:8080".into(), vars(&tls)).is_err());
        // Placeholder PEMs may fail rustls parsing; only our scheme and config checks must pass.
        if let Err(error) = endpoint_with("https://vault:8443".into(), vars(&tls)) {
            let message = format!("{error:#}");
            assert!(
                !message.contains("MUNINN_RPC") && !message.contains("https"),
                "{message}"
            );
        }
        assert!(endpoint_with("https://vault:8443".into(), vars(&tls[..1])).is_err());
    }
}
