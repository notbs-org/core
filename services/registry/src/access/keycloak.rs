//! The Keycloak Admin API through the realm's dedicated service-account client.
//!
//! The client secret stays in this process: it is sent only to Keycloak's token endpoint and
//! never logged or returned.
use axum::http::{HeaderValue, Method, StatusCode, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    net::SocketAddr,
    time::{Duration, Instant},
};
use tokio::{net::TcpStream, sync::Mutex, task::JoinSet, time::timeout};
use uuid::Uuid;

const DEADLINE: Duration = Duration::from_secs(5);
const MAX_REPLY_BYTES: usize = 4 * 1024 * 1024;
const MAX_USERS: usize = 1000;
/// The client with which people sign in to the Workspace.
const WORKSPACE: &str = "nabs-workspace";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    Unavailable,
    /// Keycloak already has an account with this user name or e-mail.
    Conflict,
    NotFound,
    /// The realm's policy does not accept the password.
    Password,
}

pub(crate) struct Keycloak {
    address: SocketAddr,
    realm: String,
    token_form: Bytes,
    token: Mutex<Option<(HeaderValue, Instant)>>,
    /// The secret of the client that exchanges MCP tokens, read once from Keycloak.
    exchange_secret: Mutex<Option<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Account {
    pub(crate) id: Uuid,
    #[serde(default)]
    service_account_client_id: Option<String>,
    pub(crate) username: String,
    #[serde(default)]
    pub(crate) first_name: Option<String>,
    #[serde(default)]
    pub(crate) last_name: Option<String>,
    #[serde(default)]
    pub(crate) email: Option<String>,
    #[serde(default)]
    pub(crate) enabled: bool,
}

impl Account {
    fn is_person(&self) -> bool {
        self.service_account_client_id.is_none() && !self.username.starts_with("service-account-")
    }
}

impl Keycloak {
    pub(crate) fn new(address: SocketAddr, realm: &str, client_id: &str, secret: &str) -> Self {
        let form = form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "client_credentials")
            .append_pair("client_id", client_id)
            .append_pair("client_secret", secret)
            .finish();
        Self {
            address,
            realm: realm.to_owned(),
            token_form: Bytes::from(form),
            token: Mutex::new(None),
            exchange_secret: Mutex::new(None),
        }
    }

    async fn bearer(&self) -> Result<HeaderValue, Failure> {
        let mut cached = self.token.lock().await;
        if let Some((token, until)) = cached.as_ref()
            && Instant::now() < *until
        {
            return Ok(token.clone());
        }
        #[derive(Deserialize)]
        struct Token {
            access_token: String,
            expires_in: u64,
        }
        let path = format!("/realms/{}/protocol/openid-connect/token", self.realm);
        let (status, body) = self
            .send(
                Method::POST,
                &path,
                None,
                Some(("application/x-www-form-urlencoded", self.token_form.clone())),
            )
            .await?;
        if status != StatusCode::OK {
            tracing::warn!(
                event = "access_keycloak_token_refused",
                status = status.as_u16(),
                "Keycloak refused the user administration client"
            );
            return Err(Failure::Unavailable);
        }
        let token: Token = serde_json::from_slice(&body).map_err(|_| Failure::Unavailable)?;
        let mut bearer = HeaderValue::from_str(&format!("Bearer {}", token.access_token))
            .map_err(|_| Failure::Unavailable)?;
        bearer.set_sensitive(true);
        let lifetime = Duration::from_secs(token.expires_in.saturating_sub(30));
        *cached = Some((bearer.clone(), Instant::now() + lifetime));
        Ok(bearer)
    }

