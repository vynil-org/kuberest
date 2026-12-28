//! Vault helpers exposed to Rhai: Kubernetes auth with a ServiceAccount of the RestEndPoint
//! namespace, then KV v2 reads.
//!
//! The RestEndPoint author chooses the Vault URL, hence the rules of this module: the
//! ServiceAccount is always one of the RestEndPoint namespace and has to opt in, its token is
//! requested for an audience set by the operator and never handed to the scripts, and no
//! error carries a token or a response body.

use crate::{Error, RhaiRes, rhai_err};
use k8s_openapi::api::{
    authentication::v1::{TokenRequest, TokenRequestSpec},
    core::v1::ServiceAccount,
};
use kube::{
    Client,
    api::{Api, PostParams},
};
use reqwest::{Method, Url, redirect};
use rhai::{Dynamic, Engine, Map};
use serde_json::{Value, json};
use std::time::Duration;

/// Annotation a ServiceAccount carries (value `"true"`) to let kuberest request its tokens
pub const ALLOW_TOKEN_ANNOTATION: &str = "kuberest.solidite.fr/allow-token";

const DEFAULT_AUDIENCE: &str = "vault";
const DEFAULT_AUTH_MOUNT: &str = "kubernetes";
/// The shortest lifetime the API server accepts: the token is only used to log in
const TOKEN_SECONDS: i64 = 600;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// A logged in Vault client. No `Debug` nor `Serialize`: it holds the Vault token.
#[derive(Clone)]
pub(crate) struct VaultClient {
    http: reqwest::Client,
    base: Url,
    token: String,
}

struct Options {
    url: String,
    service_account: String,
    role: String,
    mount: String,
    ca: Option<String>,
}

fn error(msg: impl Into<String>) -> Error {
    Error::VaultError(msg.into())
}

impl Options {
    fn parse(map: Map) -> Result<Options, Error> {
        let (mut url, mut service_account, mut role, mut mount, mut ca) = (None, None, None, None, None);
        for (key, value) in map {
            let slot = match key.as_str() {
                "url" => &mut url,
                "serviceAccount" => &mut service_account,
                "role" => &mut role,
                "mount" => &mut mount,
                "ca" => &mut ca,
                other => return Err(error(format!("new_vault: unknown option '{other}'"))),
            };
            *slot = Some(
                value
                    .into_string()
                    .map_err(|_| error(format!("new_vault: option '{key}' must be a string")))?,
            );
        }
        let required = |value: Option<String>, key: &str| {
            value
                .filter(|v| !v.is_empty())
                .ok_or_else(|| error(format!("new_vault: option '{key}' is required")))
        };
        Ok(Options {
            url: required(url, "url")?,
            service_account: required(service_account, "serviceAccount")?,
            role: required(role, "role")?,
            mount: mount.unwrap_or_else(|| DEFAULT_AUTH_MOUNT.to_string()),
            ca,
        })
    }
}

/// The name ends up in the path of a Kubernetes API call: nothing but a DNS subdomain
fn check_service_account_name(name: &str) -> Result<(), Error> {
    let alphanumeric = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    let valid = name.len() <= 253
        && name.split('.').all(|label| {
            label.starts_with(alphanumeric)
                && label.ends_with(alphanumeric)
                && label.chars().all(|c| alphanumeric(c) || c == '-')
        });
    if valid {
        Ok(())
    } else {
        Err(error(format!("invalid ServiceAccount name '{name}'")))
    }
}

/// A token the API server accepts could be replayed against the cluster by whoever receives it
fn check_audience(audience: &str) -> Result<(), Error> {
    if audience.is_empty()
        || ["api", "kubernetes", "k3s"].contains(&audience)
        || audience.contains("kubernetes.default")
    {
        Err(error(format!(
            "audience '{audience}' is refused: it may be accepted by the Kubernetes API server"
        )))
    } else {
        Ok(())
    }
}

