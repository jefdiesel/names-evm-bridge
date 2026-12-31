// SPDX-License-Identifier: MIT OR Apache-2.0
//! No call an installed version offered, and no feature word the Names app reads, goes away unnoticed
//! (`testdata/kept-calls.json`; 0.2.3 lacked nine calls Names 0.26.7 makes).

use super::*;

fn kept() -> Value {
    serde_json::from_str(include_str!("../testdata/kept-calls.json")).unwrap()
}

/// The calls of the module trait: name and number of arguments.
fn offered() -> std::collections::HashMap<String, usize> {
    let src = include_str!("lib.rs");
    let at = src.find("pub trait LezBridgeModule").unwrap();
    let body = &src[at..at + src[at..].find("\n}\n").unwrap()];
    body.lines()
        .filter_map(|l| l.trim().strip_prefix("fn "))
        .filter_map(|l| {
            let (name, rest) = l.split_once("(&mut self")?;
            let args = rest.split_once(')')?.0;
            Some((name.to_owned(), args.matches(':').count()))
        })
        .collect()
}

#[test]
fn every_call_of_the_installed_versions_is_still_offered() {
    let (list, have) = (kept(), offered());
    let methods = list["methods"].as_object().unwrap();
    assert!(methods.len() > 90 && have.len() >= methods.len(), "{} listed, {} offered", methods.len(), have.len());
    let gone: Vec<String> = methods.iter().filter(|(m, n)| have.get(*m).map(|x| *x as u64) != n.as_u64()).map(|(m, n)| format!("{m}/{n}")).collect();
    assert!(gone.is_empty(), "calls gone or with other arguments: {gone:?}");
}

#[test]
fn every_feature_word_names_reads_is_said_or_its_absence_has_a_reason() {
    let list = kept();
    for f in list["features_names_reads"].as_array().unwrap() {
        assert!(FEATURES.contains(&f.as_str().unwrap()), "{f}");
    }
    for (f, why) in list["not_offered"].as_object().unwrap() {
        assert!(!FEATURES.contains(&f.as_str()) && why.as_str().unwrap().len() > 20, "{f}");
    }
}
