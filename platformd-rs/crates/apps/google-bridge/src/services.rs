use super::*;
use auth::decode;
use base64::{engine::general_purpose::STANDARD, Engine};
use schema::{Api, Operation};

const FOLDER: &str = "application/vnd.google-apps.folder";
const FILE_FIELDS: &str = "id,name,mimeType,modifiedTime,size,webViewLink";
const EVENT_FIELDS: &str =
    "id,etag,status,summary,description,start,end,location,htmlLink,updated,recurringEventId";

fn strval<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}
fn required<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    let s = strval(v, key);
    ensure!(!s.trim().is_empty(), "Missing {key}.");
    Ok(s)
}
fn id(s: &str) -> Result<&str> {
    ensure!(
        !s.is_empty()
            && s.len() <= 512
            && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'),
        "Invalid resource ID."
    );
    Ok(s)
}
fn page_size(v: &Value, key: &str) -> Result<String> {
    let n = v[key].as_i64().unwrap_or_default();
    ensure!((0..=100).contains(&n), "Choose a page size up to 100.");
    Ok(if n == 0 { 50 } else { n }.to_string())
}
fn page(args: &Value, query: &mut Vec<(String, String)>) {
    if let Some(token) = args["pageToken"].as_str().filter(|s| !s.is_empty()) {
        query.push(("pageToken".into(), token.into()));
    }
}

impl Bridge {
    fn request(
        &self,
        api: &Api,
        method: &str,
        ids: &[(&str, &str)],
        upload: bool,
    ) -> Result<reqwest::RequestBuilder> {
        let (verb, url) = api.route(method, ids, upload)?;
        Ok(self.http.request(verb, self.endpoint(url)))
    }

    pub async fn calendars(&mut self) -> Result<Value> {
        self.consent("calendar-read")?;
        let mut list = vec![];
        let mut token = String::new();
        for _ in 0..10 {
            let mut req =
                self.request(&self.apis[0], "calendar.calendarList.list", &[], false)?.query(&[
                    ("maxResults", "250"),
                    ("minAccessRole", "reader"),
                    ("fields", "nextPageToken,items(id,summary,accessRole)"),
                ]);
            if !token.is_empty() {
                req = req.query(&[("pageToken", &token)]);
            }
            let v = decode(self.send(req).await?).await?;
            if let Some(items) = v["items"].as_array() {
                list.extend(items.iter().cloned());
            }
            token = strval(&v, "nextPageToken").into();
            if token.is_empty() {
                return Ok(json!(list));
            }
        }
        bail!("Too many calendars.")
    }

