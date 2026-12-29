//! The look at a slot directory that Python wrote.
#![cfg(not(gw_loom))]

mod common;
use common::*;
use gw_store_local::SlotDirectory;
use serde_json::json;
use std::collections::BTreeMap;
use std::os::unix::fs::DirBuilderExt;

type Caps = Option<BTreeMap<String, u64>>;

#[test]
#[ignore = "needs the Python gateway"]
fn recognises_pythons_policy() {
    let directory = Directory::new("slots");
    let mut oracle = Oracle::start();
    let mut random = Random(8);
    let mut same = 0;
    for episode in 0..300 {
        let mut caps = |names: &[&str]| -> Caps {
            random.chance(70).then(|| {
                names
                    .iter()
                    .map(|name| (name.to_string(), random.below(5)))
                    .filter(|(_, cap)| *cap > 0)
                    .collect()
            })
        };
        let (clients, teams) = (caps(&CLIENTS[..6]), caps(&TEAMS));
        let mut membership = BTreeMap::new();
        for id in &CLIENTS[..6] {
            let team = *random.pick(&TEAMS);
            if teams.as_ref().is_none_or(|teams| teams.contains_key(team)) {
                membership.insert(id.to_string(), team.to_string());
            }
        }
        let path = directory.file(&episode.to_string());
        std::fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        let read = |clients: &Caps, teams: &Caps| {
            SlotDirectory::read(&path, clients.as_ref(), teams.as_ref(), &membership).unwrap()
        };
        assert_eq!(read(&clients, &teams), SlotDirectory::Unused);
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0, "reading must not write");
        let python = oracle.ask(json!({
            "op": "slots", "store": "s", "clients": clients, "teams": teams,
            "membership": membership, "directory": path,
        }));
        assert_eq!(python, json!({}));
        assert_eq!(read(&clients, &teams), SlotDirectory::SamePolicy);
        same += 1;
        let mut other = clients.clone().unwrap_or_default();
        other.insert("new".into(), 1);
        assert_eq!(read(&Some(other), &teams), SlotDirectory::OtherPolicy);
    }
    println!("slot directories: {same} recognised");
    let relative = SlotDirectory::read("slots".as_ref(), None, None, &BTreeMap::new());
    assert!(relative.is_err());
}
