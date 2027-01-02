use super::*;
use crate::{
    cloud::{label, valid_id},
    skylight_v1_capnp::skylight_v1 as sky,
};
use capnp::capability::{FromClientHook, Promise};
use chrono::{DateTime, NaiveDate, NaiveTime};
use chrono_tz::Tz;
use darude_runtime::{
    rights::allows,
    sessions::{serve_grain, GrainProfile, SessionFactory, SessionProvides, SlotDecl},
};
type Call = Promise<(), capnp::Error>;
const SCHEMA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/skylight.schema.bin"));

pub fn register(app: App, shelf: Shelf) {
    let factory: SessionFactory = Rc::new(move |mut ctx| {
        if ctx.is_platform {
            shelf.replace(ctx.requires.take("self"));
        }
        let service = Api { app: app.clone(), rights: ctx.rights };
        Box::pin(async move {
            let client: sky::Client = capnp_rpc::new_client(service);
            Ok(SessionProvides::new().add_with_schema(
                "skylight.v1",
                client.into_client_hook(),
                <sky::Client as capnp::traits::HasTypeId>::TYPE_ID,
                SCHEMA.to_vec(),
            ))
        })
    });
    let profile = GrainProfile {
        slots: vec![SlotDecl {
            name: "jot".into(),
            interface: "jot.v1".into(),
            rights: vec!["edit".into()],
            many: false,
            doc: "Checklist to synchronize after owner confirmation".into(),
        }],
        ..Default::default()
    };
    tokio::task::spawn_local(async move {
        if serve_grain(factory, profile).await.is_err() {
            eprintln!("Skylight registration ended");
        }
    });
}
struct Api {
    app: App,
    rights: Vec<String>,
}
impl Api {
    fn call(&self, right: &str, f: impl AsyncFnOnce(&mut Bridge) -> Result<()> + 'static) -> Call {
        let ok =
            allows(&self.rights, right) || (right == "lists" && allows(&self.rights, "edit-lists"));
        if !ok {
            return Promise::err(capnp::Error::failed(format!("Requires {right} access.")));
        }
        let app = self.app.clone();
        Promise::from_future(async move {
            let mut bridge = app.lock().await;
            f(&mut bridge).await.map_err(|e| capnp::Error::failed(e.to_string()))
        })
    }
}
fn date(s: &str) -> Result<NaiveDate> {
    ensure!(s.len() == 10, "Use YYYY-MM-DD.");
    NaiveDate::parse_from_str(s, "%Y-%m-%d").context("Use YYYY-MM-DD.")
}
fn range(start: &str, end: &str) -> Result<()> {
    ensure!(
        (1..=93).contains(&(date(end)? - date(start)?).num_days()),
        "Choose a range of 1–93 days."
    );
    Ok(())
}
fn zone(s: &str) -> Result<Tz> {
    s.parse::<Tz>().context("Use an IANA time zone.")
}
fn event(title: &str, start: &str, end: &str, tz: &str) -> Result<Value> {
    let tz = zone(tz)?;
    let all_day = start.len() == 10;
    let instant = |s| -> Result<DateTime<chrono::FixedOffset>> {
        if all_day {
            // The wire format requires local midnight at each boundary.
            // The offset can change across a daylight saving transition.
            let local = date(s)?.and_time(NaiveTime::MIN).and_local_timezone(tz);
            Ok(local.earliest().context("Midnight does not exist in this zone.")?.fixed_offset())
        } else {
            Ok(DateTime::parse_from_rfc3339(s)?)
        }
    };
    let (start, end) = (instant(start)?, instant(end)?);
    ensure!(start < end, "End must follow start.");
    Ok(json!({"summary":label(title)?,"starts_at":start.to_rfc3339(),"ends_at":end.to_rfc3339(),
        "all_day":all_day,"timezone":tz.name(),"kind":"standard","location":null,"description":null,"category_ids":[]}))
}