    async fn admin(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, Bytes), Failure> {
        let bearer = self.bearer().await?;
        let path = format!("/admin/realms/{}{path}", self.realm);
        let body = body.map(|body| ("application/json", Bytes::from(body.to_string())));
        let reply = self.send(method.clone(), &path, Some(bearer), body).await;
        match &reply {
            Ok((status, body)) if status.is_client_error() || status.is_server_error() => {
                // The operator needs Keycloak's own reason; users only see "unavailable".
                tracing::warn!(
                    event = "keycloak_admin_refused",
                    %method,
                    path = %path.split('?').next().unwrap_or_default(),
                    status = status.as_u16(),
                    reason = %String::from_utf8_lossy(&body[..body.len().min(300)]),
                );
            }
            Err(_) => tracing::warn!(event = "keycloak_admin_unreachable", %method),
            Ok(_) => {}
        }
        reply
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        bearer: Option<HeaderValue>,
        body: Option<(&'static str, Bytes)>,
    ) -> Result<(StatusCode, Bytes), Failure> {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, self.address.to_string())
            .header(header::CONNECTION, "close")
            .header(header::ACCEPT, "application/json");
        if let Some(bearer) = bearer {
            request = request.header(header::AUTHORIZATION, bearer);
        }
        let request = match body {
            Some((kind, body)) => request
                .header(header::CONTENT_TYPE, kind)
                .body(Full::new(body)),
            None => request.body(Full::default()),
        }
        .map_err(|_| Failure::Unavailable)?;
        let address = self.address;
        timeout(DEADLINE, async move {
            let stream = TcpStream::connect(address)
                .await
                .map_err(|_| Failure::Unavailable)?;
            let (mut client, connection) = http1::Builder::new()
                .handshake(TokioIo::new(stream))
                .await
                .map_err(|_| Failure::Unavailable)?;
            let mut driver = JoinSet::new();
            driver.spawn(connection);
            let response = client
                .send_request(request)
                .await
                .map_err(|_| Failure::Unavailable)?;
            let status = response.status();
            let location = response.headers().get(header::LOCATION).cloned();
            let mut bytes = Limited::new(response.into_body(), MAX_REPLY_BYTES)
                .collect()
                .await
                .map_err(|_| Failure::Unavailable)?
                .to_bytes();
            // A created user answers with its address only.
            if status == StatusCode::CREATED
                && let Some(location) = location
            {
                bytes = Bytes::copy_from_slice(location.as_bytes());
            }
            Ok((status, bytes))
        })
        .await
        .map_err(|_| Failure::Unavailable)?
    }

    /// Every person in the realm (service accounts excluded).
    pub(crate) async fn accounts(&self) -> Result<Vec<Account>, Failure> {
        let path = format!("/users?briefRepresentation=true&first=0&max={MAX_USERS}");
        match self.admin(Method::GET, &path, None).await? {
            (StatusCode::OK, body) => {
                let accounts: Vec<Account> =
                    serde_json::from_slice(&body).map_err(|_| Failure::Unavailable)?;
                Ok(accounts.into_iter().filter(Account::is_person).collect())
            }
            _ => Err(Failure::Unavailable),
        }
    }

    pub(crate) async fn account(&self, id: Uuid) -> Result<Account, Failure> {
        match self
            .admin(Method::GET, &format!("/users/{id}"), None)
            .await?
        {
            (StatusCode::OK, body) => {
                let account: Account =
                    serde_json::from_slice(&body).map_err(|_| Failure::Unavailable)?;
                (account.id == id && account.is_person())
                    .then_some(account)
                    .ok_or(Failure::NotFound)
            }
            (StatusCode::NOT_FOUND, _) => Err(Failure::NotFound),
            _ => Err(Failure::Unavailable),
        }
    }

    pub(crate) async fn find_by_email(&self, email: &str) -> Result<Option<Account>, Failure> {
        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("email", email)
            .append_pair("exact", "true")
            .append_pair("briefRepresentation", "true")
            .finish();
        match self
            .admin(Method::GET, &format!("/users?{query}"), None)
            .await?
        {
            (StatusCode::OK, body) => {
                let accounts: Vec<Account> =
                    serde_json::from_slice(&body).map_err(|_| Failure::Unavailable)?;
                Ok(accounts.into_iter().find(|account| account.is_person()))
            }
            _ => Err(Failure::Unavailable),
        }
    }