/// Split a Vault path, refusing whatever could lead out of the requested location
fn segments(path: &str) -> Result<Vec<&str>, Error> {
    let segments: Vec<&str> = path.split('/').collect();
    let forbidden = |c: char| c.is_control() || "?#%\\".contains(c);
    if segments
        .iter()
        .any(|s| s.is_empty() || *s == "." || *s == ".." || s.contains(forbidden))
    {
        Err(error(format!("invalid Vault path '{path}'")))
    } else {
        Ok(segments)
    }
}

fn base_url(url: &str) -> Result<Url, Error> {
    // The value is not echoed: it may hold credentials
    let invalid = || error("new_vault: 'url' must be a http(s) URL without credentials, query or fragment");
    let parsed = Url::parse(url).map_err(|_| invalid())?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(invalid());
    }
    Ok(parsed)
}

fn kube_error(action: &str, name: &str, namespace: &str, e: kube::Error) -> Error {
    let reason = match e {
        kube::Error::Api(status) if status.code == 404 => "not found".to_string(),
        kube::Error::Api(status) if status.code == 403 => {
            "forbidden (is 'vault.enabled' set in the chart?)".to_string()
        }
        kube::Error::Api(status) => format!("HTTP {}", status.code),
        _ => "the API server cannot be queried".to_string(),
    };
    error(format!(
        "{action} of ServiceAccount '{namespace}/{name}': {reason}"
    ))
}

async fn service_account_token(
    client: Client,
    namespace: &str,
    name: &str,
    audience: &str,
) -> Result<String, Error> {
    check_service_account_name(name)?;
    check_audience(audience)?;
    let accounts: Api<ServiceAccount> = Api::namespaced(client, namespace);
    let account = accounts
        .get(name)
        .await
        .map_err(|e| kube_error("reading", name, namespace, e))?;
    let allowed = account
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(ALLOW_TOKEN_ANNOTATION))
        .is_some_and(|v| v == "true");
    if !allowed {
        return Err(error(format!(
            "ServiceAccount '{namespace}/{name}' is not annotated with {ALLOW_TOKEN_ANNOTATION}: \"true\""
        )));
    }
    let request = TokenRequest {
        spec: TokenRequestSpec {
            audiences: vec![audience.to_string()],
            expiration_seconds: Some(TOKEN_SECONDS),
            ..Default::default()
        },
        ..Default::default()
    };
    accounts
        .create_token_request(name, &PostParams::default(), &request)
        .await
        .map_err(|e| kube_error("token request", name, namespace, e))?
        .status
        .map(|s| s.token)
        .ok_or_else(|| error(format!("no token issued for ServiceAccount '{namespace}/{name}'")))
}

