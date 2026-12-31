//! Plane 1 ontology: types, roles, and statuses read from `config.yaml`.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::error::{BnError, Result};
use crate::tasks::model::{State, slugify};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Organises other items and never finishes (e.g. area).
    Group,
    /// Long-running container with an end (e.g. project, milestone, thread).
    Track,
    /// A concrete single thing to do or attend (e.g. task).
    Item,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Group => "group",
            Role::Track => "track",
            Role::Item => "item",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DateField {
    #[default]
    Due,
    Start,
}

impl DateField {
    pub fn as_str(self) -> &'static str {
        match self {
            DateField::Due => "due",
            DateField::Start => "start",
        }
    }
}

pub const DEFAULT_CONFIG: &str = r#"# What kinds of things Plane 1 tracks. Edit freely; `bn doctor` checks the result.
#
# role      group = organises (areas) | track = long-running (projects, milestones)
#           item = one thing to do (tasks)
# statuses  your words, each mapped to one of: open active waiting done dropped
#           The first one is the default.
# mark      optional single-character sign shown instead of status until finished
# template  optional file in templates/ applied whenever one of these is created
# date      where a typed date goes: `due` (default) or `start`
# passes    true = counts as done automatically once its time has passed

statuses:
  todo: open
  active: active
  waiting: waiting
  done: done
  archived: dropped

types:
  area:
    label: Area
    role: group
    mark: ""
    statuses:
      active: active
      archived: dropped

  project:
    label: Project
    role: track

  milestone:
    label: Milestone
    role: track
    mark: "◆"

  task:
    label: Task
    role: item

  event:
    label: Event
    role: item
    mark: "◷"
    date: start
    passes: true

default_type: task
"#;

pub const OPPORTUNITY_TEMPLATE: &str = r#"# Something to bid for. Type `Harbor forecast /opportunity` to start one.
type: project
children:
  - title: Decide whether to pursue
    due: +3d
  - title: Find the team
    body: |
      Who do we need, who is available, and who leads?
  - title: Scope and budget
  - title: Proposal
    type: milestone
  - title: Submit
"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TypeSpec {
    pub name: String,
    pub label: String,
    pub role: Role,
    /// Ordered list of (status_name, State) preserving config order.
    pub statuses: Vec<(String, State)>,
    pub mark: String,
    pub date: DateField,
    pub template: Option<String>,
    pub passes: bool,
}

impl TypeSpec {
    pub fn default_status(&self) -> &str {
        self.statuses
            .first()
            .map(|(k, _)| k.as_str())
            .unwrap_or("todo")
    }

    pub fn status_named(&self, wanted: &str) -> Option<&str> {
        let slug = slugify(wanted);
        if slug.is_empty() {
            return None;
        }
        if let Some((name, _)) = self
            .statuses
            .iter()
            .find(|(name, _)| slugify(name) == slug)
        {
            return Some(name.as_str());
        }
        // Friendly lifecycle aliases so muscle-memory/legacy words resolve cleanly.
        let alias = match slug.as_str() {
            "open" | "todo" | "planned" => Some(State::Open),
            "active" | "doing" => Some(State::Active),
            "waiting" | "pending" => Some(State::Waiting),
            "done" | "complete" | "completed" => Some(State::Done),
            "archived" | "dropped" | "parked" | "cancelled" | "canceled" => Some(State::Dropped),
            _ => None,
        };
        alias.and_then(|st| self.status_for(st))
    }

    pub fn state(&self, status: &str) -> State {
        let target = if status.is_empty() {
            self.default_status()
        } else {
            status
        };
        if let Some((_, st)) = self.statuses.iter().find(|(n, _)| n == target) {
            return *st;
        }
        if let Some(named) = self.status_named(target) {
            if let Some((_, st)) = self.statuses.iter().find(|(n, _)| n == named) {
                return *st;
            }
        }
        State::Open
    }

    pub fn status_for(&self, state: State) -> Option<&str> {
        self.statuses
            .iter()
            .find(|(_, s)| *s == state)
            .map(|(name, _)| name.as_str())
    }

