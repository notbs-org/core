//! Where the Documents features that call a model (mail analysis, search embeddings) reach the
//! model gateway: a loopback address, or HTTPS with a fixed `connect_ip` or a `connect_host`.
//!
//! In a Compose install the gateway is reached by its service name (`connect_host`), which is
//! resolved before use; TLS still checks the gateway's certificate against the install's own
//! CA and the origin's name.
use nabs_model_adapter::v1::{ModelAdapter, OpenAiProvider, TrustedHttps};
use serde::Deserialize;
use std::{
    io::{self, Read},
    net::{IpAddr, SocketAddr},
    num::{NonZeroU16, NonZeroU32},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

pub(crate) type Adapter = ModelAdapter<OpenAiProvider>;

/// Builds the error of the calling feature's configuration.
pub(crate) type Invalid = fn(&str) -> io::Error;

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum Endpoint {
    Loopback(SocketAddr),
    Https(HttpsEndpoint),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HttpsEndpoint {
    origin: String,
    /// A fixed address to connect to, or
    #[serde(default)]
    connect_ip: Option<IpAddr>,
    /// a host name resolved before use, such as a Compose service name.
    #[serde(default)]
    connect_host: Option<String>,
    ca_file: PathBuf,
}

/// What the route is asked for.
#[derive(Clone, Copy)]
pub(crate) enum Shape {
    Text,
    Json,
    /// An embedding of this size, or of any size when it is not configured.
    Embedding(Option<NonZeroU16>),
}

/// The route behind the endpoint.
pub(crate) struct Route<'a> {
    pub(crate) profile: &'static str,
    pub(crate) model: String,
    pub(crate) max_input_tokens: NonZeroU32,
    pub(crate) secret_file: Option<&'a Path>,
    pub(crate) shape: Shape,
}

/// The gateway behind a host name: the provider is built again when its address changes.
struct Resolved {
    host: String,
    port: u16,
    origin: String,
    ca: Vec<u8>,
    token: String,
    profile: &'static str,
    model: String,
    max_input_tokens: NonZeroU32,
    shape: Shape,
}

impl Resolved {
    fn adapter(&self, ip: IpAddr) -> Result<Adapter, &'static str> {
        let endpoint =
            TrustedHttps::new(&self.origin, ip, self.ca.clone()).map_err(|_| "endpoint")?;
        let provider = OpenAiProvider::new_https(
            endpoint,
            self.profile.to_owned(),
            self.model.clone(),
            self.max_input_tokens,
            &self.token,
        )
        .map_err(|_| "endpoint, model or secret")?;
        Ok(ModelAdapter::Enabled(shaped(provider, self.shape)))
    }
}

fn shaped(provider: OpenAiProvider, shape: Shape) -> OpenAiProvider {
    match shape {
        Shape::Text => provider,
        Shape::Json => provider.with_json_mode(),
        Shape::Embedding(Some(dimensions)) => provider.into_embedding(dimensions),
        Shape::Embedding(None) => provider.into_embedding_of_any_size(),
    }
}

/// The configured model gateway.
pub(crate) struct Gateway {
    /// The provider, with the address it was built for when the gateway has a host name.
    adapter: Mutex<Option<(Option<IpAddr>, Arc<Adapter>)>>,
    resolved: Option<Resolved>,
}

impl Gateway {
    pub(crate) fn new(endpoint: Endpoint, route: Route<'_>, invalid: Invalid) -> io::Result<Self> {
        let token = route
            .secret_file
            .map(|path| secret(path, invalid))
            .transpose()?;
        let (adapter, resolved) = match endpoint {
            Endpoint::Loopback(address) => {
                let provider = OpenAiProvider::new(
                    address,
                    route.profile.to_owned(),
                    route.model,
                    route.max_input_tokens,
                    token.as_deref(),
                )
                .map_err(|_| invalid("endpoint, model or secret"))?;
                let adapter = ModelAdapter::Enabled(shaped(provider, route.shape));
                (Some((None, Arc::new(adapter))), None)
            }
            Endpoint::Https(https) => {
                if https.connect_ip.is_some() == https.connect_host.is_some()
                    || https
                        .connect_host
                        .as_deref()
                        .is_some_and(|host| !host_name(host))
                {
                    return Err(invalid("give connect_ip or connect_host"));
                }
                let resolved = Resolved {
                    port: origin_port(&https.origin).ok_or_else(|| invalid("endpoint"))?,
                    host: String::new(),
                    origin: https.origin,
                    ca: read_file(&https.ca_file, 16 * 1024, invalid)?,
                    token: token.ok_or_else(|| invalid("HTTPS needs secret_file"))?,
                    profile: route.profile,
                    model: route.model,
                    max_input_tokens: route.max_input_tokens,
                    shape: route.shape,
                };
                match (https.connect_ip, https.connect_host) {
                    (Some(ip), _) => {
                        let adapter = resolved.adapter(ip).map_err(invalid)?;
                        (Some((None, Arc::new(adapter))), None)
                    }
                    (None, host) => {
                        // Checks origin, CA, model and secret now; the address comes later.
                        resolved
                            .adapter(IpAddr::from([127, 0, 0, 1]))
                            .map_err(invalid)?;
                        let host = host.unwrap_or_default();
                        (None, Some(Resolved { host, ..resolved }))
                    }
                }
            }
        };
        Ok(Self {
            adapter: Mutex::new(adapter),
            resolved,
        })
    }

    /// The provider to call now; `None` while the gateway's host name does not resolve.
    pub(crate) async fn connect(&self) -> Option<Arc<Adapter>> {
        let Some(resolved) = &self.resolved else {
            let current = self.adapter.lock().ok()?;
            return current.as_ref().map(|(_, adapter)| adapter.clone());
        };
        let ip = tokio::net::lookup_host((resolved.host.as_str(), resolved.port))
            .await
            .ok()?
            .next()?
            .ip();
        let mut current = self.adapter.lock().ok()?;
        if let Some((Some(known), adapter)) = current.as_ref()
            && *known == ip
        {
            return Some(adapter.clone());
        }
        let adapter = Arc::new(resolved.adapter(ip).ok()?);
        *current = Some((Some(ip), adapter.clone()));
        Some(adapter)
    }
}

/// The port of an `https://host[:port]` origin.
fn origin_port(origin: &str) -> Option<u16> {
    let authority = origin.strip_prefix("https://")?;
    match authority.rsplit_once(':') {
        None => Some(443),
        Some((_, port)) => port.parse().ok().filter(|port| *port > 0),
    }
}

fn host_name(host: &str) -> bool {
    (1..=253).contains(&host.len())
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
}

/// Reads a configuration file or a file it names: absolute paths only, at most `max_bytes`.
pub(crate) fn read_file(path: &Path, max_bytes: u64, invalid: Invalid) -> io::Result<Vec<u8>> {
    if !path.is_absolute() {
        return Err(invalid("file paths must be absolute"));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .map_err(|_| invalid("a referenced file cannot be read"))?
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(invalid("a referenced file is too large"));
    }
    Ok(bytes)
}

fn secret(path: &Path, invalid: Invalid) -> io::Result<String> {
    let text = String::from_utf8(read_file(path, 4096, invalid)?).map_err(|_| invalid("secret"))?;
    let text = text.trim_end_matches(['\n', '\r']);
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(invalid("secret"));
    }
    Ok(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_port_of_an_https_origin() {
        assert_eq!(origin_port("https://gateway.internal:4000"), Some(4000));
        assert_eq!(origin_port("https://gateway.internal"), Some(443));
        assert_eq!(origin_port("http://gateway.internal:4000"), None);
    }
}