    /// Create an enabled account; without a password nobody can sign in with it yet.
    pub(crate) async fn create(
        &self,
        first_name: Option<&str>,
        last_name: Option<&str>,
        email: &str,
        password: Option<&str>,
    ) -> Result<Uuid, Failure> {
        let mut body = json!({
            "username": email,
            "email": email,
            "emailVerified": true,
            "enabled": true,
        });
        if let Some(password) = password {
            body["credentials"] =
                json!([{"type": "password", "value": password, "temporary": false}]);
        }
        for (key, name) in [("firstName", first_name), ("lastName", last_name)] {
            if let Some(name) = name {
                body[key] = json!(name);
            }
        }
        match self.admin(Method::POST, "/users", Some(body)).await? {
            (StatusCode::CREATED, location) => std::str::from_utf8(&location)
                .ok()
                .and_then(|location| location.rsplit('/').next())
                .and_then(|id| Uuid::try_parse(id).ok())
                .ok_or(Failure::Unavailable),
            (StatusCode::CONFLICT, _) => Err(Failure::Conflict),
            _ => Err(Failure::Unavailable),
        }
    }

    pub(crate) async fn set_enabled(&self, id: Uuid, enabled: bool) -> Result<(), Failure> {
        // Send the whole profile: Keycloak's user profile treats missing fields as unset.
        let account = self.account(id).await?;
        let body = json!({
            "username": account.username,
            "email": account.email,
            "firstName": account.first_name,
            "lastName": account.last_name,
            "enabled": enabled,
        });
        expect_no_content(
            self.admin(Method::PUT, &format!("/users/{id}"), Some(body))
                .await?,
        )?;
        if !enabled {
            self.sign_out(id).await?;
        }
        Ok(())
    }

    /// Set the password and end the person's sessions.
    pub(crate) async fn set_password(&self, id: Uuid, password: &str) -> Result<(), Failure> {
        let body = json!({"type": "password", "value": password, "temporary": false});
        let path = format!("/users/{id}/reset-password");
        let reply = self.admin(Method::PUT, &path, Some(body)).await?;
        if reply.0 == StatusCode::BAD_REQUEST {
            return Err(Failure::Password);
        }
        expect_no_content(reply)?;
        self.sign_out(id).await
    }

    async fn sign_out(&self, id: Uuid) -> Result<(), Failure> {
        expect_no_content(
            self.admin(Method::POST, &format!("/users/{id}/logout"), None)
                .await?,
        )
    }

    pub(crate) async fn delete(&self, id: Uuid) -> Result<(), Failure> {
        expect_no_content(
            self.admin(Method::DELETE, &format!("/users/{id}"), None)
                .await?,
        )
    }

    /// The latest sign-in of each person among the realm's recorded login events. Empty when
    /// events are not recorded or cannot be read: the list of users does not depend on it.
    pub(crate) async fn last_sign_ins(&self) -> HashMap<Uuid, i64> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Event {
            time: i64,
            user_id: Option<String>,
        }
        let path = format!("/events?type=LOGIN&first=0&max={MAX_USERS}");
        let mut latest = HashMap::new();
        let Ok((StatusCode::OK, body)) = self.admin(Method::GET, &path, None).await else {
            return latest;
        };
        let events: Vec<Event> = serde_json::from_slice(&body).unwrap_or_default();
        for event in events {
            if let Some(user) = event
                .user_id
                .as_deref()
                .and_then(|id| Uuid::try_parse(id).ok())
            {
                let time = latest.entry(user).or_insert(event.time);
                *time = (*time).max(event.time);
            }
        }
        latest
    }
}

/// The client secret Keycloak answers in `{"value": ...}`.
fn secret((status, body): (StatusCode, Bytes)) -> Result<String, Failure> {
    #[derive(Deserialize)]
    struct Secret {
        value: String,
    }
    match status {
        StatusCode::OK => serde_json::from_slice::<Secret>(&body)
            .ok()
            .map(|secret| secret.value)
            .filter(|value| !value.is_empty())
            .ok_or(Failure::Unavailable),
        StatusCode::NOT_FOUND => Err(Failure::NotFound),
        _ => Err(Failure::Unavailable),
    }
}