// Only publish fields belonging to this method's right. Upstream responses
// also contain account details, avatars and signed media URLs.
fn project(v: &Value, keys: &[&str]) -> Result<Value> {
    let mut items = vec![];
    for r in v["data"].as_array().context("Missing Skylight collection.")? {
        let mut row = json!({"id":r["id"]});
        for k in keys {
            if let Some(field) = r["attributes"].get(k) {
                row[k] = field.clone();
            }
        }
        if r["type"] == "chore" {
            row["category_id"] = r["relationships"]["category"]["data"]["id"].clone();
            // IDs for recurring occurrences are <series>-YYYY-MM-DD[-HHMM].
            let id = r["id"].as_str().context("Missing chore ID.")?;
            let (series, suffix) = id.split_once('-').unwrap_or((id, ""));
            row["chore_id"] = json!(valid_id(series)?);
            if !suffix.is_empty() {
                let day = suffix.get(..10).context("Invalid chore occurrence.")?;
                date(day)?;
                row["instance_date"] = json!(day);
                if suffix.len() > 10 {
                    let time = NaiveTime::parse_from_str(&suffix[10..], "-%H%M")?;
                    row["instance_time"] = json!(time.format("%H:%M").to_string());
                }
            }
        }
        items.push(row);
    }
    Ok(Value::Array(items))
}