    pub fn has_status(&self, name: &str) -> bool {
        self.statuses.iter().any(|(n, _)| n == name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Config {
    /// Ordered type definitions preserving config.yaml order.
    pub types: Vec<TypeSpec>,
    pub default_type: String,
}

impl Config {
    pub fn get_type(&self, name: &str) -> Option<&TypeSpec> {
        self.types.iter().find(|t| t.name == name)
    }

    /// Look up a type, or synthesize a fallback if removed from config.yaml.
    pub fn type_or_fallback(&self, name: &str) -> TypeSpec {
        if let Some(t) = self.get_type(name) {
            return t.clone();
        }
        let mut chars = name.chars();
        let label = match chars.next() {
            Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
            None => "Task".to_string(),
        };
        TypeSpec {
            name: name.to_string(),
            label,
            role: Role::Item,
            statuses: vec![
                ("open".into(), State::Open),
                ("done".into(), State::Done),
            ],
            mark: String::new(),
            date: DateField::Due,
            template: None,
            passes: false,
        }
    }

    pub fn state(&self, type_name: &str, status: &str) -> State {
        self.type_or_fallback(type_name).state(status)
    }

    pub fn type_names(&self) -> Vec<&str> {
        self.types.iter().map(|t| t.name.as_str()).collect()
    }

    pub fn all_statuses(&self) -> Vec<String> {
        let mut seen = Vec::new();
        for t in &self.types {
            for (s, _) in &t.statuses {
                if !seen.contains(s) {
                    seen.push(s.clone());
                }
            }
        }
        seen
    }

    pub fn legend(&self) -> Vec<(String, String)> {
        let default_spec = self.type_or_fallback(&self.default_type);
        let label_for = |st: State, fallback: &str| -> String {
            default_spec
                .status_for(st)
                .unwrap_or(fallback)
                .to_string()
        };
        let mut out = vec![
            (State::Open.mark().into(), label_for(State::Open, "todo")),
            (
                State::Active.mark().into(),
                label_for(State::Active, "active"),
            ),
            (
                State::Waiting.mark().into(),
                label_for(State::Waiting, "waiting"),
            ),
            (State::Done.mark().into(), label_for(State::Done, "done")),
            (
                State::Dropped.mark().into(),
                label_for(State::Dropped, "archived"),
            ),
        ];
        let mut by_mark: Vec<(String, Vec<String>)> = Vec::new();
        for t in &self.types {
            if !t.mark.is_empty() {
                let name = if t.label.chars().all(|c| !c.is_lowercase()) {
                    t.label.clone()
                } else {
                    t.label.to_lowercase()
                };
                if let Some((_, names)) = by_mark.iter_mut().find(|(m, _)| *m == t.mark) {
                    names.push(name);
                } else {
                    by_mark.push((t.mark.clone(), vec![name]));
                }
            }
        }
        for (mark, names) in by_mark {
            out.push((mark, names.join(" or ")));
        }
        out
    }
}

static TYPE_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9_-]*$").unwrap());

pub fn parse_config(text: &str) -> Result<Config> {
    let val: serde_yaml::Value = serde_yaml::from_str(text)
        .map_err(|e| BnError::invalid(format!("config.yaml: {e}")))?;
    let map = val
        .as_mapping()
        .ok_or_else(|| BnError::invalid("config.yaml: expected a YAML mapping"))?;

    let shared_statuses = map
        .get(serde_yaml::Value::String("statuses".into()))
        .map(parse_statuses_map)
        .transpose()?;

    let types_val = map
        .get(serde_yaml::Value::String("types".into()))
        .and_then(|v| v.as_mapping())
        .ok_or_else(|| BnError::invalid("config.yaml: needs a `types:` section"))?;
    if types_val.is_empty() {
        return Err(BnError::invalid(
            "config.yaml: `types:` must contain at least one type",
        ));
    }

    let mut types = Vec::new();
    for (k, v) in types_val {
        let name = k
            .as_str()
            .ok_or_else(|| BnError::invalid("config.yaml: type name must be text"))?
            .to_string();
        if !TYPE_NAME_RE.is_match(&name) {
            return Err(BnError::invalid(format!(
                "config.yaml: type name “{name}” should be lowercase letters, digits, and dashes"
            )));
        }
        let spec = v.as_mapping().ok_or_else(|| {
            BnError::invalid(format!("config.yaml: type `{name}` should be a mapping"))
        })?;

        let statuses = match spec.get(serde_yaml::Value::String("statuses".into())) {
            Some(sv) => parse_statuses_map(sv)?,
            None => shared_statuses.clone().ok_or_else(|| {
                BnError::invalid(format!("config.yaml: type `{name}` needs `statuses`"))
            })?,
        };
        if statuses.is_empty() || statuses.iter().all(|(_, s)| s.is_closed()) {
            return Err(BnError::invalid(format!(
                "config.yaml: type `{name}` needs at least one open/active/waiting status"
            )));
        }

        let role_str = get_str(spec, "role").unwrap_or("item");
        let role = match role_str {
            "group" => Role::Group,
            "track" => Role::Track,
            "item" => Role::Item,
            other => {
                return Err(BnError::invalid(format!(
                    "config.yaml: `{name}` has invalid role `{other}`; use group, track, or item"
                )));
            }
        };

        let date_str = get_str(spec, "date").unwrap_or("due");
        let date = match date_str {
            "due" => DateField::Due,
            "start" => DateField::Start,
            other => {
                return Err(BnError::invalid(format!(
                    "config.yaml: `{name}` has invalid date `{other}`; use due or start"
                )));
            }
        };

        // Explicit `mark: ""` disables a mark cleanly (no fallback override).
        let mark = match spec.get(serde_yaml::Value::String("mark".into())) {
            Some(serde_yaml::Value::String(s)) => s.trim().to_string(),
            Some(serde_yaml::Value::Null) => String::new(),
            Some(_) => {
                return Err(BnError::invalid(format!(
                    "config.yaml: mark of `{name}` must be a single character"
                )));
            }
            None => {
                if role == Role::Group {
                    "▪".to_string()
                } else {
                    String::new()
                }
            }
        };
        if mark.chars().count() > 1 || mark.chars().any(|c| c.is_control()) {
            return Err(BnError::invalid(format!(
                "config.yaml: mark of `{name}` should be a single printable character"
            )));
        }

        let label = get_str(spec, "label")
            .map(str::to_string)
            .unwrap_or_else(|| {
                let mut ch = name.chars();
                match ch.next() {
                    Some(c) => c.to_uppercase().collect::<String>() + ch.as_str(),
                    None => name.clone(),
                }
            });

        let template = get_str(spec, "template")
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let passes = spec
            .get(serde_yaml::Value::String("passes".into()))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        types.push(TypeSpec {
            name,
            label,
            role,
            statuses,
            mark,
            date,
            template,
            passes,
        });
    }

    let default_type = get_str(map, "default_type")
        .map(str::to_string)
        .unwrap_or_else(|| types[0].name.clone());
    if !types.iter().any(|t| t.name == default_type) {
        return Err(BnError::invalid(format!(
            "config.yaml: default_type `{default_type}` is not one of the types"
        )));
    }

    Ok(Config {
        types,
        default_type,
    })
}

fn get_str<'a>(map: &'a serde_yaml::Mapping, key: &str) -> Option<&'a str> {
    map.get(serde_yaml::Value::String(key.into()))
        .and_then(|v| v.as_str())
}