/// An API access: a confidential client with only the client credentials grant. Its tokens
/// carry the Workspace audience and the access's name, which services record as the actor.
pub(crate) struct NewClient<'a> {
    pub(crate) client_id: &'a str,
    pub(crate) name: &'a str,
}

impl Keycloak {
    /// Create the client; returns Keycloak's id of it and of its service account, which is
    /// the subject of its tokens.
    ///
    /// Keycloak refuses protocol mappers from an account that only manages clients, so the
    /// client has none: the realm's default client scope `nabs-api-access` (set up by the
    /// platform) adds the NABS audience, and the `profile` scope turns the service account's
    /// first name, set here to the access's name, into the `name` claim.
    pub(crate) async fn create_client(
        &self,
        client: &NewClient<'_>,
    ) -> Result<(Uuid, Uuid), Failure> {
        let body = json!({
            "clientId": client.client_id,
            "name": client.name,
            "description": "API access of Not Another Business System",
            "protocol": "openid-connect",
            "enabled": true,
            "publicClient": false,
            "serviceAccountsEnabled": true,
            "standardFlowEnabled": false,
            "implicitFlowEnabled": false,
            "directAccessGrantsEnabled": false,
            "clientAuthenticatorType": "client-secret",
        });
        let id = match self.admin(Method::POST, "/clients", Some(body)).await? {
            (StatusCode::CREATED, location) => std::str::from_utf8(&location)
                .ok()
                .and_then(|location| location.rsplit('/').next())
                .and_then(|id| Uuid::try_parse(id).ok())
                .ok_or(Failure::Unavailable)?,
            (StatusCode::CONFLICT, _) => return Err(Failure::Conflict),
            _ => return Err(Failure::Unavailable),
        };
        #[derive(Deserialize)]
        struct ServiceAccount {
            id: Uuid,
        }
        let account = match self
            .admin(
                Method::GET,
                &format!("/clients/{id}/service-account-user"),
                None,
            )
            .await
        {
            Ok((StatusCode::OK, body)) => serde_json::from_slice::<ServiceAccount>(&body)
                .map(|account| account.id)
                .map_err(|_| Failure::Unavailable),
            _ => Err(Failure::Unavailable),
        };
        let account = match account {
            Ok(account) => self
                .name_account(account, client.name)
                .await
                .map(|()| account),
            Err(failure) => Err(failure),
        };
        match account {
            Ok(account) => Ok((id, account)),
            Err(failure) => {
                // Do not leave a client behind that no list shows.
                let _ = self.delete_client(id).await;
                Err(failure)
            }
        }
    }

    async fn name_account(&self, account: Uuid, name: &str) -> Result<(), Failure> {
        // Not `account()`: that one shows only people, and this is the client's service account.
        let current: Account = match self
            .admin(Method::GET, &format!("/users/{account}"), None)
            .await?
        {
            (StatusCode::OK, body) => {
                serde_json::from_slice(&body).map_err(|_| Failure::Unavailable)?
            }
            _ => return Err(Failure::Unavailable),
        };
        let body = json!({
            "username": current.username,
            "email": current.email,
            "firstName": name,
            "lastName": current.last_name,
            "enabled": true,
        });
        expect_no_content(
            self.admin(Method::PUT, &format!("/users/{account}"), Some(body))
                .await?,
        )
    }

    pub(crate) async fn client_secret(&self, id: Uuid) -> Result<String, Failure> {
        secret(
            self.admin(Method::GET, &format!("/clients/{id}/client-secret"), None)
                .await?,
        )
    }

    /// A new secret; the old one stops working at once.
    pub(crate) async fn rotate_secret(&self, id: Uuid) -> Result<String, Failure> {
        secret(
            self.admin(Method::POST, &format!("/clients/{id}/client-secret"), None)
                .await?,
        )
    }

