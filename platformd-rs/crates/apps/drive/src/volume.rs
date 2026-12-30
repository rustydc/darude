//! Resolve each request against the live, unslotted volume grants of this grain.
use crate::{Error, Result};
use darude_runtime::self_;
use darude_wire::fs_v1_capnp::fs_v1;
use serde_json::{json, Value};
use uuid::Uuid;

pub struct Volume {
    pub id: String,
    pub name: String,
    pub write: bool,
    fs: fs_v1::Client,
}

pub async fn volumes(me: self_::Client, edit: bool) -> Result<Vec<Volume>> {
    let reply = me.held_request().send().promise.await?;
    let mut volumes = vec![];
    for entry in reply.get()?.get_entries()? {
        if entry.get_source() != Ok(self_::Source::Grant)
            || entry.get_interface()? != "fs.v1"
            || entry.get_tag()? != "volume-share"
            || !entry.has_cap()
        {
            continue;
        }
        let id = entry.get_key()?.to_string()?;
        if id.is_empty() {
            return Err(Error::Unavailable);
        }
        let rights = entry.get_rights()?;
        let has = |name: &str| rights.iter().flatten().any(|r| r == name);
        if has("read") {
            volumes.push(Volume {
                id,
                name: entry.get_label()?.to_string()?,
                write: edit && has("write"),
                fs: entry.get_cap().get_as_capability()?,
            });
        }
    }
    volumes.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
    Ok(volumes)
}

pub fn path(s: &str) -> Result<&str> {
    if s.len() > 4096
        || s.contains('\0')
        || s.split('/').any(|c| matches!(c, "" | "." | "..") || c.len() > 255)
    {
        Err(Error::Invalid)
    } else {
        Ok(s)
    }
}

fn glob(text: &str) -> Result<String> {
    if text.trim().is_empty() || text.len() > 128 || text.contains(['/', '\0']) {
        return Err(Error::Invalid);
    }
    let mut pattern = String::from("*");
    for c in text.chars() {
        if c.is_ascii_alphabetic() {
            pattern.push_str(&format!("[{}{}]", c.to_ascii_lowercase(), c.to_ascii_uppercase()));
        } else {
            if "*?[]{}\\!".contains(c) {
                pattern.push('\\');
            }
            pattern.push(c);
        }
    }
    pattern.push('*');
    Ok(pattern)
}

fn info(e: fs_v1::entry::Reader<'_>) -> Result<Value> {
    Ok(json!({"name":e.get_name()?.to_str()?, "kind":e.get_kind()?.to_str()?,
        "size":e.get_size_bytes(),"modified":e.get_modified_ms()}))
}

impl Volume {
    pub async fn list(&self, dir: &str, token: &str) -> Result<Value> {
        let mut r = self.fs.list_request();
        if !dir.is_empty() {
            r.get().set_path(path(dir)?);
        }
        r.get().set_page_token(token);
        r.get().set_page_size(1000);
        let reply = r.send().promise.await?;
        let data = reply.get()?;
        let entries = data.get_entries()?.iter().map(info).collect::<Result<Vec<_>>>()?;
        Ok(json!({"entries":entries, "next":data.get_next_page_token()?.to_str()?}))
    }

    pub async fn stat(&self, file: &str) -> Result<Value> {
        let mut r = self.fs.stat_request();
        r.get().set_path(path(file)?);
        let reply = r.send().promise.await?;
        info(reply.get()?.get_entry()?)
    }

    pub async fn usage(&self) -> Result<Value> {
        let reply = self.fs.quota_request().send().promise.await?;
        let data = reply.get()?;
        Ok(json!({"used":data.get_used_bytes(),"limit":data.get_limit_bytes()}))
    }

    pub async fn search(&self, query: &str) -> Result<Value> {
        let mut r = self.fs.glob_request();
        r.get().set_pattern(glob(query)?.as_str());
        r.get().set_max_results(200);
        let reply = r.send().promise.await?;
        let data = reply.get()?;
        let mut paths = Vec::new();
        for p in data.get_paths()? {
            paths.push(p?.to_str()?);
        }
        Ok(json!({"paths":paths,"truncated":data.get_truncated()}))
    }

    pub async fn read(&self, file: &str, offset: u64, count: u32) -> Result<Vec<u8>> {
        let mut r = self.fs.read_file_request();
        r.get().set_path(path(file)?);
        r.get().set_offset(offset);
        r.get().set_limit(count);
        let reply = r.send().promise.await?;
        let data = reply.get()?.get_blob()?.get_data()?;
        if data.len() != count as usize {
            return Err(Error::Changed);
        }
        Ok(data.to_vec())
    }

    pub async fn mkdir(&self, dir: &str) -> Result<()> {
        let mut r = self.fs.mkdir_request();
        r.get().set_path(path(dir)?);
        r.send().promise.await?;
        Ok(())
    }

    pub async fn remove(&self, file: &str, recursive: bool) -> Result<()> {
        let mut r = self.fs.remove_request();
        r.get().set_path(path(file)?);
        r.get().set_recursive(recursive);
        r.send().promise.await?;
        Ok(())
    }

    pub async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let mut r = self.fs.rename_request();
        r.get().set_from(path(from)?);
        r.get().set_to(path(to)?);
        r.get().set_no_replace(true);
        r.send().promise.await.map_err(|_| Error::Conflict)?;
        Ok(())
    }

    // Stage the transfer beside its destination. Retries never append a chunk
    // twice, and no reader of the destination can see a partial upload.
    pub async fn upload(
        &self,
        file: &str,
        transfer: Uuid,
        offset: u64,
        last: bool,
        bytes: &[u8],
    ) -> Result<()> {
        let prefix = path(file)?.rsplit_once('/').map_or("", |(parent, _)| &file[..=parent.len()]);
        let tmp = format!("{prefix}.drive-{transfer}.part");
        if offset == 0 {
            let mut r = self.fs.write_file_request();
            r.get().set_path(tmp.as_str());
            r.get().init_blob().set_data(bytes);
            r.send().promise.await?;
        } else {
            let mut r = self.fs.append_file_request();
            r.get().set_path(tmp.as_str());
            r.get().set_offset(offset);
            r.get().init_blob().set_data(bytes);
            r.send().promise.await?;
        }
        if last {
            if let Err(e) = self.rename(&tmp, file).await {
                let _ = self.remove(&tmp, false).await;
                return Err(e);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_mutate_root_or_accept_traversal() {
        for s in ["", ".", "..", "../x", "dir/../x", "/etc", "dir//x", "dir/", "bad\0name"] {
            assert!(path(s).is_err());
        }
        assert!(path("Docs/été & 100% #1.txt").is_ok());
    }

    #[test]
    fn literal_name_search() {
        assert_eq!(glob("A*[2]?").unwrap(), r"*[aA]\*\[2\]\?*");
        assert!(glob("dir/").is_err());
    }
}
