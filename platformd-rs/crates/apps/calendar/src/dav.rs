//! Single-collection CalDAV. Clients use the supplied URL directly, with a
//! platform-issued device password. Browsers never supply that credential.
use crate::{
    fail,
    ical::{self, Resource},
    respond,
    store::{valid_id, Store},
    Reply, Shared,
};
use anyhow::{bail, ensure, Context, Result};
use http_body_util::{BodyExt, Limited};
use hyper::{body::Incoming, HeaderMap, Request, StatusCode as Code};
use roxmltree::{Document, ParsingOptions};
use rrule::Tz;
use std::collections::BTreeSet;

pub const ROOT: &str = "/_darude/client/";
const PRINCIPAL: &str = "/_darude/client/user/";
const HOME: &str = "/_darude/client/home/";
const CAL: &str = "/_darude/client/home/calendar/";
pub const ICS: &str = "text/calendar; charset=utf-8";

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\r', "&#13;")
}
fn item(path: &str) -> Option<&str> {
    path.strip_prefix(CAL)?.strip_suffix(".ics").filter(|s| valid_id(s))
}
fn tag(r: &Resource) -> String {
    format!("\"{}\"", r.etag)
}
fn properties(
    path: &str,
    resource: Option<&Resource>,
    edit: bool,
    revision: u64,
    props: &[(String, String)],
) -> String {
    let mut ok = String::new();
    let mut missing = String::new();
    for (ns, name) in props {
        const CALDAV: &str = "urn:ietf:params:xml:ns:caldav";
        let value = match (ns.as_str(), name.as_str()) {
            ("DAV:", "resourcetype") => {
                let kind = match path {
                    PRINCIPAL => "<D:collection/><D:principal/>",
                    CAL => "<D:collection/><C:calendar/>",
                    _ if resource.is_some() => "",
                    _ => "<D:collection/>",
                };
                Some(kind.to_string())
            }
            ("DAV:", "displayname") => Some("Calendar".into()),
            ("DAV:", "current-user-principal" | "principal-URL" | "owner") => {
                Some(format!("<D:href>{PRINCIPAL}</D:href>"))
            }
            ("DAV:", "current-user-privilege-set") => {
                let mut privileges = vec!["read"];
                if edit {
                    privileges.extend(["write", "bind", "unbind"]);
                }
                Some(
                    privileges
                        .into_iter()
                        .map(|name| format!("<D:privilege><D:{name}/></D:privilege>"))
                        .collect(),
                )
            }
            ("DAV:", "supported-report-set") if path == CAL => {
                let reports = ["calendar-query", "calendar-multiget"];
                Some(
                    reports
                        .iter()
                        .map(|r| {
                            let report = format!("<D:report><C:{r}/></D:report>");
                            format!("<D:supported-report>{report}</D:supported-report>")
                        })
                        .collect(),
                )
            }
            (CALDAV, "calendar-home-set") => Some(format!("<D:href>{HOME}</D:href>")),
            (CALDAV, "supported-calendar-component-set") if path == CAL => {
                Some("<C:comp name=\"VEVENT\"/>".into())
            }
            ("http://calendarserver.org/ns/", "getctag") if path == CAL => {
                Some(revision.to_string())
            }
            ("DAV:", "getetag") => resource.map(tag),
            ("DAV:", "getcontenttype") => resource.map(|_| ICS.to_string()),
            ("DAV:", "getcontentlength") => resource.map(|r| r.data.len().to_string()),
            (CALDAV, "calendar-data") => resource.map(|r| xml(&r.data)),
            _ => None,
        };
        let ns = xml(ns);
        if let Some(v) = value {
            ok.push_str(&format!("<{name} xmlns=\"{ns}\">{v}</{name}>"))
        } else {
            missing.push_str(&format!("<{name} xmlns=\"{ns}\"/>"))
        }
    }
    let mut out = format!("<D:response><D:href>{path}</D:href>");
    for (body, status) in [(ok, "200 OK"), (missing, "404 Not Found")] {
        if !body.is_empty() {
            out.push_str(&format!("<D:propstat><D:prop>{body}</D:prop><D:status>HTTP/1.1 {status}</D:status></D:propstat>"))
        }
    }
    out.push_str("</D:response>");
    out
}