    pub(crate) async fn delete_client(&self, id: Uuid) -> Result<(), Failure> {
        expect_no_content(
            self.admin(Method::DELETE, &format!("/clients/{id}"), None)
                .await?,
        )
    }
}

/// The client scope of people's AI programs and the client that exchanges their tokens; the
/// platform sets up both.
pub(crate) const MCP: &str = "nabs-mcp";

/// Why a program's token gave none the owners accept.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NoExchange {
    /// The person's session with the program has ended: signed out, disconnected or expired.
    Ended,
    Unavailable,
}

/// A person's consent to a program: its client ID and when they gave it (Unix milliseconds).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Consent {
    pub(crate) client_id: String,
    #[serde(default)]
    pub(crate) created_date: Option<i64>,
    #[serde(default)]
    granted_client_scopes: Vec<String>,
}

impl Keycloak {
    /// Create a public client for an AI program: only the sign-in in the browser with PKCE
    /// (S256) and the person's consent, only loopback addresses, and only the MCP scope. Its
    /// default scopes are named here, so the realm's scope for API accesses is not among them.
    /// A client that already exists is the same program again.
    pub(crate) async fn create_program(
        &self,
        client_id: &str,
        name: &str,
        redirect_uris: &[String],
    ) -> Result<(), Failure> {
        let body = json!({
            "clientId": client_id,
            "name": name,
            "description": "AI program of a person, read-only over MCP",
            "protocol": "openid-connect",
            "enabled": true,
            "publicClient": true,
            "standardFlowEnabled": true,
            "implicitFlowEnabled": false,
            "directAccessGrantsEnabled": false,
            "serviceAccountsEnabled": false,
            "consentRequired": true,
            "fullScopeAllowed": false,
            "redirectUris": redirect_uris,
            "webOrigins": [],
            "attributes": {"pkce.code.challenge.method": "S256"},
            "defaultClientScopes": ["basic", MCP],
            "optionalClientScopes": ["offline_access"],
        });
        match self.admin(Method::POST, "/clients", Some(body)).await? {
            (StatusCode::CREATED | StatusCode::CONFLICT, _) => Ok(()),
            _ => Err(Failure::Unavailable),
        }
    }

    pub(crate) async fn delete_program(&self, client_id: &str) -> Result<(), Failure> {
        let id = self.client(client_id).await?;
        self.delete_client(id).await
    }

    /// Keycloak's ID of a client.
    async fn client(&self, client_id: &str) -> Result<Uuid, Failure> {
        #[derive(Deserialize)]
        struct Found {
            id: Uuid,
        }
        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("clientId", client_id)
            .finish();
        match self
            .admin(Method::GET, &format!("/clients?{query}"), None)
            .await?
        {
            (StatusCode::OK, body) => serde_json::from_slice::<Vec<Found>>(&body)
                .map_err(|_| Failure::Unavailable)?
                .into_iter()
                .next()
                .map(|client| client.id)
                .ok_or(Failure::NotFound),
            _ => Err(Failure::Unavailable),
        }
    }

