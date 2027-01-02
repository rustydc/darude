//! Community-documented Skylight API. Only constructed paths, no redirects,
//! no forwarding of OAuth headers to media storage or response bodies to callers.
use super::*;
use crate::sync::{Row, Rows};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use reqwest::{Method, Url};
use sha2::{Digest, Sha256};

const CALLBACK: &str = "https://ourskylight.com/welcome";
const CLIENT: &str = "skylight-mobile";
const SHAPE: &str =
    "Unexpected Skylight data. Sync stopped without treating missing data as deletions.";
#[derive(Serialize, Deserialize)]
pub struct Token {
    access: String,
    refresh: String,
    device: String,
    expires: u64,
}
pub struct Login {
    state: String,
    verifier: String,
    device: String,
    until: u64,
}

pub fn valid_id(id: &str) -> Result<&str> {
    ensure!(
        !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_digit()),
        "Invalid Skylight ID."
    );
    Ok(id)
}
pub fn label(text: &str) -> Result<&str> {
    let text = text.trim();
    ensure!(
        !text.is_empty() && text.chars().count() <= 500 && !text.chars().any(char::is_control),
        "Use a single line of 1–500 characters."
    );
    Ok(text)
}
fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().filter(|s| !s.is_empty()).context(SHAPE)
}
fn complete(v: &Value) -> Result<()> {
    for path in ["/links/next", "/meta/next_page_token", "/meta/next_page", "/meta/has_more"] {
        if let Some(n) = v.pointer(path) {
            ensure!(n.is_null() || n == false || n == "", "This result is paginated. Sync paused.");
        }
    }
    Ok(())
}
fn choices(doc: &Value, key: &str) -> Result<Vec<Choice>> {
    complete(doc)?;
    doc["data"]
        .as_array()
        .context(SHAPE)?
        .iter()
        .map(|r| {
            let id = valid_id(field(r, "id")?)?.to_owned();
            let name =
                r["attributes"][key].as_str().filter(|s| !s.is_empty()).unwrap_or(&id).to_owned();
            Ok(Choice { id, name })
        })
        .collect()
}

fn decode_list(doc: &Value, id: &str) -> Result<Rows> {
    complete(doc)?;
    ensure!(doc["data"]["id"] == id && doc["data"]["type"] == "list", SHAPE);
    let refs = doc
        .pointer("/data/relationships/list_items/data")
        .map(|v| v.as_array().context(SHAPE))
        .transpose()?;
    let empty = vec![];
    let items = match doc.get("included") {
        Some(rows) => rows.as_array().context(SHAPE)?,
        None if refs.is_some_and(Vec::is_empty) => &empty,
        _ => bail!(SHAPE),
    };
    let mut rows = Rows::new();
    for item in items {
        ensure!(item["type"] == "list_item", SHAPE);
        let id = valid_id(field(item, "id")?)?.to_owned();
        let a = &item["attributes"];
        let text = label(field(a, "label")?)?.to_owned();
        let checked = match field(a, "status")? {
            "pending" => false,
            "completed" => true,
            _ => bail!(SHAPE),
        };
        ensure!(rows.insert(id, Row { text, checked }).is_none(), SHAPE);
    }
    if let Some(refs) = refs {
        let ids: std::collections::BTreeSet<_> =
            refs.iter().filter_map(|r| r["id"].as_str()).collect();
        ensure!(
            refs.len() == rows.len() && ids.into_iter().eq(rows.keys().map(String::as_str)),
            SHAPE
        );
    }
    ensure!(rows.len() <= 2000, "Skylight list is too large for Jot.");
    Ok(rows)
}

async fn response(mut res: reqwest::Response) -> Result<Value> {
    let status = res.status();
    ensure!(
        status.is_success(),
        "Skylight returned HTTP {}. Check your connection and access.",
        status.as_u16()
    );
    let mut data = Vec::new();
    while let Some(chunk) =
        res.chunk().await.map_err(|_| anyhow!("Incomplete Skylight response."))?
    {
        ensure!(data.len() + chunk.len() <= 8 * 1024 * 1024, "Skylight response is too large.");
        data.extend_from_slice(&chunk);
    }
    if data.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&data).map_err(|_| anyhow!(SHAPE))
}

fn callback(url: &str, login: &Login) -> Result<String> {
    let url = Url::parse(url.trim()).context("Paste the full Skylight welcome URL.")?;
    ensure!(
        url.origin() == Url::parse(CALLBACK)?.origin()
            && url.path().trim_end_matches('/') == "/welcome"
            && login.until >= now(),
        "Invalid or expired welcome link. Start sign-in again."
    );
    let query =
        |name: &str| url.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned());
    ensure!(
        query("state").as_ref() == Some(&login.state),
        "Sign-in did not match this request. Start again."
    );
    query("code").filter(|c| !c.is_empty()).context("No authorization code in the welcome link.")
}