fn report(s: &Store, path: &str, body: &str, find: bool, deep: bool, edit: bool) -> Result<String> {
    let doc = Document::parse_with_options(
        if body.trim().is_empty() { "<propfind/>" } else { body },
        ParsingOptions { nodes_limit: 20000, ..Default::default() },
    )?;
    let root = doc.root_element();
    let mut props = vec![];
    if let Some(p) = root.children().find(|n| n.tag_name().name() == "prop") {
        for child in p.children().filter(|n| n.is_element()) {
            let tag = child.tag_name();
            let key = (tag.namespace().unwrap_or("DAV:").to_owned(), tag.name().to_owned());
            ensure!(key.0.len() + key.1.len() <= 256 && props.len() < 64, "Invalid property list.");
            if !props.contains(&key) {
                props.push(key)
            }
        }
    } else {
        for name in
            ["resourcetype", "displayname", "current-user-principal", "getetag", "getcontenttype"]
        {
            props.push(("DAV:".into(), name.into()));
        }
    }
    let mut paths = BTreeSet::new();
    if find {
        paths.insert(path.to_string());
        if deep {
            match path {
                ROOT => {
                    paths.insert(PRINCIPAL.into());
                    paths.insert(HOME.into());
                }
                HOME => {
                    paths.insert(CAL.into());
                }
                CAL => paths.extend(s.files.keys().map(|id| format!("{CAL}{id}.ics"))),
                _ => (),
            }
        }
    } else {
        ensure!(path == CAL, "Report requires a calendar collection.");
        match root.tag_name().name() {
            "calendar-multiget" => {
                for href in root.children().filter(|n| n.tag_name().name() == "href") {
                    let h = href.text().context("Missing href.")?;
                    let i = h.find(CAL).context("Invalid resource path.")?;
                    let id = item(&h[i..]).context("Invalid resource name.")?;
                    paths.insert(format!("{CAL}{id}.ics"));
                }
            }
            "calendar-query" => {
                ensure!(
                    !root.descendants().any(|n| matches!(
                        n.tag_name().name(),
                        "prop-filter" | "expand" | "param-filter"
                    )),
                    "Unsupported calendar filter."
                );
                let range = root.descendants().find(|n| n.tag_name().name() == "time-range");
                let from = ical::moment(
                    range.and_then(|n| n.attribute("start")).unwrap_or("19000101"),
                    Tz::UTC,
                )?;
                let to = ical::moment(
                    range.and_then(|n| n.attribute("end")).unwrap_or("22001231"),
                    Tz::UTC,
                )?;
                ensure!(from < to, "Invalid time range.");
                for (id, r) in &s.files {
                    for event in std::iter::once(&r.master).chain(&r.exceptions) {
                        if range.is_none() || event.intersects(from, to) {
                            paths.insert(format!("{CAL}{id}.ics"));
                            break;
                        }
                    }
                }
            }
            _ => bail!("Unsupported report."),
        }
    }
    let mut out = String::from(
        r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">"#,
    );
    for p in paths {
        let r = item(&p).and_then(|id| s.files.get(id));
        if item(&p).is_some() && r.is_none() {
            out.push_str(&format!("<D:response><D:href>{p}</D:href><D:status>HTTP/1.1 404 Not Found</D:status></D:response>"));
        } else {
            out.push_str(&properties(&p, r.map(AsRef::as_ref), edit, s.revision, &props))
        }
        ensure!(out.len() <= 64 * 1024 * 1024, "Response too large.");
    }
    out.push_str("</D:multistatus>");
    Ok(out)
}

fn allowed(headers: &HeaderMap, name: &str, current: Option<&Resource>) -> bool {
    let Some(header) = headers.get(name) else { return true };
    let Ok(stamps) = header.to_str() else { return false };
    let matches =
        current.is_some_and(|r| stamps.split(',').any(|v| v.trim() == "*" || v.trim() == tag(r)));
    matches == (name == "if-match")
}

fn handle(
    store: &mut Store,
    path: &str,
    method: &str,
    headers: &HeaderMap,
    body: &str,
    edit: bool,
) -> Reply {
    let path = match path.trim_end_matches('/') {
        p if p == ROOT.trim_end_matches('/') => ROOT,
        p if p == PRINCIPAL.trim_end_matches('/') => PRINCIPAL,
        p if p == HOME.trim_end_matches('/') => HOME,
        p if p == CAL.trim_end_matches('/') => CAL,
        _ => path,
    };
    let id = item(path);
    let current = id.and_then(|id| store.files.get(id)).map(AsRef::as_ref);
    if current.is_none()
        && !matches!(path, ROOT | PRINCIPAL | HOME | CAL)
        && !(id.is_some() && method == "PUT")
    {
        return fail(Code::NOT_FOUND, "Unknown calendar resource.");
    }
    if method == "OPTIONS" {
        let mut r = respond(Code::OK, "text/plain", "");
        r.headers_mut().insert(
            "allow",
            if edit {
                "OPTIONS, PROPFIND, REPORT, GET, HEAD, PUT, DELETE"
            } else {
                "OPTIONS, PROPFIND, REPORT, GET, HEAD"
            }
            .parse()
            .unwrap(),
        );
        return r;
    }
    if matches!(method, "REPORT" | "PROPFIND") {
        let deep = headers.get("depth").is_some_and(|v| v != "0");
        return match report(store, path, body, method == "PROPFIND", deep, edit) {
            Ok(text) => respond(Code::MULTI_STATUS, "application/xml; charset=utf-8", text),
            Err(e) => fail(Code::BAD_REQUEST, &e.to_string()),
        };
    }
    let Some(id) = id else { return fail(Code::METHOD_NOT_ALLOWED, "Expected an event resource.") };
    if !allowed(headers, "if-match", current) {
        return fail(Code::PRECONDITION_FAILED, "Event changed.");
    }
    if !allowed(headers, "if-none-match", current) {
        return respond(
            if matches!(method, "GET" | "HEAD") {
                Code::NOT_MODIFIED
            } else {
                Code::PRECONDITION_FAILED
            },
            "text/plain",
            "",
        );
    }
    if matches!(method, "GET" | "HEAD") {
        let r = current.unwrap();
        let mut result = respond(Code::OK, ICS, r.data.clone());
        result.headers_mut().insert("etag", tag(r).parse().unwrap());
        return result;
    }
    if !edit {
        return fail(Code::FORBIDDEN, "Edit access required.");
    }
    let existing = current.is_some();
    let resource = match method {
        "DELETE" => None,
        "PUT" => match ical::parse(body) {
            Ok(mut items) if items.len() == 1 => items.pop(),
            _ => return fail(Code::BAD_REQUEST, "Expected one valid VEVENT series."),
        },
        _ => return fail(Code::METHOD_NOT_ALLOWED, "Unsupported operation."),
    };
    let unchanged = resource.as_ref().is_some_and(|r| r.data == body);
    if let Err(e) = store.put(id.to_owned(), resource) {
        return fail(Code::CONFLICT, &e.to_string());
    }
    let mut r = respond(if existing { Code::NO_CONTENT } else { Code::CREATED }, "text/plain", "");
    // RFC 4791 §5.3.4: only send a strong validator on a byte-preserving PUT.
    if unchanged {
        r.headers_mut().insert("etag", tag(&store.files[id]).parse().unwrap());
    }
    r
}