    /// The text on the sign-in page: the description of the Workspace's client, which the
    /// login theme prints.
    pub(crate) async fn sign_in_text(&self) -> Result<String, Failure> {
        let client = self.workspace().await?.1;
        Ok(client
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }

    pub(crate) async fn set_sign_in_text(&self, text: &str) -> Result<(), Failure> {
        let (id, mut client) = self.workspace().await?;
        client.insert("description".into(), json!(text));
        expect_no_content(
            self.admin(
                Method::PUT,
                &format!("/clients/{id}"),
                Some(Value::Object(client)),
            )
            .await?,
        )
    }

    async fn workspace(&self) -> Result<(Uuid, serde_json::Map<String, Value>), Failure> {
        let id = self.client(WORKSPACE).await?;
        match self
            .admin(Method::GET, &format!("/clients/{id}"), None)
            .await?
        {
            (StatusCode::OK, body) => serde_json::from_slice(&body)
                .map(|client| (id, client))
                .map_err(|_| Failure::Unavailable),
            _ => Err(Failure::Unavailable),
        }
    }

    /// The programs a person allowed to read over MCP.
    pub(crate) async fn mcp_consents(&self, subject: Uuid) -> Result<Vec<Consent>, Failure> {
        match self
            .admin(Method::GET, &format!("/users/{subject}/consents"), None)
            .await?
        {
            (StatusCode::OK, body) => {
                let consents: Vec<Consent> =
                    serde_json::from_slice(&body).map_err(|_| Failure::Unavailable)?;
                Ok(consents
                    .into_iter()
                    .filter(|consent| {
                        consent
                            .granted_client_scopes
                            .iter()
                            .any(|scope| scope == MCP)
                    })
                    .collect())
            }
            _ => Err(Failure::Unavailable),
        }
    }

    /// Take a person's consent back: Keycloak also ends the program's sessions and tokens.
    pub(crate) async fn revoke_consent(
        &self,
        subject: Uuid,
        client_id: &str,
    ) -> Result<(), Failure> {
        let client: String = form_urlencoded::byte_serialize(client_id.as_bytes()).collect();
        expect_no_content(
            self.admin(
                Method::DELETE,
                &format!("/users/{subject}/consents/{client}"),
                None,
            )
            .await?,
        )
    }

    /// Exchange a token for the MCP endpoint for one of the same person that the owners accept
    /// (OAuth 2.0 Token Exchange). The program never sees the new token. Keycloak checks that
    /// the person's session with the program is still alive.
    pub(crate) async fn exchange(
        &self,
        token: &str,
    ) -> Result<(HeaderValue, Duration), NoExchange> {
        #[derive(Deserialize)]
        struct Exchanged {
            access_token: String,
            expires_in: u64,
        }
        let mut cached = self.exchange_secret.lock().await;
        let secret = match cached.as_ref() {
            Some(secret) => secret.clone(),
            None => {
                let id = self
                    .client(MCP)
                    .await
                    .map_err(|_| NoExchange::Unavailable)?;
                let secret = self
                    .client_secret(id)
                    .await
                    .map_err(|_| NoExchange::Unavailable)?;
                cached.insert(secret).clone()
            }
        };
        drop(cached);
        let form = form_urlencoded::Serializer::new(String::new())
            .append_pair(
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            )
            .append_pair("client_id", MCP)
            .append_pair("client_secret", &secret)
            .append_pair("subject_token", token)
            .append_pair(
                "subject_token_type",
                "urn:ietf:params:oauth:token-type:access_token",
            )
            .finish();
        let path = format!("/realms/{}/protocol/openid-connect/token", self.realm);
        let (status, body) = self
            .send(
                Method::POST,
                &path,
                None,
                Some(("application/x-www-form-urlencoded", Bytes::from(form))),
            )
            .await
            .map_err(|_| NoExchange::Unavailable)?;
        match status {
            StatusCode::OK => {
                let token: Exchanged =
                    serde_json::from_slice(&body).map_err(|_| NoExchange::Unavailable)?;
                let mut bearer = HeaderValue::from_str(&format!("Bearer {}", token.access_token))
                    .map_err(|_| NoExchange::Unavailable)?;
                bearer.set_sensitive(true);
                Ok((bearer, Duration::from_secs(token.expires_in)))
            }
            StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN => Err(NoExchange::Ended),
            status => {
                // Perhaps a new secret in Keycloak: read it again next time.
                *self.exchange_secret.lock().await = None;
                tracing::warn!(
                    event = "mcp_token_exchange_refused",
                    status = status.as_u16()
                );
                Err(NoExchange::Unavailable)
            }
        }
    }
}

fn expect_no_content((status, _): (StatusCode, Bytes)) -> Result<(), Failure> {
    match status {
        StatusCode::NO_CONTENT | StatusCode::OK => Ok(()),
        StatusCode::NOT_FOUND => Err(Failure::NotFound),
        StatusCode::CONFLICT => Err(Failure::Conflict),
        _ => Err(Failure::Unavailable),
    }
}