impl Bridge {
    fn origin(&self) -> &str {
        #[cfg(test)]
        {
            &self.origin
        }
        #[cfg(not(test))]
        {
            HOST
        }
    }
    pub fn begin(&mut self) -> Result<String> {
        let verifier = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let state = Uuid::new_v4().simple().to_string();
        let device = Uuid::new_v4().simple().to_string();
        let mut url = Url::parse(&format!("{HOST}/oauth/authorize"))?;
        url.query_pairs_mut().extend_pairs([
            ("client_id", CLIENT),
            ("response_type", "code"),
            ("scope", "everything"),
            ("redirect_uri", CALLBACK),
            ("code_challenge", &URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier))),
            ("code_challenge_method", "S256"),
            ("prompt", "login"),
            ("state", &state),
        ]);
        self.login = Some(Login { verifier, state, device, until: now() + 600 });
        Ok(url.into())
    }

    async fn token(
        &self,
        device: &str,
        grant: &[(&str, &str)],
        old: Option<&str>,
    ) -> Result<Token> {
        let mut form = vec![
            ("client_id", CLIENT),
            ("scope", "everything"),
            ("platform", "web"),
            ("app_version", "unknown"),
            ("hardware", "3"),
            ("skylight_api_client_device_fingerprint", device),
            ("skylight_api_client_device_name", "Darude"),
        ];
        form.extend_from_slice(grant);
        let res = self
            .http
            .post(format!("{}/oauth/token", self.origin()))
            .form(&form)
            .header("Skylight-Api-Version", "2026-05-01")
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|_| anyhow!("Cannot reach Skylight. Check your egress grant."))?;
        ensure!(res.status().is_success(), "Skylight sign-in failed. Reconnect your account.");
        let doc = response(res).await?;
        let refresh = doc["refresh_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or(old)
            .context("No refresh token. Reconnect Skylight.")?;
        Ok(Token {
            access: field(&doc, "access_token")?.into(),
            refresh: refresh.into(),
            device: device.into(),
            expires: now() + doc["expires_in"].as_u64().unwrap_or(3600).min(31_536_000),
        })
    }

    pub async fn finish(&mut self, url: &str) -> Result<()> {
        let login = self.login.take().context("Start sign-in again.")?;
        let code = callback(url, &login)?;
        let token = self
            .token(
                &login.device,
                &[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("code_verifier", &login.verifier),
                    ("redirect_uri", CALLBACK),
                    ("source", "js-mobile"),
                    ("skylight_api_client_device_os_version", "unknown"),
                ],
                None,
            )
            .await?;
        let old = self.state.auth.replace(token);
        if let Some(frame) = self.state.frame.as_ref().map(|f| f.id.clone()) {
            if !self.frames().await.is_ok_and(|v| v.iter().any(|x| x.id == frame)) {
                self.state.auth = old;
                self.save()?;
                bail!("This sign-in could not access the original frame.");
            }
        }
        self.save()
    }

    async fn refresh(&mut self) -> Result<()> {
        let old = self.state.auth.as_ref().context("Connect Skylight first.")?;
        let token = self
            .token(
                &old.device,
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &old.refresh),
                    ("source", "web"),
                    ("skylight_api_client_device_os_version", "10"),
                ],
                Some(&old.refresh),
            )
            .await?;
        self.state.auth = Some(token);
        // Rotation invalidates the previous token immediately.
        self.save()
    }

    async fn request(&mut self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        self.healthy()?;
        if self.state.auth.as_ref().context("Connect Skylight first.")?.expires <= now() + 60 {
            self.refresh().await?;
        }
        for attempt in 0..2 {
            let mut req = self
                .http
                .request(method.clone(), format!("{}/api/{path}", self.origin()))
                .header("Skylight-Api-Version", "2026-05-01")
                .header("Accept", "application/json")
                .bearer_auth(&self.state.auth.as_ref().unwrap().access);
            if let Some(v) = &body {
                req = req.json(v);
            }
            let res = req
                .send()
                .await
                .map_err(|_| anyhow!("Skylight request interrupted. Check network access."))?;
            if res.status().as_u16() != 401 {
                return response(res).await;
            }
            if attempt == 0 {
                self.refresh().await?;
            }
        }
        bail!("Skylight session expired. Reconnect your account.")
    }

    pub async fn frames(&mut self) -> Result<Vec<Choice>> {
        choices(&self.request(Method::GET, "frames", None).await?, "household_name")
    }
    pub async fn get(&mut self, resource: &str) -> Result<Value> {
        self.request(Method::GET, &format!("frames/{}/{resource}", self.frame()?), None).await
    }
    pub async fn post(&mut self, resource: &str, data: Value) -> Result<Value> {
        self.request(Method::POST, &format!("frames/{}/{resource}", self.frame()?), Some(data))
            .await
    }
    pub async fn put(&mut self, resource: &str, data: Value) -> Result<()> {
        self.request(Method::PUT, &format!("frames/{}/{resource}", self.frame()?), Some(data))
            .await?;
        Ok(())
    }
    pub async fn lists(&mut self) -> Result<Vec<Choice>> {
        choices(&self.get("lists").await?, "label")
    }
    pub async fn items(&mut self) -> Result<Rows> {
        let id = self.list()?.to_owned();
        decode_list(&self.get(&format!("lists/{id}?include=list_items")).await?, &id)
    }
    pub async fn append(&mut self, text: &str) -> Result<String> {
        let res = self
            .post(&format!("lists/{}/list_items", self.list()?), json!({"label":label(text)?}))
            .await?;
        ensure!(res["data"]["type"] == "list_item", SHAPE);
        Ok(valid_id(field(&res["data"], "id")?)?.into())
    }
    pub async fn change(&mut self, id: &str, from: &Row, to: Option<&Row>) -> Result<()> {
        ensure!(self.items().await?.get(id) == Some(from), "Skylight item changed. Review again.");
        let path = format!("lists/{}/list_items/{}", self.list()?, valid_id(id)?);
        if let Some(to) = to {
            let mut patch = json!({});
            if to.text != from.text {
                patch["label"] = json!(label(&to.text)?);
            }
            if to.checked != from.checked {
                patch["status"] = json!(if to.checked { "completed" } else { "pending" });
            }
            self.put(&path, patch).await?;
        } else {
            self.request(Method::DELETE, &format!("frames/{}/{path}", self.frame()?), None).await?;
        }
        ensure!(
            self.items().await?.get(id) == to,
            "Skylight did not confirm this change. Review the list."
        );
        Ok(())
    }
    pub async fn send_photo(&mut self, bytes: &[u8], caption: &str) -> Result<()> {
        let frame = self.frame()?.to_owned();
        ensure!(
            bytes.len() <= 8 * 1024 * 1024 && caption.chars().count() <= 500,
            "Photo or caption too large."
        );
        let ext = if bytes.starts_with(&[255, 216, 255]) {
            "jpg"
        } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            "png"
        } else {
            bail!("Supply a JPEG or PNG.")
        };
        let result = self
            .request(
                Method::POST,
                "upload_url",
                Some(json!({"ext":ext,"frame_ids":[frame],"caption":caption})),
            )
            .await?;
        let url = upload_destination(field(&result["data"], "url")?)?;
        // Separate request: never send the account bearer token to S3.
        let res = self
            .http
            .put(url)
            .header("Content-Type", if ext == "jpg" { "image/jpeg" } else { "image/png" })
            .body(bytes.to_vec())
            .send()
            .await
            .map_err(|_| anyhow!("Photo upload interrupted."))?;
        ensure!(res.status().is_success(), "Photo upload failed. Check the frame before retrying.");
        Ok(())
    }
}