    pub async fn pin(&mut self, service: &str, resource: &str) -> Result<()> {
        let mut next = self.state.clone();
        match service {
            "calendar" => {
                ensure!(next.calendar.is_none(), "Calendar is already selected.");
                let calendars = self.calendars().await?;
                let c = calendars
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|i| i["id"] == resource)
                    .context("Calendar not found.")?;
                next.calendar = Some(Resource {
                    id: required(c, "id")?.into(),
                    name: required(c, "summary")?.into(),
                });
            }
            "drive" => {
                self.consent("drive-read")?;
                ensure!(next.drive.is_none(), "Folder is already selected.");
                let f = self.file_info(&self.apis[1].clone(), id(resource)?).await?;
                ensure!(
                    f["mimeType"] == FOLDER && f["trashed"] == false,
                    "Select an active folder."
                );
                next.drive = Some(Resource {
                    id: id(required(&f, "id")?)?.into(),
                    name: required(&f, "name")?.into(),
                });
            }
            "sheets" => {
                self.consent("sheets-read")?;
                ensure!(next.sheets.is_none(), "Spreadsheet is already selected.");
                let req = self
                    .request(
                        &self.apis[2],
                        "sheets.spreadsheets.get",
                        &[("spreadsheetId", id(resource)?)],
                        false,
                    )?
                    .query(&[("fields", "spreadsheetId,properties(title)")]);
                let doc = decode(self.send(req).await?).await?;
                ensure!(doc["spreadsheetId"] == resource, "Unexpected spreadsheet.");
                next.sheets = Some(Resource {
                    id: resource.into(),
                    name: required(&doc["properties"], "title")?.into(),
                });
            }
            _ => bail!("Unknown service."),
        }
        self.save(next)
    }

    pub async fn call(&mut self, api: &Api, op: Operation, v: &Value) -> Result<Value> {
        self.consent(op.right)?;
        match api.key {
            "google.calendar.v1" => self.calendar(api, op, v).await,
            "google.drive.v1" => self.drive(api, op, v).await,
            "google.sheets.v1" => self.sheets(api, op, v).await,
            _ => bail!("Unknown API."),
        }
    }

    async fn calendar(&mut self, api: &Api, op: Operation, v: &Value) -> Result<Value> {
        let calendar = self.state.calendar.as_ref().context("Select a calendar first.")?.id.clone();
        let ids = [("calendarId", calendar.as_str()), ("eventId", strval(v, "eventId"))];
        let mut req = self.request(api, op.remote, &ids, false)?;
        if matches!(op.name, "listEvents" | "changes") {
            let mut query = vec![(
                "fields".into(),
                format!("items({EVENT_FIELDS}),nextSyncToken,nextPageToken"),
            )];
            page(v, &mut query);
            if op.name == "listEvents" {
                let min = required(v, "timeMin")?;
                let max = required(v, "timeMax")?;
                ensure!(
                    chrono::DateTime::parse_from_rfc3339(min)?
                        < chrono::DateTime::parse_from_rfc3339(max)?,
                    "End must follow start."
                );
                query.extend([
                    ("timeMin".into(), min.into()),
                    ("timeMax".into(), max.into()),
                    ("singleEvents".into(), "true".into()),
                    ("orderBy".into(), "startTime".into()),
                    ("maxResults".into(), page_size(v, "maxResults")?),
                ]);
                if !strval(v, "q").is_empty() {
                    query.push(("q".into(), strval(v, "q").into()));
                }
            } else {
                query.extend([
                    ("showDeleted".into(), "true".into()),
                    ("maxResults".into(), "100".into()),
                ]);
                if !strval(v, "syncToken").is_empty() {
                    query.push(("syncToken".into(), strval(v, "syncToken").into()));
                }
            }
            return decode(self.send(req.query(&query)).await?).await;
        }
        if matches!(op.name, "updateEvent" | "deleteEvent") {
            let etag = required(v, "etag")?;
            let read=self.request(api,"calendar.events.get",&ids,false)?
                .query(&[("fields","etag,attendees,attendeesOmitted,recurrence,recurringEventId,eventType,organizer(self)")]);
            let before = decode(self.send(read).await?).await?;
            ensure!(before["etag"] == etag, "Event changed. Read it again.");
            ensure!(
                before["attendees"].as_array().is_none_or(Vec::is_empty)
                    && before["attendeesOmitted"] != true
                    && before["recurrence"].is_null()
                    && before["recurringEventId"].is_null()
                    && before["organizer"]["self"] == true
                    && before["eventType"] == "default",
                "Only simple, locally organized events without guests may be changed."
            );
            req = req.header("If-Match", etag);
        }
        if op.name == "deleteEvent" {
            auth::bytes(self.send(req).await?).await?;
            return Ok(json!({"deleted":true}));
        }
        if matches!(op.name, "updateEvent" | "createEvent") {
            req = req.json(&event_body(v)?);
        }
        let event = decode(self.send(req.query(&[("fields", EVENT_FIELDS)])).await?).await?;
        Ok(json!({"event":event}))
    }

    async fn file_info(&mut self, api: &Api, file: &str) -> Result<Value> {
        let req = self.request(api, "drive.files.get", &[("fileId", file)], false)?.query(&[
            ("supportsAllDrives", "true"),
            ("fields", "id,name,mimeType,parents,trashed,size,version"),
        ]);
        decode(self.send(req).await?).await
    }
    async fn drive(&mut self, api: &Api, op: Operation, v: &Value) -> Result<Value> {
        let folder = self.state.drive.as_ref().context("Select a Drive folder first.")?.id.clone();
        id(&folder)?;
        match op.name {
            "listFiles" => {
                let mut q = vec![
                    ("q".into(), format!("'{folder}' in parents and trashed=false")),
                    (
                        "fields".into(),
                        format!("nextPageToken,incompleteSearch,files({FILE_FIELDS})"),
                    ),
                    ("supportsAllDrives".into(), "true".into()),
                    ("includeItemsFromAllDrives".into(), "true".into()),
                    ("pageSize".into(), page_size(v, "pageSize")?),
                ];
                page(v, &mut q);
                let req = self.request(api, op.remote, &[], false)?.query(&q);
                let files = decode(self.send(req).await?).await?;
                ensure!(
                    files["incompleteSearch"] != true,
                    "Google returned an incomplete folder listing."
                );
                Ok(files)
            }
            "readFile" => {
                let file = id(required(v, "fileId")?)?;
                // A caller with an arbitrary Drive ID must not learn whether
                // the account can see the same file outside the bound folder.
                let info = self
                    .file_info(api, file)
                    .await
                    .map_err(|_| anyhow!("File unavailable in this folder."))?;
                check_file(&info, &folder, file)?;
                let req = self
                    .request(api, op.remote, &[("fileId", file)], false)?
                    .query(&[("alt", "media"), ("supportsAllDrives", "true")]);
                let data = auth::bytes(self.send(req).await?).await?;
                let after = self.file_info(api, file).await?;
                check_file(&after, &folder, file)?;
                ensure!(
                    required(&info, "version")? == required(&after, "version")?,
                    "File changed. Try again."
                );
                Ok(json!({"data":STANDARD.encode(data)}))
            }
            "createFile" => {
                let name = required(v, "name")?;
                let mime = required(v, "mimeType")?;
                ensure!(
                    name.len() <= 255 && !name.contains('/') && !name.chars().any(char::is_control),
                    "Invalid filename."
                );
                ensure!(
                    mime.len() < 128
                        && mime.contains('/')
                        && !mime.to_ascii_lowercase().contains("google-apps")
                        && mime.bytes().all(|c| c.is_ascii_alphanumeric() || b"/-+._".contains(&c)),
                    "Use a regular file MIME type."
                );
                let data = STANDARD.decode(strval(v, "data")).context("Invalid file data.")?;
                ensure!(data.len() <= LIMIT, "File exceeds 8 MiB.");
                let boundary = Uuid::new_v4().simple().to_string();
                let meta = json!({"name":name,"parents":[folder],"mimeType":mime});
                let mut body=format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{meta}\r\n--{boundary}\r\nContent-Type: {mime}\r\n\r\n").into_bytes();
                body.extend(data);
                body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
                let req = self
                    .request(api, op.remote, &[], true)?
                    .query(&[
                        ("uploadType", "multipart"),
                        ("supportsAllDrives", "true"),
                        ("fields", FILE_FIELDS),
                    ])
                    .header("Content-Type", format!("multipart/related; boundary={boundary}"))
                    .body(body);
                Ok(json!({"file":decode(self.send(req).await?).await?}))
            }
            _ => bail!("Unknown Drive operation."),
        }
    }

    async fn sheets(&mut self, api: &Api, op: Operation, v: &Value) -> Result<Value> {
        let sheet = self.state.sheets.as_ref().context("Select a spreadsheet first.")?;
        let range = required(v, "range")?;
        ensure!(range.len() <= 512, "Range is too long.");
        let mut req =
            self.request(api, op.remote, &[("spreadsheetId", &sheet.id), ("range", range)], false)?;
        if op.name == "readRange" {
            let doc = decode(
                self.send(req.query(&[
                    ("majorDimension", "ROWS"),
                    ("valueRenderOption", "FORMATTED_VALUE"),
                ]))
                .await?,
            )
            .await?;
            let rows = doc["values"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|r| {
                    let cells = r
                        .as_array()
                        .context("Invalid row.")?
                        .iter()
                        .map(|c| match c {
                            Value::String(s) => s.clone(),
                            Value::Null => String::new(),
                            other => other.to_string(),
                        })
                        .collect::<Vec<_>>();
                    Ok(json!({"cells":cells}))
                })
                .collect::<Result<Vec<_>>>()?;
            return Ok(json!({"rows":rows,"range":doc["range"]}));
        }
        let values = sheet_rows(v)?;
        req = req
            .query(&[("valueInputOption", "RAW")])
            .json(&json!({"majorDimension":"ROWS","values":values}));
        if op.name == "appendRows" {
            req = req.query(&[("insertDataOption", "INSERT_ROWS")]);
        }
        decode(self.send(req).await?).await
    }
}