fn parse_statuses_map(val: &serde_yaml::Value) -> Result<Vec<(String, State)>> {
    let map = val
        .as_mapping()
        .ok_or_else(|| BnError::invalid("config.yaml: `statuses` must be a mapping"))?;
    let mut out = Vec::new();
    for (k, v) in map {
        let name = k
            .as_str()
            .ok_or_else(|| BnError::invalid("config.yaml: status name must be text"))?
            .to_string();
        let state_str = v
            .as_str()
            .ok_or_else(|| BnError::invalid("config.yaml: status state must be text"))?;
        let state = State::parse(state_str).ok_or_else(|| {
            BnError::invalid(format!(
                "config.yaml: status `{name}` maps to unknown state `{state_str}`"
            ))
        })?;
        out.push((name, state));
    }
    Ok(out)
}

pub fn default_templates() -> BTreeMap<&'static str, &'static str> {
    let mut m = BTreeMap::new();
    m.insert("opportunity", OPPORTUNITY_TEMPLATE);
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_parses_cleanly() {
        let cfg = parse_config(DEFAULT_CONFIG).unwrap();
        assert_eq!(cfg.default_type, "task");
        assert_eq!(cfg.types.len(), 5);
        assert_eq!(cfg.get_type("area").unwrap().role, Role::Group);
        assert_eq!(cfg.get_type("area").unwrap().mark, "");
        assert_eq!(cfg.get_type("milestone").unwrap().mark, "◆");
        assert_eq!(cfg.state("task", "active"), State::Active);
        assert_eq!(cfg.state("task", "doing"), State::Active);
        assert_eq!(cfg.state("task", "archived"), State::Dropped);
        assert_eq!(cfg.state("task", "dropped"), State::Dropped);
    }

    #[test]
    fn explicit_empty_mark_on_group_is_respected() {
        let yaml = r#"
types:
  area:
    role: group
    mark: ""
    statuses: {active: active, archived: dropped}
"#;
        let cfg = parse_config(yaml).unwrap();
        assert_eq!(cfg.get_type("area").unwrap().mark, "");
    }
}