fn upload_destination(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).context("Invalid upload destination.")?;
    let host = url.host_str().unwrap_or_default();
    ensure!(
        url.scheme() == "https"
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && [".s3.amazonaws.com", ".s3.us-east-1.amazonaws.com", ".s3.us-west-2.amazonaws.com"]
                .iter()
                .any(|suffix| host.ends_with(suffix)),
        "Unsupported Skylight upload host."
    );
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_items_and_partial_pages_never_mean_delete() {
        let item =
            json!({"id":"5","type":"list_item","attributes":{"label":"Bread","status":"pending"}});
        let mut doc = json!({"data":{"type":"list","id":"7","relationships":{"list_items":{"data":[{"id":"5"}]}}},"included":[item]});
        assert_eq!(decode_list(&doc, "7").unwrap()["5"].text, "Bread");
        assert!(decode_list(&doc, "8").is_err());
        for value in [
            json!([]),
            json!([item, item]),
            json!([{"type":"list_item","id":"5","attributes":{"label":"x","status":"unknown"}}]),
            Value::Null,
        ] {
            let mut bad = doc.clone();
            bad["included"] = value;
            assert!(decode_list(&bad, "7").is_err());
        }
        doc["links"] = json!({"next":"page2"});
        assert!(decode_list(&doc, "7").is_err());
        assert!(decode_list(&json!({"data":{"id":"7","type":"list"}}), "7").is_err());
    }
    #[test]
    fn oauth_redirect_requires_the_right_origin_state_and_deadline() {
        let mut login = Login {
            state: "abc".into(),
            verifier: "v".into(),
            device: "d".into(),
            until: now() + 60,
        };
        let good = format!("{CALLBACK}?code=test&state=abc");
        assert_eq!(callback(&good, &login).unwrap(), "test");
        for bad in [
            good.replace("abc", "other"),
            good.replace("ourskylight.com", "ourskylight.com.example.org"),
            good.replace("welcome", "elsewhere"),
        ] {
            assert!(callback(&bad, &login).is_err());
        }
        login.until = 0;
        assert!(callback(&good, &login).is_err());
    }
    #[test]
    fn photo_destinations_and_ids_are_restricted() {
        assert!(upload_destination("https://bucket.s3.us-east-1.amazonaws.com/up?signature=foo")
            .is_ok());
        for uri in [
            "https://localhost/",
            "http://bucket.s3.amazonaws.com/",
            "https://bucket.s3.amazonaws.com.evil.example/",
            "https://a:b@bucket.s3.amazonaws.com/",
        ] {
            assert!(upload_destination(uri).is_err());
        }
        for bad in ["../1", "", "5?other=4", "23/4"] {
            assert!(valid_id(bad).is_err());
        }
    }
}
