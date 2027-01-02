//! A small, reviewed projection of pinned Google Discovery documents. New
//! upstream methods and fields cannot appear in a previously granted API.
use super::*;
use darude_runtime::introspect::SchemaCache;
use darude_schema_gen::{interface, record_id, Fields, Method, Record, Type};

#[derive(Clone, Copy)]
pub struct Operation {
    ordinal: u16,
    pub name: &'static str,
    pub remote: &'static str,
    pub right: &'static str,
    params: &'static str,
    results: &'static str,
    doc: &'static str,
}
macro_rules! op {
    ($ordinal:literal,$name:literal,$remote:literal,$right:literal,$params:literal,$results:literal,$doc:literal) => {
        Operation {
            ordinal: $ordinal,
            name: $name,
            remote: $remote,
            right: $right,
            params: $params,
            results: $results,
            doc: $doc,
        }
    };
}

// Bare params come from the Discovery operation. Dotted params come from
// message fields. Alias types for media, headers and spreadsheet rows are local.
const CALENDAR:&[Operation]=&[
    op!(0,"listEvents","calendar.events.list","calendar-read","timeMin timeMax pageToken maxResults q","items nextPageToken",
        "List occurrences on the selected calendar between two RFC3339 instants. Optional q, pageToken and maxResults (1–100)."),
    op!(1,"getEvent","calendar.events.get","calendar-read","eventId","event:Event","Read one event on the selected calendar."),
    op!(2,"createEvent","calendar.events.insert","calendar-create","Event.summary Event.start Event.end Event.location Event.description","event:Event",
        "Create one event. Use start and end with dateTime (RFC3339) or date (YYYY-MM-DD, end exclusive). No invitations."),
    op!(3,"updateEvent","calendar.events.patch","calendar-edit","eventId Event.etag Event.summary Event.start Event.end Event.location Event.description","event:Event",
        "Replace summary, dates, location and description of a single event. Supply current etag and all values. No recurring events or invitations."),
    op!(4,"deleteEvent","calendar.events.delete","calendar-edit","eventId Event.etag","deleted:Bool",
        "Delete a single event by ID and current etag. No recurring events or invitations."),
    op!(5,"changes","calendar.events.list","calendar-read","syncToken pageToken","items nextPageToken nextSyncToken",
        "Read one page of changes including deletions. Start with empty tokens. Keep the same syncToken through all pages, then save nextSyncToken."),
];
const DRIVE:&[Operation]=&[
    op!(0,"listFiles","drive.files.list","drive-read","pageToken pageSize","files nextPageToken","List direct children in the selected folder. Page size up to 100."),
    op!(1,"readFile","drive.files.get","drive-read","fileId","data:Data","Read one regular file up to 8 MiB directly in the selected folder. No shortcuts, nested folders or Google native documents."),
    op!(2,"createFile","drive.files.create","drive-create","File.name File.mimeType data:Data","file:File","Upload a new file up to 8 MiB to the selected folder. No overwrite or sharing changes."),
];
const SHEETS:&[Operation]=&[
    op!(0,"readRange","sheets.spreadsheets.values.get","sheets-read","range","range rows:Rows","Read an A1 range in the selected spreadsheet. Returns formatted cell strings grouped into rows."),
    op!(1,"writeRange","sheets.spreadsheets.values.update","sheets-edit","range rows:Rows","updatedRange updatedCells","Write literal cell strings to an A1 range in the selected spreadsheet. Each row has a cells list. No formula evaluation."),
    op!(2,"appendRows","sheets.spreadsheets.values.append","sheets-edit","range rows:Rows","updates","Append rows of literal cell strings to a table at the A1 range. Each row has a cells list."),
];

pub struct Api {
    pub key: &'static str,
    pub id: u64,
    pub bytes: Vec<u8>,
    pub ops: &'static [Operation],
    pub cache: SchemaCache,
    doc: Value,
}

pub fn all() -> Result<Vec<Rc<Api>>> {
    Ok(vec![
        Api::load("google.calendar.v1",include_str!("../discovery/calendar.v3.json"),CALENDAR,
            &[("Event","id etag status summary description start end location htmlLink updated recurringEventId"),("EventDateTime","date dateTime timeZone")])?,
        Api::load("google.drive.v1",include_str!("../discovery/drive.v3.json"),DRIVE,
            &[("File","id name mimeType modifiedTime size webViewLink")])?,
        Api::load("google.sheets.v1",include_str!("../discovery/sheets.v4.json"),SHEETS,
            &[("UpdateValuesResponse","updatedRange updatedRows updatedColumns updatedCells")])?,
    ])
}

