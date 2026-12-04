//! Agent-owned TODO records. Writes are transactional under the session tree lock.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const STATUSES: [&str; 5] = [
    "pending",
    "in_progress",
    "completed",
    "blocked",
    "cancelled",
];
const ARCHIVED_MAX: usize = 512 * 1024;

#[derive(Clone, Default)]
pub(super) struct Plans {
    pub(super) revision: u64,
    pub(super) lists: BTreeMap<String, List>,
    next: u64,
}

#[derive(Clone, Serialize)]
pub(super) struct List {
    id: String,
    title: String,
    state: String,
    revision: u64,
    items: Vec<Item>,
    #[serde(skip)]
    next: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Expected {
    description: String,
    #[serde(default)]
    location: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reported {
    location: String,
    #[serde(default)]
    note: Option<String>,
    /// Index into this item's expected outputs, or an unassociated output.
    #[serde(default)]
    expected: Option<usize>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    #[serde(default)]
    id: String,
    #[serde(default)]
    revision: u64,
    text: String,
    #[serde(default = "pending")]
    status: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    criteria: Vec<String>,
    #[serde(default)]
    expected: Vec<Expected>,
    #[serde(default)]
    reported: Vec<Reported>,
}

fn pending() -> String {
    "pending".into()
}
fn bounded(text: &str, max: usize, label: &str) -> Result<(), String> {
    if text.len() > max {
        return Err(format!("{label} exceeds {max} UTF-8 bytes"));
    }
    Ok(())
}

impl Item {
    fn validate(&self) -> Result<(), String> {
        if self.text.chars().count() > 512 {
            return Err("text exceeds 512 characters".into());
        }
        if !STATUSES.contains(&self.status.as_str()) {
            return Err(format!("status must be one of {}", STATUSES.join(", ")));
        }
        if matches!(self.status.as_str(), "blocked" | "cancelled")
            && self.reason.as_deref().is_none_or(|s| s.trim().is_empty())
        {
            return Err("blocked and cancelled require a reason".into());
        }
        bounded(
            self.description.as_deref().unwrap_or(""),
            1024,
            "description",
        )?;
        bounded(self.reason.as_deref().unwrap_or(""), 1024, "reason")?;
        bounded(&self.criteria.concat(), 1024, "criteria")?;
        if self.expected.len() + self.reported.len() > 8 {
            return Err("an item allows 8 outputs total".into());
        }
        for output in &self.expected {
            if output.description.chars().count()
                + output.location.as_deref().unwrap_or("").chars().count()
                > 512
            {
                return Err("expected output exceeds 512 characters".into());
            }
        }
        for output in &self.reported {
            if output.location.chars().count()
                + output.note.as_deref().unwrap_or("").chars().count()
                > 512
            {
                return Err("reported output exceeds 512 characters".into());
            }
            if output
                .expected
                .is_some_and(|index| index >= self.expected.len())
            {
                return Err("reported output names an unknown expected output index".into());
            }
        }
        Ok(())
    }
}

impl List {
    fn add(&mut self, value: Value, before: Option<&str>) -> Result<String, String> {
        if self.items.len() >= 64 {
            return Err("a list allows 64 items".into());
        }
        let at = match before {
            Some(id) => self.position(id)?,
            None => self.items.len(),
        };
        let value = if value.is_string() {
            json!({"text": value})
        } else {
            value
        };
        if value.get("id").is_some() || value.get("revision").is_some() {
            return Err("item ids and revisions are host-assigned".into());
        }
        let mut item: Item = serde_json::from_value(value).map_err(|e| e.to_string())?;
        item.validate()?;
        self.next += 1;
        item.id = format!("i{}", self.next);
        item.revision = self.revision;
        let id = item.id.clone();
        self.items.insert(at, item);
        Ok(id)
    }
    fn position(&self, id: &str) -> Result<usize, String> {
        self.items
            .iter()
            .position(|item| item.id == id)
            .ok_or_else(|| format!("unknown item {id:?}"))
    }
}

impl Plans {
    /// Apply to a candidate copy; neither ids nor revisions are spent by a refusal.
    pub(super) fn write(&mut self, command: &Value) -> Result<Value, String> {
        let mut candidate = self.clone();
        let answer = candidate.apply(command)?;
        *self = candidate;
        Ok(answer)
    }

    fn apply(&mut self, command: &Value) -> Result<Value, String> {
        let op = command["op"].as_str().ok_or("missing plan operation")?;
        let id = match command["list"].as_str() {
            Some(id) => id.to_string(),
            None if op == "create" => loop {
                self.next += 1;
                let id = format!("plan-{}", self.next);
                if !self.lists.contains_key(&id) {
                    break id;
                }
            },
            _ => return Err("missing list id".into()),
        };
        if id.is_empty() {
            return Err("list id cannot be empty".into());
        }
        bounded(&id, 512, "list id")?;
        let mut item_id = None;
        if op == "create" {
            if self.lists.contains_key(&id) {
                return Err(format!("list id {id:?} is already taken"));
            }
            if self
                .lists
                .values()
                .filter(|list| list.state == "active")
                .count()
                >= 8
            {
                return Err("an agent allows 8 active lists".into());
            }
            let title = command["title"]
                .as_str()
                .ok_or("missing list title")?
                .to_string();
            if title.chars().count() > 512 {
                return Err("title exceeds 512 characters".into());
            }
            let mut list = List {
                id: id.clone(),
                title,
                state: "active".into(),
                revision: 1,
                items: vec![],
                next: 0,
            };
            for item in command["items"]
                .as_array()
                .ok_or("items must be an array")?
            {
                list.add(item.clone(), None)?;
            }
            self.lists.insert(id.clone(), list);
        } else {
            let list = self
                .lists
                .get_mut(&id)
                .ok_or_else(|| format!("unknown list {id:?}"))?;
            if list.state != "active" {
                return Err("an archived list is read-only".into());
            }
            list.revision += 1;
            match op {
                "add" => {
                    if !command["before"].is_null() && !command["before"].is_string() {
                        return Err("before must be an item id or null".into());
                    }
                    item_id = Some(list.add(command["item"].clone(), command["before"].as_str())?)
                }
                "update" | "remove" => {
                    let at =
                        list.position(command["item_id"].as_str().ok_or("missing item id")?)?;
                    if op == "remove" {
                        item_id = Some(list.items.remove(at).id);
                    } else {
                        let mut value =
                            serde_json::to_value(&list.items[at]).map_err(|e| e.to_string())?;
                        for (key, field) in command["changes"]
                            .as_object()
                            .ok_or("changes must be an object")?
                        {
                            if key == "id" || key == "revision" {
                                return Err("item ids and revisions cannot be changed".into());
                            }
                            value[key] = field.clone();
                        }
                        let mut item: Item =
                            serde_json::from_value(value).map_err(|e| e.to_string())?;
                        item.validate()?;
                        item.revision = list.revision;
                        item_id = Some(item.id.clone());
                        list.items[at] = item;
                    }
                }
                "archive" => list.state = "archived".into(),
                _ => return Err(format!("unknown plan operation {op:?}")),
            }
        }
        let list = &self.lists[&id];
        let encoded = serde_json::to_vec(list).map_err(|e| e.to_string())?;
        if encoded.len() > 64 * 1024 {
            return Err("list exceeds 64 KiB".into());
        }
        let archived_bytes: usize = self
            .lists
            .values()
            .filter(|list| list.state == "archived")
            .map(|list| serde_json::to_vec(list).expect("serializable list").len())
            .sum();
        if archived_bytes > ARCHIVED_MAX {
            return Err("archived lists exceed 512 KiB".into());
        }
        self.revision += 1;
        Ok(json!({"list": list, "revision": self.revision, "item_id": item_id}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create(plans: &mut Plans, id: &str, items: Value) -> Value {
        plans
            .write(&json!({"op": "create", "list": id, "title": "work", "items": items}))
            .unwrap()
    }

    fn refused(plans: &mut Plans, command: Value, message: &str) {
        let before = json!({"revision": plans.revision, "lists": plans.lists});
        let error = plans.write(&command).unwrap_err();
        assert!(error.contains(message), "{error}");
        assert_eq!(
            json!({"revision": plans.revision, "lists": plans.lists}),
            before
        );
    }

    #[test]
    fn identity_transitions_and_atomic_refusals() {
        let mut plans = Plans::default();
        let first = create(&mut plans, "migration", json!(["scan", "scan"]));
        assert_eq!(first["revision"], 1);
        assert_ne!(
            first["list"]["items"][0]["id"],
            first["list"]["items"][1]["id"]
        );
        for status in ["blocked", "cancelled", "done"] {
            refused(
                &mut plans,
                json!({"op":"update", "list":"migration", "item_id":"i1",
                "changes":{"status":status}}),
                if status == "done" {
                    "pending, in_progress, completed, blocked, cancelled"
                } else {
                    "require a reason"
                },
            );
        }
        for status in STATUSES {
            let answer = plans
                .write(&json!({"op":"update", "list":"migration", "item_id":"i1",
                "changes":{"status":status, "reason":"because", "text":"reworded"}}))
                .unwrap();
            assert_eq!(answer["list"]["items"][0]["id"], "i1");
            assert_eq!(answer["list"]["items"][0]["status"], status);
        }
        refused(
            &mut plans,
            json!({"op":"add", "list":"migration", "before":"missing", "item":"x"}),
            "unknown item",
        );
        plans
            .write(&json!({"op":"remove", "list":"migration", "item_id":"i2"}))
            .unwrap();
        let added = plans
            .write(&json!({"op":"add", "list":"migration", "before":"i1", "item":"scan"}))
            .unwrap();
        assert_eq!(added["item_id"], "i3");
        assert_eq!(added["list"]["items"][0]["id"], "i3");
        plans
            .write(&json!({"op":"archive", "list":"migration"}))
            .unwrap();
        refused(
            &mut plans,
            json!({"op":"create", "list":"migration", "title":"again", "items":[]}),
            "already taken",
        );
        refused(
            &mut plans,
            json!({"op":"add", "list":"migration", "item":"x"}),
            "read-only",
        );
        let generated = plans
            .write(&json!({"op":"create", "title":"new", "items":[]}))
            .unwrap();
        assert_eq!(generated["list"]["id"], "plan-1");
        assert_eq!(generated["list"]["revision"], 1);
    }

    #[test]
    fn bounds_and_output_references_are_checked_transactionally() {
        let mut plans = Plans::default();
        create(&mut plans, "p", json!([]));
        for item in [
            json!({"text":"x".repeat(513)}),
            json!({"text":"x", "description":"é".repeat(513)}),
            json!({"text":"x", "reason":"x".repeat(1025)}),
            json!({"text":"x", "criteria":["x".repeat(600), "x".repeat(425)]}),
            json!({"text":"x", "expected":vec![json!({"description":"x"}); 9]}),
            json!({"text":"x", "expected":[{"description":"x".repeat(513)}]}),
            json!({"text":"x", "reported":[{"location":"x", "expected":0}]}),
            json!({"text":"x", "id":"mine"}),
            json!({"text":"x", "mystery":true}),
        ] {
            let before = plans.revision;
            assert!(
                plans
                    .write(&json!({"op":"add", "list":"p", "item":item}))
                    .is_err()
            );
            assert_eq!(plans.revision, before);
        }
        let accepted = plans.write(&json!({"op":"add", "list":"p", "item":{
            "text":"report", "status":"completed", "expected":[{"description":"findings", "location":"reports/findings.md"}],
            "reported":[{"location":"reports/findings.md", "expected":0}, {"location":"https://example.invalid/never-fetched"}]}})).unwrap();
        assert_eq!(accepted["item_id"], "i1");
        for _ in 1..64 {
            plans
                .write(&json!({"op":"add", "list":"p", "item":"x"}))
                .unwrap();
        }
        refused(
            &mut plans,
            json!({"op":"add", "list":"p", "item":"x"}),
            "64 items",
        );
        for i in 1..8 {
            create(&mut plans, &format!("p{i}"), json!([]));
        }
        refused(
            &mut plans,
            json!({"op":"create", "list":"ninth", "title":"x", "items":[]}),
            "8 active",
        );
    }

    #[test]
    fn serialized_list_and_archive_bounds() {
        let mut plans = Plans::default();
        let item = json!({"text":"x".repeat(512), "description":"x".repeat(1024), "reason":"x".repeat(1024), "criteria":["x".repeat(1024)]});
        refused(
            &mut plans,
            json!({"op":"create", "list":"too-big", "title":"x", "items":vec![item.clone(); 64]}),
            "64 KiB",
        );
        let mut archived = false;
        for n in 0..32 {
            let id = format!("p{n}");
            create(&mut plans, &id, json!(vec![item.clone(); 16]));
            let before = plans.revision;
            match plans.write(&json!({"op":"archive", "list":id})) {
                Ok(_) => {}
                Err(error) => {
                    assert!(error.contains("512 KiB"), "{error}");
                    assert_eq!(plans.revision, before);
                    assert_eq!(plans.lists[&id].state, "active");
                    archived = true;
                    break;
                }
            }
        }
        assert!(archived);
    }
}
