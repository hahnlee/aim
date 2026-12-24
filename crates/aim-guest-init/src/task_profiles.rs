//! The task profiles of `task_profiles.json`, which a service's
//! `task_profiles` line names (libprocessgroup's `TaskProfiles`).

use std::collections::BTreeMap;
use std::path::PathBuf;

use aim_storage::cgroup_v1::Controller;
use serde_json::Value;

use crate::paths::{MapKind, PathMap};
use aim_android_init::ImageRoot;

/// A group a service's process is put in before it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Join {
    pub controller: Controller,
    /// Host directories of the hierarchy and of the group in it.
    pub root: PathBuf,
    pub group: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    JoinCgroup { controller: String, path: String },
    Other(String),
}

#[derive(Clone, Debug, Default)]
pub struct TaskProfiles {
    profiles: BTreeMap<String, Vec<Action>>,
    aggregates: BTreeMap<String, Vec<String>>,
}

impl TaskProfiles {
    /// The system's profiles, then the vendor's, which replace those of the
    /// same name.
    pub fn load(image: &ImageRoot) -> Result<Self, String> {
        let mut loaded = Self::default();
        for file in [
            "/system/etc/task_profiles.json",
            "/vendor/etc/task_profiles.json",
        ] {
            match image.read(file) {
                Ok(bytes) => loaded.add(&bytes).map_err(|e| format!("{file}: {e}"))?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("{file}: {error}")),
            }
        }
        Ok(loaded)
    }

    fn add(&mut self, json: &[u8]) -> Result<(), String> {
        let json: Value = serde_json::from_slice(json).map_err(|e| e.to_string())?;
        let list = |value: &Value, key: &str| -> Vec<Value> {
            value[key].as_array().cloned().unwrap_or_default()
        };
        let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
        for profile in list(&json, "Profiles") {
            let actions = list(&profile, "Actions")
                .iter()
                .map(|action| match action["Name"].as_str() {
                    Some("JoinCgroup") => Action::JoinCgroup {
                        controller: text(&action["Params"]["Controller"]),
                        path: text(&action["Params"]["Path"]),
                    },
                    _ => Action::Other(text(&action["Name"])),
                })
                .collect();
            self.profiles.insert(text(&profile["Name"]), actions);
        }
        for aggregate in list(&json, "AggregateProfiles") {
            let names = list(&aggregate, "Profiles").iter().map(text).collect();
            self.aggregates.insert(text(&aggregate["Name"]), names);
        }
        Ok(())
    }

    /// `SetProcessProfiles`: the groups the profiles `names` join, in order,
    /// and what of them cannot be applied, which stops none of the others.
    pub fn resolve(&self, names: &[String], map: &PathMap) -> (Vec<Join>, Vec<String>) {
        let mut joins = Vec::new();
        let mut failed = Vec::new();
        for name in names {
            self.resolve_one(name, map, &mut Vec::new(), &mut joins, &mut failed);
        }
        (joins, failed)
    }

    fn resolve_one<'a>(
        &'a self,
        name: &'a str,
        map: &PathMap,
        within: &mut Vec<&'a str>,
        joins: &mut Vec<Join>,
        failed: &mut Vec<String>,
    ) {
        if let Some(names) = self.aggregates.get(name) {
            if within.contains(&name) {
                failed.push(format!("aggregate task profile {name} contains itself"));
                return;
            }
            within.push(name);
            for name in names {
                self.resolve_one(name, map, within, joins, failed);
            }
            within.pop();
            return;
        }
        let Some(actions) = self.profiles.get(name) else {
            failed.push(format!("no task profile {name}"));
            return;
        };
        for action in actions {
            match action {
                Action::JoinCgroup { controller, path } => match hierarchy(map, controller) {
                    Some((controller, root)) => joins.push(Join {
                        controller,
                        group: root.join(path.trim_start_matches('/')),
                        root,
                    }),
                    None => failed.push(format!(
                        "task profile {name}: controller {controller} is not mounted"
                    )),
                },
                Action::Other(action) => {
                    failed.push(format!("task profile {name}: {action} is not supported"));
                }
            }
        }
    }
}

/// The mounted v1 hierarchy of the controller `name`.
fn hierarchy(map: &PathMap, name: &str) -> Option<(Controller, PathBuf)> {
    map.entries().iter().find_map(|entry| match entry.kind {
        MapKind::Cgroup(controller) if controller.name() == name => {
            Some((controller, entry.host.clone()))
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::MapEntry;

    fn map() -> PathMap {
        let entry = |controller: Controller| MapEntry {
            guest: format!("/dev/{}", controller.name()),
            host: PathBuf::from("/run").join(controller.name()),
            kind: MapKind::Cgroup(controller),
        };
        PathMap::new("/image", Controller::ALL.map(entry).to_vec())
    }

    fn profiles() -> TaskProfiles {
        let mut profiles = TaskProfiles::default();
        profiles
            .add(
                br#"{
  "Profiles": [
    { "Name": "Low", "Actions": [
      { "Name": "JoinCgroup", "Params": { "Controller": "cpuset", "Path": "system-background" } } ] },
    { "Name": "Io", "Actions": [
      { "Name": "JoinCgroup", "Params": { "Controller": "blkio", "Path": "" } } ] },
    { "Name": "Memory", "Actions": [
      { "Name": "JoinCgroup", "Params": { "Controller": "memory", "Path": "system" } } ] },
    { "Name": "Slack", "Actions": [
      { "Name": "SetTimerSlack", "Params": { "Slack": "50000" } } ] }
  ],
  "AggregateProfiles": [
    { "Name": "Ota", "Profiles": [ "Slack", "Low", "Io" ] },
    { "Name": "Nested", "Profiles": [ "Ota" ] },
    { "Name": "Loop", "Profiles": [ "Loop", "Low" ] }
  ]
}"#,
            )
            .unwrap();
        profiles
    }

    fn join(controller: Controller, group: &str) -> Join {
        Join {
            controller,
            root: PathBuf::from("/run").join(controller.name()),
            group: PathBuf::from("/run").join(group),
        }
    }

    #[test]
    fn a_failed_profile_stops_none_of_the_others() {
        let names = ["Missing", "Memory", "Low"].map(String::from);
        let (joins, failed) = profiles().resolve(&names, &map());
        assert_eq!(
            joins,
            [join(Controller::Cpuset, "cpuset/system-background")]
        );
        assert_eq!(
            failed,
            [
                "no task profile Missing",
                "task profile Memory: controller memory is not mounted"
            ]
        );
    }

    #[test]
    fn aggregates_apply_their_profiles_in_order() {
        let low = join(Controller::Cpuset, "cpuset/system-background");
        let (joins, failed) = profiles().resolve(&["Nested".into()], &map());
        assert_eq!(joins, [low.clone(), join(Controller::Blkio, "blkio")]);
        assert_eq!(
            failed,
            ["task profile Slack: SetTimerSlack is not supported"]
        );
        let (joins, failed) = profiles().resolve(&["Loop".into()], &map());
        assert_eq!(joins, [low]);
        assert_eq!(failed, ["aggregate task profile Loop contains itself"]);
    }

    #[test]
    fn the_vendors_profile_replaces_the_systems() {
        let mut profiles = profiles();
        profiles
            .add(br#"{ "Profiles": [ { "Name": "Low", "Actions": [] } ] }"#)
            .unwrap();
        assert_eq!(
            profiles.resolve(&["Low".into()], &map()),
            (Vec::new(), Vec::new())
        );
    }
}
