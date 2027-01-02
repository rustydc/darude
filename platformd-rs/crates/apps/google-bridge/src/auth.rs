use super::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use sha2::{Digest, Sha256};

#[derive(Serialize, Deserialize, Copy, Clone, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Off,
    Read,
    Write,
}
#[derive(Serialize, Deserialize, Copy, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct Modes {
    pub calendar: Mode,
    pub drive: Mode,
    pub sheets: Mode,
}

impl Modes {
    fn scopes(self) -> Result<Vec<String>> {
        let mut scopes = vec!["openid".into(), "email".into()];
        for (mode, read, write) in [
            (self.calendar, "calendar.events.readonly", "calendar.events"),
            (self.drive, "drive.readonly", "drive"),
            (self.sheets, "spreadsheets.readonly", "spreadsheets"),
        ] {
            let scope = match mode {
                Mode::Off => continue,
                Mode::Read => read,
                Mode::Write => write,
            };
            scopes.push(format!("https://www.googleapis.com/auth/{scope}"));
        }
        ensure!(scopes.len() > 2, "Choose at least one service.");
        if self.calendar != Mode::Off {
            scopes.push("https://www.googleapis.com/auth/calendar.calendarlist.readonly".into());
        }
        Ok(scopes)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Credentials {
    pub client_id: String,
    secret: String,
    refresh: String,
    pub modes: Modes,
}
pub struct Login {
    client_id: String,
    secret: String,
    verifier: String,
    state: String,
    redirect: String,
    modes: Modes,
    started: Instant,
}
pub struct Access {
    token: String,
    until: Instant,
}

fn text<'a>(doc: &'a Value, k: &str) -> Result<&'a str> {
    doc[k].as_str().filter(|s| !s.is_empty()).context("Google returned an incomplete response.")
}

