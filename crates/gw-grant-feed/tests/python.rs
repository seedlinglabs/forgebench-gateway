//! The same random snapshots for `LeasedClientKeys` in Python, through the code of the guide.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, missing_docs)]

mod common;
use common::*;
use gw_grant_feed::Grants;
use rand::{Rng, SeedableRng, rngs::StdRng};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;

/// Something wrong in one field, or right in an unusual way. No repeats of a digest and no
/// unknown fields: Python takes those, and this crate refuses them on purpose.
fn odd(rng: &mut StdRng, grant: &mut Value) {
    let (field, value) = match rng.random_range(0..12) {
        0 => ("client_id", json!("\u{1f} \u{a0}")),
        1 => ("client_id", json!("")),
        2 => ("client_id", json!("\u{200b}")),
        3 => ("models", json!([])),
        4 => ("models", json!(["m", "m", "é"])),
        5 => ("models", json!([""])),
        6 => ("operations", json!([])),
        7 => ("operations", json!(["/"])),
        8 => ("operations", json!(["x"])),
        9 => ("expires_at", json!(-5)),
        10 => ("expires_at", json!(1.0)),
        _ => ("expires_at", json!(null)),
    };
    grant[field] = value;
}

#[test]
#[ignore = "needs the Python gateway"]
fn as_python() {
    let oracle = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/py/oracle.py");
    let mut python = Command::new("python3")
        .arg(oracle)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (mut to, mut from) =
        (python.stdin.take().unwrap(), BufReader::new(python.stdout.take().unwrap()));
    let mut rng = StdRng::seed_from_u64(30);
    let clock = Hands::new();
    let grants = Grants::new(7, 1000, clock.clone() as Arc<_>);
    let keys: Vec<String> = (0..12).map(|i| hex(&sha(&i.to_string()))).collect();
    let (mut revision, mut applied, mut refused, mut late, mut lapsed) = (0i64, 0, 0, 0, 0);
    for _ in 0..4000 {
        clock.pass(rng.random_range(0..2_500));
        let now = clock.wall.load(SeqCst) as f64 / 1000.0;
        let mut list = Vec::new();
        for (i, key) in keys.iter().enumerate() {
            if rng.random_bool(0.5) {
                let mut one = grant(&i.to_string(), ["a", "b"][rng.random_range(0..2)]);
                one["digest"] = if rng.random() { key.to_uppercase() } else { key.clone() }.into();
                if rng.random_bool(0.05) {
                    odd(&mut rng, &mut one);
                }
                list.push(one);
            }
        }
        let next = revision + rng.random_range(-1..4);
        let issued = now as i64 + [1, 0, 0, 0, -1, -2, -6, -7, -9][rng.random_range(0..9)];
        let snapshot = json!({"revision": next, "issued_at": issued, "grants": list});
        let case = json!({"now": now, "snapshot": snapshot, "look": keys});
        // Python has no such rule. There it would end the lease that is running.
        let text = snapshot.to_string();
        let ours = gw_grant_feed::read_snapshot(text.as_bytes(), 1000).ok().map(|snapshot| {
            grants.replace(&grants.status().state, snapshot).map(|_| ()).map_err(|r| r.code)
        });
        if ours == Some(Err("too_old")) {
            late += 1;
            continue;
        }
        writeln!(to, "{case}").unwrap();
        let mut line = String::new();
        from.read_line(&mut line).unwrap();
        let theirs: Value = serde_json::from_str(&line).unwrap();
        let ours_applied = match ours {
            Some(Ok(())) => json!(true),
            Some(Err("revision")) => json!(false),
            _ => json!(null),
        };
        assert_eq!(ours_applied, theirs[0], "{case}");
        if ours_applied == json!(true) {
            revision = next;
            applied += 1;
        } else {
            refused += 1;
        }
        for (key, theirs) in keys.iter().zip(theirs[1].as_array().unwrap()) {
            let digest: Vec<u8> = (0..64)
                .step_by(2)
                .map(|i| u8::from_str_radix(&key[i..i + 2], 16).unwrap())
                .collect();
            let found = match look(&grants, &digest.try_into().unwrap()) {
                Err(_) => {
                    lapsed += 1;
                    json!("unavailable")
                }
                Ok(None) => json!(null),
                Ok(Some(caller)) => {
                    let sorted = |set: &std::collections::HashSet<String>| {
                        let mut names: Vec<_> = set.iter().cloned().collect();
                        names.sort_unstable();
                        names
                    };
                    json!([
                        *caller.client.unwrap(),
                        sorted(&caller.models),
                        sorted(&caller.operations.unwrap()),
                        caller.expires_at
                    ])
                }
            };
            assert_eq!(&found, theirs, "{case}");
        }
    }
    println!("{applied} applied, {refused} refused, {late} late, {lapsed} lookups without a lease");
    assert!(applied > 800 && refused > 500 && late > 50 && lapsed > 50);
    drop(to);
    python.wait().unwrap();
}

/// Random changes against a plain map, with the digests crowded into few parts.
#[test]
fn as_a_map() {
    let mut rng = StdRng::seed_from_u64(31);
    let lab = Lab::new();
    let digest = |i: usize| {
        let mut digest = [0u8; 32];
        digest[1] = (i as u8 & 3) << 4;
        digest[31] = i as u8;
        digest
    };
    let mut model = std::collections::HashMap::<usize, String>::new();
    lab.put(1, &[]);
    let mut done = 0;
    for step in 0..3000u64 {
        let mut lists = json!({"add": [], "change": [], "revoke": []});
        let mut next = model.clone();
        let mut good = true;
        for i in 0..60 {
            if !rng.random_bool(0.1) {
                continue;
            }
            let there = next.contains_key(&i);
            let mistake = rng.random_bool(0.004);
            let mut one = grant("", &format!("c{step}"));
            one["digest"] = hex(&digest(i)).into();
            if there && rng.random() {
                lists["revoke"].as_array_mut().unwrap().push(one["digest"].clone());
                next.remove(&i);
                continue;
            }
            let list = if there != mistake { "change" } else { "add" };
            good &= !mistake;
            lists[list].as_array_mut().unwrap().push(one);
            next.insert(i, format!("c{step}"));
        }
        let revision = lab.grants.status().revision.unwrap();
        let answer = lab.patch(revision, revision + 1, lists);
        assert_eq!(answer.0, if good { 200 } else { 409 }, "{answer:?}");
        if good {
            model = next;
            done += 1;
        }
        assert_eq!(lab.grants.status().count, model.len());
        for i in 0..60 {
            let found = look(&lab.grants, &digest(i)).unwrap();
            assert_eq!(found.and_then(|c| c.client).as_deref(), model.get(&i).map(String::as_str));
        }
    }
    assert!((2000..3000).contains(&done), "{done}");
}