pub async fn serve(req: Request<Incoming>, store: &Shared, edit: bool) -> Reply {
    let (parts, body) = req.into_parts();
    let Ok(data) = Limited::new(body, 1024 * 1024).collect().await else {
        return fail(Code::PAYLOAD_TOO_LARGE, "Request too large.");
    };
    let bytes = data.to_bytes();
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return fail(Code::BAD_REQUEST, "UTF-8 required.");
    };
    let mut r = handle(
        &mut store.borrow_mut(),
        parts.uri.path(),
        parts.method.as_str(),
        &parts.headers,
        text,
        edit,
    );
    r.headers_mut().insert("dav", "1, calendar-access".parse().unwrap());
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditional_writes_and_reports_share_one_store() -> Result<()> {
        let path = std::env::temp_dir().join(format!("{}.json", uuid::Uuid::new_v4()));
        let mut s = Store::open(path.clone())?;
        let item = format!("{CAL}brunch.ics");
        let data="BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VEVENT\nUID:breakfast\nDTSTART:20270102T090000Z\nDURATION:PT1H\nRRULE:FREQ=DAILY;COUNT=3\nSUMMARY:Coffee & tea\nEND:VEVENT\nEND:VCALENDAR";
        let mut headers = HeaderMap::new();
        headers.insert("if-none-match", "*".parse()?);
        assert_eq!(handle(&mut s, &item, "PUT", &headers, data, false).status(), Code::FORBIDDEN);
        assert_eq!(handle(&mut s, &item, "PUT", &headers, data, true).status(), Code::CREATED);
        assert_eq!(
            handle(&mut s, &item, "PUT", &headers, data, true).status(),
            Code::PRECONDITION_FAILED
        );
        let etag = tag(&s.files["brunch"]);
        let mut s = Store::open(path.clone())?;
        assert_eq!(tag(&s.files["brunch"]), etag);
        let multiget = format!(
            r#"<C:calendar-multiget xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:D="DAV:">
             <D:prop><D:getetag/><C:calendar-data/></D:prop><D:href>{item}</D:href><D:href>{CAL}unknown.ics</D:href></C:calendar-multiget>"#
        );
        let xml = report(&s, CAL, &multiget, false, true, false)?;
        assert!(xml.contains("Coffee &amp; tea") && xml.contains("404 Not Found"));
        Document::parse(&xml)?;
        for (day, found) in [(1, false), (2, true), (4, true), (5, false)] {
            let query = format!(
                r#"<calendar-query xmlns="urn:ietf:params:xml:ns:caldav"><filter>
                <comp-filter name="VCALENDAR"><comp-filter name="VEVENT"><time-range start="2027010{day}T093000Z" end="2027010{day}T120000Z"/>
                </comp-filter></comp-filter></filter></calendar-query>"#
            );
            assert_eq!(report(&s, CAL, &query, false, true, false)?.contains(&item), found);
        }
        headers.clear();
        headers.insert("if-match", "\"old\"".parse()?);
        assert_eq!(
            handle(&mut s, &item, "DELETE", &headers, "", true).status(),
            Code::PRECONDITION_FAILED
        );
        headers.insert("if-match", etag.parse()?);
        assert_eq!(handle(&mut s, &item, "DELETE", &headers, "", true).status(), Code::NO_CONTENT);
        assert!(s.files.is_empty());
        std::fs::remove_file(path)?;
        Ok(())
    }
}