/// The cause of a network or TLS failure is only told by the sources of a reqwest error
fn causes(e: &dyn std::error::Error) -> String {
    std::iter::successors(Some(e), |e| e.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

/// Send a request to `{base}/v1/{path}`. Errors only tell the operation and the HTTP status.
async fn call(
    http: &reqwest::Client,
    base: &Url,
    method: Method,
    path: &[&str],
    token: Option<&str>,
    body: Option<Value>,
    operation: &str,
) -> Result<Value, Error> {
    let mut url = base.clone();
    url.path_segments_mut()
        .map_err(|()| error(format!("{operation}: invalid URL")))?
        .pop_if_empty()
        .push("v1")
        .extend(path);
    let mut request = http.request(method, url);
    if let Some(token) = token {
        request = request.header("X-Vault-Token", token);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request
        .send()
        .await
        .map_err(|e| error(format!("{operation}: {}", causes(&e.without_url()))))?;
    let status = response.status();
    if !status.is_success() {
        return Err(error(format!("{operation}: HTTP {}", status.as_u16())));
    }
    response
        .json()
        .await
        .map_err(|_| error(format!("{operation}: the response is not JSON")))
}

async fn connect(
    client: Client,
    namespace: &str,
    options: Map,
    audience: &str,
) -> Result<VaultClient, Error> {
    let options = Options::parse(options)?;
    // Everything that can be checked is, before a token gets issued
    let base = base_url(&options.url)?;
    let mount = segments(&options.mount)?;
    let mut builder = reqwest::Client::builder()
        // A redirect would send the tokens to another host
        .redirect(redirect::Policy::none())
        .timeout(HTTP_TIMEOUT);
    if let Some(ca) = &options.ca {
        let invalid = || error("new_vault: 'ca' holds no PEM certificate");
        let certificates = reqwest::Certificate::from_pem_bundle(ca.as_bytes()).map_err(|_| invalid())?;
        if certificates.is_empty() {
            return Err(invalid());
        }
        for certificate in certificates {
            builder = builder.add_root_certificate(certificate);
        }
    }
    let http = builder
        .build()
        .map_err(|_| error("new_vault: the HTTP client cannot be built (check 'ca')"))?;

    let jwt = service_account_token(client, namespace, &options.service_account, audience).await?;

    let path: Vec<&str> = std::iter::once("auth")
        .chain(mount)
        .chain(std::iter::once("login"))
        .collect();
    let operation = format!(
        "Vault login on auth mount '{}' with role '{}'",
        options.mount, options.role
    );
    let body = json!({"role": options.role, "jwt": jwt});
    let response = call(&http, &base, Method::POST, &path, None, Some(body), &operation).await?;
    let token = response["auth"]["client_token"]
        .as_str()
        .ok_or_else(|| error(format!("{operation}: no token in the response")))?
        .to_string();
    Ok(VaultClient { http, base, token })
}

impl VaultClient {
    async fn read_kv(&self, mount: &str, path: &str) -> Result<Value, Error> {
        let url_path: Vec<&str> = segments(mount)?
            .into_iter()
            .chain(std::iter::once("data"))
            .chain(segments(path)?)
            .collect();
        let operation = format!("Vault KV read of '{path}' on mount '{mount}'");
        let mut response = call(
            &self.http,
            &self.base,
            Method::GET,
            &url_path,
            Some(&self.token),
            None,
            &operation,
        )
        .await?;
        let data = response["data"]["data"].take();
        if data.is_object() {
            Ok(data)
        } else {
            Err(error(format!("{operation}: no data in the response")))
        }
    }

    fn rhai_kv_read(&mut self, mount: String, path: String) -> RhaiRes<Dynamic> {
        let data = vynil_core::rt::block_on(self.read_kv(&mount, &path))
            .map_err(|e| rhai_err(error(e.to_string())))?
            .map_err(rhai_err)?;
        rhai::serde::to_dynamic(data)
    }
}

/// Add `new_vault` to a script of a RestEndPoint living in `namespace`
pub(crate) fn register(engine: &mut Engine, client: Client, namespace: &str) {
    let namespace = namespace.to_string();
    let audience = std::env::var("VAULT_AUDIENCE").unwrap_or_else(|_| DEFAULT_AUDIENCE.to_string());
    engine
        .register_type_with_name::<VaultClient>("VaultClient")
        .register_fn("kv_read", VaultClient::rhai_kv_read)
        .register_fn("new_vault", move |options: Map| -> RhaiRes<VaultClient> {
            vynil_core::rt::block_on(connect(client.clone(), &namespace, options, &audience))
                .map_err(|e| rhai_err(error(e.to_string())))?
                .map_err(rhai_err)
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::{Request, Response};
    use kube::client::Body;
    use std::sync::{Arc, Mutex};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    const JWT: &str = "jwt-of-the-serviceaccount";
    const VAULT_TOKEN: &str = "s.vault-token";
    const LEAK: &str = "body-that-must-not-leak";

    type Seen = Arc<Mutex<Vec<String>>>;

    /// A Kubernetes API holding one ServiceAccount, recording the calls it receives
    fn kube_api(annotated: bool) -> (Client, Seen) {
        let (service, mut handle) = tower_test::mock::pair::<Request<Body>, Response<Body>>();
        let seen = Seen::default();
        let record = seen.clone();
        tokio::spawn(async move {
            while let Some((request, send)) = handle.next_request().await {
                let call = format!("{} {}", request.method(), request.uri().path());
                let body = request.into_body().collect_bytes().await.unwrap();
                let body = String::from_utf8_lossy(&body).to_string();
                record.lock().unwrap().push(format!("{call} {body}"));
                let answer = if call.ends_with("/token") {
                    json!({"apiVersion": "authentication.k8s.io/v1", "kind": "TokenRequest",
                        "spec": {"audiences": ["vault"]},
                        "status": {"token": JWT, "expirationTimestamp": "2030-01-01T00:00:00Z"}})
                } else {
                    let annotations = if annotated {
                        json!({ALLOW_TOKEN_ANNOTATION: "true"})
                    } else {
                        json!({})
                    };
                    json!({"apiVersion": "v1", "kind": "ServiceAccount",
                        "metadata": {"name": "app", "namespace": "team", "annotations": annotations}})
                };
                send.send_response(Response::new(Body::from(serde_json::to_vec(&answer).unwrap())));
            }
        });
        (Client::new(service, "team"), seen)
    }

    /// A Vault accepting the login (unless `login` is not 200) and serving `secret/data/app/db`
    async fn vault_api(login: u16) -> (String, Seen) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Seen::default();
        let record = seen.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let record = record.clone();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let request = loop {
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        buffer.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&buffer).to_string();
                        let complete = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                            let length = head
                                .lines()
                                .find_map(|l| {
                                    l.to_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(str::trim)
                                        .map(str::to_string)
                                })
                                .and_then(|l| l.parse::<usize>().ok())
                                .unwrap_or(0);
                            body.len() >= length
                        });
                        if complete || n == 0 {
                            break text;
                        }
                    };
                    record.lock().unwrap().push(request.clone());
                    let (status, body) = if request.starts_with("POST /v1/auth/kubernetes/login ") {
                        if login == 200 {
                            (200, json!({"auth": {"client_token": VAULT_TOKEN}}))
                        } else {
                            (login, json!({"errors": [LEAK]}))
                        }
                    } else if request.starts_with("GET /v1/secret/data/app/db ") {
                        (
                            200,
                            json!({"data": {"data": {"password": "p4ss"}, "metadata": {}}}),
                        )
                    } else {
                        (403, json!({"errors": [LEAK]}))
                    };
                    let body = body.to_string();
                    let answer = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(answer.as_bytes()).await;
                });
            }
        });
        (url, seen)
    }

    fn options(url: &str, extra: &[(&str, &str)]) -> Map {
        [("url", url), ("serviceAccount", "app"), ("role", "app-role")]
            .iter()
            .chain(extra)
            .map(|(k, v)| ((*k).into(), Dynamic::from((*v).to_string())))
            .collect()
    }

    async fn failure(client: Client, options: Map, audience: &str) -> String {
        match connect(client, "team", options, audience).await {
            Ok(_) => panic!("new_vault should have failed"),
            Err(e) => {
                let msg = e.to_string();
                for secret in [JWT, VAULT_TOKEN, LEAK] {
                    assert!(!msg.contains(secret), "leak in: {msg}");
                }
                msg
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_script_logs_in_and_reads_a_secret() {
        let (client, kube_calls) = kube_api(true);
        let (url, vault_calls) = vault_api(200).await;
        let mut engine = Engine::new();
        register(&mut engine, client, "team");
        let password: String = engine
            .eval(&format!(
                r#"let vault = new_vault(#{{url: "{url}", serviceAccount: "app", role: "app-role"}});
                   vault.kv_read("secret", "app/db").password"#
            ))
            .unwrap();
        assert_eq!(password, "p4ss");

        let kube_calls = kube_calls.lock().unwrap();
        assert!(kube_calls[0].starts_with("GET /api/v1/namespaces/team/serviceaccounts/app "));
        assert!(kube_calls[1].starts_with("POST /api/v1/namespaces/team/serviceaccounts/app/token "));
        assert!(kube_calls[1].contains(r#""audiences":["vault"]"#));
        assert!(kube_calls[1].contains(r#""expirationSeconds":600"#));
        let vault_calls = vault_calls.lock().unwrap();
        assert!(vault_calls[0].contains(JWT) && vault_calls[0].contains("app-role"));
        assert!(vault_calls[1].contains(&format!("x-vault-token: {VAULT_TOKEN}")));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_serviceaccount_has_to_opt_in() {
        let (client, kube_calls) = kube_api(false);
        let (url, vault_calls) = vault_api(200).await;
        let msg = failure(client, options(&url, &[]), "vault").await;
        assert!(msg.contains(ALLOW_TOKEN_ANNOTATION), "{msg}");
        assert_eq!(kube_calls.lock().unwrap().len(), 1, "no token request");
        assert!(vault_calls.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invalid_options_are_refused_before_any_call() {
        let (client, kube_calls) = kube_api(true);
        let url = "http://127.0.0.1:1";
        for (extra, expected) in [
            (("namespace", "other"), "unknown option 'namespace'"),
            (
                ("serviceAccount", "../../other/serviceaccounts/app"),
                "invalid ServiceAccount name",
            ),
            (("serviceAccount", "app/token"), "invalid ServiceAccount name"),
            (("mount", "../sys"), "invalid Vault path"),
            (("url", "http://user:secret@vault"), "without credentials"),
            (("url", "file:///etc/passwd"), "http(s) URL"),
            (("ca", "not a certificate"), "ca"),
        ] {
            let msg = failure(client.clone(), options(url, &[extra]), "vault").await;
            assert!(msg.contains(expected), "{extra:?}: {msg}");
        }
        for audience in ["", "api", "https://kubernetes.default.svc.cluster.local"] {
            let msg = failure(client.clone(), options(url, &[]), audience).await;
            assert!(msg.contains("is refused"), "{audience}: {msg}");
        }
        assert!(kube_calls.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_login_only_reports_the_status() {
        let (client, _) = kube_api(true);
        let (url, _) = vault_api(400).await;
        let msg = failure(client, options(&url, &[]), "vault").await;
        assert!(msg.ends_with("role 'app-role': HTTP 400"), "{msg}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_read_only_reports_the_path_and_the_status() {
        let (client, _) = kube_api(true);
        let (url, vault_calls) = vault_api(200).await;
        let vault = connect(client, "team", options(&url, &[]), "vault")
            .await
            .unwrap();
        let msg = vault.read_kv("secret", "other/db").await.unwrap_err().to_string();
        assert!(msg.contains("'other/db'") && msg.ends_with("HTTP 403"), "{msg}");
        assert!(!msg.contains(LEAK) && !msg.contains(VAULT_TOKEN), "{msg}");

        for path in [
            "../other",
            "app/../other",
            "app/db?version=1",
            "app%2F..",
            "",
            "/app",
        ] {
            assert!(vault.read_kv("secret", path).await.is_err(), "{path}");
        }
        assert_eq!(vault_calls.lock().unwrap().len(), 2, "login and one read");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses k8s current-context and a Vault set up by hack/vault-e2e.sh"]
    async fn integration_vault_kubernetes_auth() {
        let url = std::env::var("VAULT_ADDR").expect("VAULT_ADDR, see hack/vault-e2e.sh");
        let client = Client::try_default().await.unwrap();
        let login = |account: &str, role: &str| {
            let mut options = options(&url, &[]);
            options.insert("serviceAccount".into(), account.to_string().into());
            options.insert("role".into(), role.to_string().into());
            connect(client.clone(), "vault-e2e", options, "vault")
        };

        let vault = login("app", "app").await.unwrap();
        let data = vault.read_kv("secret", "app/db").await.unwrap();
        assert_eq!(data["password"], "s3cret");

        let outside = vault.read_kv("secret", "other/db").await.unwrap_err();
        assert!(outside.to_string().ends_with("HTTP 403"), "{outside}");

        let refused = login("not-annotated", "app").await.err().unwrap();
        assert!(refused.to_string().contains(ALLOW_TOKEN_ANNOTATION), "{refused}");

        assert!(login("app", "unknown-role").await.is_err());
    }
}