impl sky::Server for Api {
    fn list_items(&mut self, _: sky::ListItemsParams, mut out: sky::ListItemsResults) -> Call {
        self.call("lists", async move |b| {
            let items = b.items().await?;
            let mut result = out.get();
            result.set_name(&b.state.list.as_ref().unwrap().name);
            let mut rows = result.init_items(items.len() as u32);
            for (i, (id, row)) in items.iter().enumerate() {
                let mut item = rows.reborrow().get(i as u32);
                item.set_id(id);
                item.set_text(&row.text);
                item.set_checked(row.checked);
            }
            Ok(())
        })
    }
    fn add_item(&mut self, p: sky::AddItemParams, mut out: sky::AddItemResults) -> Call {
        self.call("edit-lists", async move |b| {
            let text = label(p.get()?.get_text()?.to_str()?)?;
            let id = b.append(text).await?;
            ensure!(
                b.items().await?.get(&id).is_some_and(|r| r.text == text),
                "Could not confirm the new item. Check the list before retrying."
            );
            out.get().set_id(&id);
            Ok(())
        })
    }
    fn rename_item(&mut self, p: sky::RenameItemParams, _: sky::RenameItemResults) -> Call {
        self.call("edit-lists", async move |b| {
            let p = p.get()?;
            let id = p.get_id()?.to_str()?;
            let rows = b.items().await?;
            let old = rows.get(id).context("Item missing.")?;
            ensure!(old.text == p.get_current_text()?.to_str()?, "Item text has changed.");
            let mut new = old.clone();
            new.text = label(p.get_text()?.to_str()?)?.into();
            b.change(id, old, Some(&new)).await
        })
    }
    fn set_checked(&mut self, p: sky::SetCheckedParams, _: sky::SetCheckedResults) -> Call {
        self.call("edit-lists", async move |b| {
            let p = p.get()?;
            let id = p.get_id()?.to_str()?;
            let rows = b.items().await?;
            let old = rows.get(id).context("Item missing.")?;
            let mut new = old.clone();
            new.checked = p.get_checked();
            if new != *old {
                b.change(id, old, Some(&new)).await?;
            }
            Ok(())
        })
    }
    fn events(&mut self, p: sky::EventsParams, mut out: sky::EventsResults) -> Call {
        self.call("calendar", async move |b| {
            let p = p.get()?;
            let (start, end) = (p.get_start()?.to_str()?, p.get_end()?.to_str()?);
            range(start, end)?;
            let tz = zone(p.get_zone()?.to_str()?)?.name().replace('+', "%2B");
            let v = b
                .get(&format!("calendar_events?date_min={start}&date_max={end}&timezone={tz}"))
                .await?;
            out.get().set_json(
                project(
                    &v,
                    &[
                        "summary",
                        "starts_at",
                        "ends_at",
                        "all_day",
                        "timezone",
                        "description",
                        "location",
                    ],
                )?
                .to_string(),
            );
            Ok(())
        })
    }
    fn add_event(&mut self, p: sky::AddEventParams, _: sky::AddEventResults) -> Call {
        self.call("add-events", async move |b| {
            let p = p.get()?;
            b.post(
                "calendar_events",
                event(
                    p.get_title()?.to_str()?,
                    p.get_start()?.to_str()?,
                    p.get_end()?.to_str()?,
                    p.get_zone()?.to_str()?,
                )?,
            )
            .await?;
            Ok(())
        })
    }
    fn members(&mut self, _: sky::MembersParams, mut out: sky::MembersResults) -> Call {
        self.call("chores", async move |b| {
            let v = b.get("categories?include_profiles=true").await?;
            out.get().set_json(project(&v, &["name", "label", "color"])?.to_string());
            Ok(())
        })
    }
    fn chores(&mut self, p: sky::ChoresParams, mut out: sky::ChoresResults) -> Call {
        self.call("chores", async move |b| {
            let p = p.get()?;
            let (start, end) = (p.get_start()?.to_str()?, p.get_end()?.to_str()?);
            range(start, end)?;
            let v = b
                .get(&format!(
                    "chores?after={start}&before={end}&include_late=true&include_up_for_grabs=true"
                ))
                .await?;
            out.get().set_json(
                project(
                    &v,
                    &[
                        "summary",
                        "status",
                        "description",
                        "start",
                        "start_time",
                        "category_id",
                        "chore_id",
                        "instance_date",
                        "instance_time",
                        "instances",
                    ],
                )?
                .to_string(),
            );
            Ok(())
        })
    }
    fn add_chore(&mut self, p: sky::AddChoreParams, _: sky::AddChoreResults) -> Call {
        self.call("edit-chores", async move |b| {
            let p = p.get()?;
            let start = p.get_date()?.to_str()?;
            if !start.is_empty() {
                date(start)?;
            }
            let member = valid_id(p.get_member_id()?.to_str()?)?;
            let payload = json!({
                "summary":label(p.get_title()?.to_str()?)?, "category_ids":[member],
                "start":(!start.is_empty()).then_some(start), "up_for_grabs":false,
                "routine":false, "start_time":null, "recurrence_set":null, "renewal_interval":null,
                "renewal_unit":null, "recurring_until":null, "description":null
            });
            b.post("chores/create_multiple", payload).await?;
            Ok(())
        })
    }
    fn complete_chore(
        &mut self,
        p: sky::CompleteChoreParams,
        _: sky::CompleteChoreResults,
    ) -> Call {
        self.call("edit-chores", async move |b| {
            let p = p.get()?;
            let id = valid_id(p.get_id()?.to_str()?)?;
            let completed = p.get_completed_on()?.to_str()?;
            date(completed)?;
            let mut payload = json!({"status":"complete","completed_on":completed});
            let instance = p.get_instance_date()?.to_str()?;
            let time = p.get_instance_time()?.to_str()?;
            if !instance.is_empty() {
                date(instance)?;
                payload["instance_date"] = json!(instance);
            }
            if !time.is_empty() {
                ensure!(!instance.is_empty(), "Supply instance date.");
                NaiveTime::parse_from_str(time, "%H:%M")?;
                payload["instance_time"] = json!(time);
            }
            b.put(&format!("chores/{id}/completions"), payload).await
        })
    }
    fn meals(&mut self, p: sky::MealsParams, mut out: sky::MealsResults) -> Call {
        self.call("meals", async move |b| {
            let p = p.get()?;
            let (start, end) = (p.get_start()?.to_str()?, p.get_end()?.to_str()?);
            range(start, end)?;
            let path = format!(
                "meals/sittings?date_min={start}&date_max={end}&include=meal_category,meal_recipe"
            );
            let data = b.get(&path).await?;
            let keys = ["summary", "meal_category_id", "meal_recipe_id", "note", "instances"];
            out.get().set_json(project(&data, &keys)?.to_string());
            Ok(())
        })
    }
    fn recipes(&mut self, _: sky::RecipesParams, mut out: sky::RecipesResults) -> Call {
        self.call("meals", async move |b| {
            let slots = b.get("meals/categories").await?;
            let recipes = b.get("meals/recipes?include=meal_category").await?;
            let keys = ["summary", "title", "name", "ingredients", "instructions"];
            let data = json!({"slots": project(&slots, &["label"])?, "recipes": project(&recipes, &keys)?});
            out.get().set_json(data.to_string());
            Ok(())
        })
    }
    fn plan_meal(&mut self, p: sky::PlanMealParams, _: sky::PlanMealResults) -> Call {
        self.call("plan-meals", async move |b| {
            let p = p.get()?;
            let start = p.get_date()?.to_str()?;
            date(start)?;
            b.post(
                "meals/sittings",
                json!({"date":start,"meal_category_id":valid_id(p.get_slot_id()?.to_str()?)?,
                "meal_recipe_id":valid_id(p.get_recipe_id()?.to_str()?)?}),
            )
            .await?;
            Ok(())
        })
    }
    fn send_photo(&mut self, p: sky::SendPhotoParams, _: sky::SendPhotoResults) -> Call {
        self.call("send-photos", async move |b| {
            let p = p.get()?;
            b.send_photo(p.get_image()?, p.get_caption()?.to_str()?).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_boundaries_follow_local_midnight() {
        let payload = event("Trip", "2027-03-14", "2027-03-15", "America/Chicago").unwrap();
        assert_eq!(payload["starts_at"], "2027-03-14T00:00:00-06:00");
        assert_eq!(payload["ends_at"], "2027-03-15T00:00:00-05:00");
        assert_eq!(payload["all_day"], true);
        let timed = event("Trip", "2027-03-14T12:00:00Z", "2027-03-14T13:00:00Z", "UTC").unwrap();
        assert_eq!(timed["all_day"], false);
        assert!(event("Trip", "2027-03-14", "2027-03-14", "UTC").is_err());
        assert!(event("Trip", "2027-03-14", "2027-03-15", "invalid").is_err());
        assert!(range("2027-01-01", "2028-01-01").is_err());
    }

    #[test]
    fn occurrence_exposes_the_series_and_assignee_without_account_data() {
        let input = json!({"data":[{
            "type":"chore", "id":"123-2027-03-14-0700",
            "attributes":{"summary":"Breakfast","extra":"private"},
            "relationships":{"category":{"data":{"id":"17"}}}
        }]});
        assert_eq!(
            project(&input, &["summary"]).unwrap(),
            json!([{
                "id":"123-2027-03-14-0700", "category_id":"17", "chore_id":"123",
                "instance_date":"2027-03-14","instance_time":"07:00","summary":"Breakfast"
            }])
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_grants_cannot_write_or_cross_services() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let app =
                    Rc::new(Mutex::new(Bridge::open(PathBuf::new(), Shelf::default()).unwrap()));
                let client: sky::Client =
                    capnp_rpc::new_client(Api { app, rights: vec!["lists".into()] });
                macro_rules! denied {
                    ($method:ident, $right:literal) => {
                        let error = client.$method().send().promise.await.err().unwrap();
                        assert!(error.to_string().contains(concat!(
                            "Requires ",
                            $right,
                            " access"
                        )));
                    };
                }
                denied!(add_item_request, "edit-lists");
                denied!(events_request, "calendar");
                denied!(add_event_request, "add-events");
                denied!(chores_request, "chores");
                denied!(complete_chore_request, "edit-chores");
                denied!(recipes_request, "meals");
                denied!(plan_meal_request, "plan-meals");
                denied!(send_photo_request, "send-photos");
            })
            .await
    }
}