pub async fn bytes(mut response: reqwest::Response) -> Result<Vec<u8>> {
    match response.status().as_u16() {
        200..=299 => {}
        401 => bail!("Google session expired. Reconnect your account."),
        403 => bail!("Google denied access. Check permissions, scopes and enabled APIs."),
        404 => bail!("Resource unavailable."),
        410 => bail!("Change token expired. Rescan the calendar without a sync token."),
        412 => bail!("The event has changed. Read it again before editing."),
        429 => bail!("Google quota reached. Try again later."),
        code => bail!("Google request failed (HTTP {code})."),
    }
    let mut body = vec![];
    while let Some(chunk) =
        response.chunk().await.map_err(|_| anyhow!("Incomplete Google response."))?
    {
        ensure!(
            body.len() + chunk.len() <= LIMIT,
            "Google response exceeds 8 MiB. Request a smaller range."
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub async fn decode(response: reqwest::Response) -> Result<Value> {
    let data = bytes(response).await?;
    if data.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&data).map_err(|_| anyhow!("Unexpected response from Google."))
}

impl Bridge {
    pub fn begin(
        &mut self,
        state: &str,
        redirect: &str,
        client_id: &str,
        secret: &str,
        modes: Modes,
    ) -> Result<String> {
        let callback = Url::parse(redirect)?;
        ensure!(
            callback.scheme() == "https"
                || (callback.scheme() == "http"
                    && matches!(callback.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))),
            "Configure Darude with a public HTTPS address or localhost."
        );
        ensure!(state.len() >= 32 && callback.path() == "/oauth/callback", "Invalid callback.");
        ensure!(
            client_id.ends_with(".apps.googleusercontent.com") && client_id.len() <= 256,
            "Enter a Google Web application client ID."
        );
        let secret = if secret.is_empty() {
            self.state
                .credentials
                .as_ref()
                .filter(|c| c.client_id == client_id)
                .context("Enter the client secret.")?
                .secret
                .clone()
        } else {
            secret.to_owned()
        };
        let verifier = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
        let mut url = Url::parse("https://accounts.google.com/o/oauth2/v2/auth")?;
        url.query_pairs_mut().extend_pairs([
            ("client_id", client_id),
            ("redirect_uri", redirect),
            ("response_type", "code"),
            ("scope", &modes.scopes()?.join(" ")),
            ("access_type", "offline"),
            ("include_granted_scopes", "true"),
            ("prompt", "consent"),
            ("state", state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ]);
        if let Some(a) = &self.state.account {
            url.query_pairs_mut().append_pair("login_hint", &a.email);
        }
        self.login = Some(Login {
            client_id: client_id.into(),
            secret,
            verifier,
            state: state.into(),
            redirect: redirect.into(),
            modes,
            started: Instant::now(),
        });
        Ok(url.into())
    }

    async fn token(&self, form: &[(&str, &str)]) -> Result<(Value, Access)> {
        let url = self.endpoint(Url::parse("https://oauth2.googleapis.com/token")?);
        let response = self
            .http
            .post(url)
            .form(form)
            .send()
            .await
            .map_err(|_| anyhow!("Could not reach Google. Check the egress grant."))?;
        ensure!(
            response.status().is_success(),
            "Google authorization failed. Reconnect and check the client settings."
        );
        let v = decode(response).await?;
        let seconds = v["expires_in"].as_u64().unwrap_or(300).min(3600).saturating_sub(60);
        let access = Access {
            token: text(&v, "access_token")?.into(),
            until: Instant::now() + Duration::from_secs(seconds),
        };
        Ok((v, access))
    }

    pub async fn finish(&mut self, state: &str, code: &str) -> Result<()> {
        let login = self.login.take().context("Start Google sign-in again.")?;
        ensure!(
            login.started.elapsed() < Duration::from_secs(600) && login.state == state,
            "Sign-in expired or changed. Start again."
        );
        let (doc, access) = self
            .token(&[
                ("grant_type", "authorization_code"),
                ("client_id", &login.client_id),
                ("client_secret", &login.secret),
                ("redirect_uri", &login.redirect),
                ("code_verifier", &login.verifier),
                ("code", code),
            ])
            .await?;
        let grant = text(&doc, "scope")?;
        for scope in login.modes.scopes()? {
            ensure!(
                grant.split_whitespace().any(|s| s == scope
                    || (scope == "email" && s == "https://www.googleapis.com/auth/userinfo.email")),
                "Google did not grant all requested scopes. Reconnect or select fewer services."
            );
        }
        let url = self.endpoint(Url::parse("https://openidconnect.googleapis.com/v1/userinfo")?);
        let user = decode(
            self.http
                .get(url)
                .bearer_auth(&access.token)
                .send()
                .await
                .map_err(|_| anyhow!("Could not confirm the Google account."))?,
        )
        .await?;
        let sub = text(&user, "sub")?;
        ensure!(
            self.state.account.as_ref().is_none_or(|a| a.sub == sub),
            "Sign in with the original Google account."
        );
        let mut next = self.state.clone();
        next.account = Some(Account { sub: sub.into(), email: text(&user, "email")?.into() });
        next.credentials = Some(Credentials {
            client_id: login.client_id,
            secret: login.secret,
            refresh: text(&doc, "refresh_token")?.into(),
            modes: login.modes,
        });
        self.access = None;
        self.save(next)?;
        self.access = Some(access);
        Ok(())
    }

    pub fn modes(&self) -> Modes {
        self.state.credentials.as_ref().map(|c| c.modes).unwrap_or_default()
    }
    pub fn consent(&self, right: &str) -> Result<()> {
        let modes = self.modes();
        let (service, action) = right.split_once('-').context("Invalid right")?;
        let mode = match service {
            "calendar" => modes.calendar,
            "drive" => modes.drive,
            "sheets" => modes.sheets,
            _ => bail!("Unknown service."),
        };
        ensure!(
            mode == Mode::Write || (action == "read" && mode == Mode::Read),
            "Google connection does not allow {right}. Ask the owner to connect this service."
        );
        Ok(())
    }
    pub fn disconnect(&mut self) -> Result<()> {
        self.access = None;
        self.login = None;
        self.save(State { credentials: None, ..self.state.clone() })
    }
    async fn bearer(&mut self) -> Result<&str> {
        if self.access.as_ref().is_none_or(|a| a.until <= Instant::now()) {
            let c = self.state.credentials.as_ref().context("Connect Google first.")?;
            let (v, a) = self
                .token(&[
                    ("grant_type", "refresh_token"),
                    ("client_id", &c.client_id),
                    ("client_secret", &c.secret),
                    ("refresh_token", &c.refresh),
                ])
                .await?;
            if let Some(rotated) = v["refresh_token"].as_str().filter(|r| !r.is_empty()) {
                let mut next = self.state.clone();
                next.credentials.as_mut().unwrap().refresh = rotated.into();
                self.save(next)?;
            }
            self.access = Some(a);
        }
        Ok(&self.access.as_ref().unwrap().token)
    }

    pub async fn send(&mut self, request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        for retry in [false, true] {
            let req = request.try_clone().context("Request could not be prepared.")?;
            let res = req.bearer_auth(self.bearer().await?).send().await.map_err(|_| {
                anyhow!("Google request interrupted. Check before retrying a write.")
            })?;
            if res.status().as_u16() != 401 || retry {
                return Ok(res);
            }
            self.access = None;
        }
        unreachable!()
    }
}