fn field(key: &str, v: &Value) -> Result<Type> {
    if let Some(name) = v["$ref"].as_str() {
        return Ok(Type::Record(record_id(key, name)));
    }
    Ok(match v["type"].as_str() {
        Some("string") => Type::Text,
        Some("integer") => Type::Int64,
        Some("number") => Type::Float64,
        Some("boolean") => Type::Bool,
        Some("array") => field(key, &v["items"])?.list(),
        _ => bail!("Missing or unsupported Discovery field in {key}"),
    })
}

fn fields(key: &str, doc: &Value, source: &Value, spec: &str) -> Result<Fields> {
    spec.split_whitespace()
        .map(|f| {
            if let Some((name, ty)) = f.split_once(':') {
                return Ok((
                    name.into(),
                    match ty {
                        "Bool" => Type::Bool,
                        "Data" => Type::Data,
                        "Rows" => Type::Record(record_id(key, "Row")).list(),
                        name => Type::Record(record_id(key, name)),
                    },
                ));
            }
            let (name, node) = match f.split_once('.') {
                Some((record, name)) => (name, &doc["schemas"][record]["properties"][name]),
                None => (f, &source[f]),
            };
            Ok((name.into(), field(key, node).with_context(|| format!("Invalid {f}"))?))
        })
        .collect()
}

impl Api {
    fn load(
        key: &'static str,
        json: &str,
        ops: &'static [Operation],
        shapes: &[(&str, &str)],
    ) -> Result<Rc<Self>> {
        let doc: Value = serde_json::from_str(json)?;
        let mut records = vec![];
        for &(name, shape) in shapes {
            let props = &doc["schemas"][name]["properties"];
            records.push(Record { name: name.into(), fields: fields(key, &doc, props, shape)? });
        }
        if key == "google.sheets.v1" {
            records.push(Record {
                name: "Row".into(),
                fields: vec![("cells".into(), Type::Text.list())],
            });
        }
        let mut methods = vec![];
        for op in ops {
            let remote = &doc["methods"][op.remote];
            ensure!(remote.is_object(), "Missing Discovery method");
            let result = remote["response"]["$ref"].as_str().unwrap_or("");
            methods.push(Method {
                ordinal: op.ordinal,
                name: op.name.into(),
                doc: format!("{} Requires {}.", op.doc, op.right),
                params: fields(key, &doc, &remote["parameters"], op.params)?,
                results: fields(key, &doc, &doc["schemas"][result]["properties"], op.results)?,
            });
        }
        let (id, bytes) = interface(key, &methods, &records)?;
        let cache = SchemaCache::new();
        cache.load(&bytes)?;
        Ok(Rc::new(Self { key, id, bytes, ops, cache, doc }))
    }

    /// Only pinned endpoints and explicitly supplied, individually encoded path segments.
    pub fn route(
        &self,
        method: &str,
        ids: &[(&str, &str)],
        upload: bool,
    ) -> Result<(reqwest::Method, Url)> {
        let m = &self.doc["methods"][method];
        let verb = reqwest::Method::from_bytes(
            m["httpMethod"].as_str().context("Unknown method")?.as_bytes(),
        )?;
        let base = Url::parse(self.doc["rootUrl"].as_str().context("Discovery origin")?)?;
        ensure!(
            base.scheme() == "https"
                && matches!(base.host_str(), Some("www.googleapis.com" | "sheets.googleapis.com")),
            "Unexpected Google origin"
        );
        let mut url = if upload {
            base.join(m["upload"].as_str().context("No upload path")?)?
        } else {
            base.join(self.doc["servicePath"].as_str().context("Discovery service path")?)?
        };
        if !upload {
            let mut segments = url.path_segments_mut().map_err(|_| anyhow!("Invalid path"))?;
            segments.pop_if_empty();
            for part in m["path"].as_str().context("Discovery path")?.split('/') {
                if let Some((name, tail)) = part.strip_prefix('{').and_then(|s| s.split_once('}')) {
                    let id =
                        ids.iter().find(|(k, _)| *k == name).context("Missing path binding")?.1;
                    ensure!(
                        !matches!(id, "" | "." | "..")
                            && !id.contains(['/', '\\', '%'])
                            && !id.chars().any(char::is_control),
                        "Invalid resource identifier."
                    );
                    segments.push(&format!("{id}{tail}"));
                } else {
                    segments.push(part);
                }
            }
        }
        ensure!(url.origin() == base.origin(), "Unexpected Google origin");
        Ok((verb, url))
    }
}
