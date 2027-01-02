//! Follow the selected grant's identity, never a mutable label or slot index.
use super::*;
use crate::{
    jot_v1_capnp::jot_v1 as jot,
    sync::{Row, Rows},
};

pub struct Target {
    pub choice: Choice,
    pub client: jot::Client,
}

impl Bridge {
    pub async fn targets(&self) -> Result<Vec<Target>> {
        let me = self.shelf.borrow().clone().context("Waiting for the Darude connection.")?;
        let response =
            me.held_request().send().promise.await.context("Cannot read connected grains.")?;
        let held = response.get()?;
        let mut targets = vec![];
        let mut include = |entry: self_::entry::Reader<'_>| -> Result<()> {
            if entry.get_source() != Ok(self_::Source::Grant)
                || entry.get_interface()? != "jot.v1"
                || !entry.has_cap()
                || !entry.get_rights()?.iter().flatten().any(|s| s == "edit" || s == "owner")
            {
                return Ok(());
            }
            let id = entry.get_key()?.to_string()?;
            if id.is_empty() {
                return Ok(());
            }
            let name = entry.get_label()?.to_string()?;
            targets.push(Target {
                choice: Choice { id, name },
                client: entry.get_cap().get_as_capability()?,
            });
            Ok(())
        };
        for s in held.get_slots()? {
            for e in s.get_bindings()? {
                include(e)?;
            }
        }
        for e in held.get_entries()? {
            include(e)?;
        }
        Ok(targets)
    }
    pub async fn target(&self, key: &str) -> Result<Target> {
        self.targets()
            .await?
            .into_iter()
            .find(|t| t.choice.id == key)
            .context("The original Jot edit grant is unavailable. Check Access → Connect grains.")
    }
}

impl Target {
    pub async fn read(&self) -> Result<(String, Rows)> {
        let response =
            self.client.snapshot_request().send().promise.await.context("Could not read Jot.")?;
        let doc = response.get()?;
        let mut rows = Rows::new();
        for item in doc.get_items()? {
            let id = item.get_id()?.to_string()?;
            let text = item.get_text()?.to_string()?;
            let checked = item.get_checked();
            ensure!(
                !id.is_empty()
                    && !text.is_empty()
                    && rows.insert(id, Row { text, checked }).is_none(),
                "Invalid Jot snapshot."
            );
        }
        Ok((doc.get_title()?.to_string()?, rows))
    }
    pub async fn append(&self, text: &str) -> Result<String> {
        let mut req = self.client.add_item_request();
        req.get().set_text(text);
        let response = req.send().promise.await.context("Could not add to Jot.")?;
        let id = response.get()?.get_id()?.to_string()?;
        ensure!(!id.is_empty(), "Missing Jot item ID.");
        Ok(id)
    }
    pub async fn change(&self, id: &str, from: &Row, to: Option<&Row>) -> Result<()> {
        ensure!(self.read().await?.1.get(id) == Some(from), "Jot changed. Review again.");
        if let Some(to) = to {
            if from.text != to.text {
                let mut req = self.client.rename_item_request();
                let mut p = req.get();
                p.set_id(id);
                p.set_current_text(&from.text);
                p.set_text(&to.text);
                req.send().promise.await.context("Jot rename failed. Review the current item.")?;
            }
            if from.checked != to.checked {
                // Use the single-row grant. Never let a flat frame tick cascade
                // to an entire group in versions of Jot with sub-items.
                let mut req = self.client.open_item_request();
                req.get().set_id(id);
                req.get().set_writable(true);
                let item = req.send().promise.await?.get()?.get_cap()?;
                let mut check = item.set_checked_request();
                check.get().set_checked(to.checked);
                check
                    .send()
                    .promise
                    .await
                    .context("Jot could not change just this checkbox. Review the group in Jot.")?;
            }
        } else {
            let mut req = self.client.remove_item_request();
            let mut p = req.get();
            p.set_id(id);
            p.set_current_text(&from.text);
            p.set_checked(from.checked);
            req.send().promise.await.context("Jot removal failed. Review the current item.")?;
        }
        ensure!(
            self.read().await?.1.get(id) == to,
            "Jot did not confirm the change. Review the list."
        );
        Ok(())
    }
}