fn sheet_rows(v: &Value) -> Result<Vec<&Value>> {
    let rows = v["rows"].as_array().context("Supply rows.")?;
    let mut cells = 0;
    let mut values = vec![];
    for row in rows {
        let cols = row["cells"].as_array().context("Supply cells.")?;
        ensure!(
            !cols.is_empty() && cols.iter().all(Value::is_string),
            "Supply literal cell strings."
        );
        cells += cols.len();
        values.push(&row["cells"]);
    }
    ensure!(
        (1..=10000).contains(&cells) && v.to_string().len() <= 2 * 1024 * 1024,
        "Write 1–10000 cells up to 2 MiB."
    );
    Ok(values)
}
fn check_file(info: &Value, folder: &str, file: &str) -> Result<()> {
    ensure!(
        info["id"] == file
            && info["trashed"] == false
            && info["parents"]
                .as_array()
                .is_some_and(|parents| parents.iter().any(|p| p == folder)),
        "File unavailable in this folder."
    );
    ensure!(
        !required(info, "mimeType")?.starts_with("application/vnd.google-apps."),
        "Choose a regular file."
    );
    ensure!(required(info, "size")?.parse::<usize>()? <= LIMIT, "File exceeds 8 MiB.");
    Ok(())
}
fn event_body(v: &Value) -> Result<Value> {
    let summary = required(v, "summary")?;
    let mut body = json!({"summary":summary,"location":strval(v,"location"),"description":strval(v,"description")});
    let all_day = !strval(&v["start"], "date").is_empty();
    let mut times = vec![];
    for key in ["start", "end"] {
        let part = &v[key];
        if all_day {
            ensure!(strval(part, "dateTime").is_empty(), "Choose date or dateTime.");
            let day = chrono::NaiveDate::parse_from_str(required(part, "date")?, "%Y-%m-%d")?;
            times.push(day.and_time(chrono::NaiveTime::MIN).and_utc().timestamp_millis());
            body[key] = json!({"date":day.to_string()});
        } else {
            ensure!(strval(part, "date").is_empty(), "Choose matching time formats.");
            let time = chrono::DateTime::parse_from_rfc3339(required(part, "dateTime")?)?;
            times.push(time.timestamp_millis());
            body[key] = json!({"dateTime":time.to_rfc3339()});
            if let Some(tz) = part["timeZone"].as_str().filter(|s| !s.is_empty()) {
                body[key]["timeZone"] = json!(tz.parse::<chrono_tz::Tz>()?.name());
            }
        }
    }
    ensure!(times[1] > times[0], "End must follow start.");
    Ok(body)
}
