//! REQ: API-002, OBS-010, OPS-011 (ADR-261, ADR-179, ADR-209, ADR-156) — the one list of what each
//! field of an alert destination is (`wayline_config::alert_fields`) is held to the type: a field
//! added to `AlertDestination` without an entry there fails these tests, and so does an entry for a
//! field the type no longer has. Every place that handles a destination's credentials reads that
//! list (the API's comparison, the administrator and folder rules, the check before sending, the
//! support package's table), so a new field is decided once.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{Value, json};
use wayline_config::AlertDestination;
use wayline_config::alert_fields::{
    ALERT_FIELDS, Placement, Support, count_placed, credential_file_names, names_placed,
};

/// The properties of `AlertDestination` in the generated JSON Schema, sorted.
fn schema_properties() -> Vec<String> {
    let schema = serde_json::to_value(wayline_config::json_schema()).unwrap();
    let defs = schema
        .get("$defs")
        .or_else(|| schema.get("definitions"))
        .expect("the schema has definitions");
    let mut props: Vec<String> = defs["AlertDestination"]["properties"]
        .as_object()
        .expect("AlertDestination has properties")
        .keys()
        .cloned()
        .collect();
    props.sort();
    props
}

/// The names in the declared list, sorted.
fn declared() -> Vec<String> {
    let mut names: Vec<String> = ALERT_FIELDS.iter().map(|f| f.name.to_owned()).collect();
    names.sort();
    names
}

/// REQ: API-002, OBS-010, OPS-011 — every field of an alert destination has one entry in the declared
/// list, once, and the list has no entry for a field the type does not have.
#[test]
fn api_002_every_field_of_an_alert_destination_is_classified() {
    let in_type = schema_properties();
    let in_list = declared();
    let unclassified: Vec<&String> = in_type.iter().filter(|p| !in_list.contains(p)).collect();
    let stale: Vec<&String> = in_list.iter().filter(|n| !in_type.contains(n)).collect();
    assert!(
        unclassified.is_empty() && stale.is_empty(),
        "wayline-config's alert_fields::ALERT_FIELDS has to name every field of AlertDestination \
         once: add an entry (its placement for the API, what the support package does with it, and \
         whether it names a credential file) for {unclassified:?}, and drop {stale:?}"
    );
    let mut once = in_list.clone();
    once.dedup();
    assert_eq!(once, in_list, "a field is listed twice");
    assert!(in_type.len() >= 11, "{in_type:?}");
}

/// REQ: API-002 (ADR-261) — each field is in exactly one of the three placements the API compares by,
/// and the constant arrays built from the list hold them in declaration order.
#[test]
fn api_002_the_placements_partition_the_fields() {
    let names = |p: Placement| -> Vec<&str> {
        ALERT_FIELDS
            .iter()
            .filter(|f| f.placement == p)
            .map(|f| f.name)
            .collect()
    };
    let (tuning, carriers, routing) = (
        names(Placement::Tuning),
        names(Placement::Carrier),
        names(Placement::Routing),
    );
    assert_eq!(
        tuning.len() + carriers.len() + routing.len(),
        ALERT_FIELDS.len()
    );
    assert_eq!(
        tuning,
        ["name"],
        "only the name may change beside a hidden address"
    );
    assert_eq!(carriers, ["url"], "the address holds the credential");
    assert_eq!(count_placed(Placement::Tuning), tuning.len());
    assert_eq!(count_placed(Placement::Carrier), carriers.len());
    assert_eq!(count_placed(Placement::Routing), routing.len());
    let built: [&str; 9] = names_placed(Placement::Routing);
    assert_eq!(built.as_slice(), routing.as_slice());
    // The address is the one field whose value is shown without its credentials, and the one the
    // support package reads as an address.
    for f in ALERT_FIELDS {
        assert_eq!(
            f.placement == Placement::Carrier,
            f.support == Support::Url,
            "{}: an address is a carrier",
            f.name
        );
    }
}

/// A value for `field` that deserializes: a path or a name as text, the recipients as a list.
fn sample(field: &str, list: bool) -> Value {
    match (field, list) {
        ("type", _) => json!("email"),
        (_, true) => json!(["a@example.com"]),
        _ => json!("/run/secrets/x"),
    }
}

/// REQ: OBS-010, API-002 (ADR-179) — the fields marked as naming a credential file are exactly the
/// ones the typed destination reports as credential files, each under its own name, and no other
/// field is reported as one.
#[test]
fn obs_010_the_credential_files_are_read_from_the_fields_that_name_them() {
    let files: Vec<&str> = credential_file_names().collect();
    assert_eq!(
        files,
        ["bot_token_file", "token_file", "password_file"],
        "the credential files, in declaration order"
    );
    for f in ALERT_FIELDS {
        let mut d = json!({ "name": "d", "type": "webhook", "url": "https://hook.example/x" });
        d[f.name] = sample(f.name, f.list);
        let d: AlertDestination = serde_json::from_value(d).unwrap();
        let reported: Vec<(&str, &str)> = d
            .credential_files()
            .map(|(name, path)| (name, path.as_str()))
            .collect();
        if f.file.is_some() {
            assert_eq!(
                reported,
                [(f.name, "/run/secrets/x")],
                "{}: its accessor reads another field",
                f.name
            );
        } else {
            assert!(
                reported.is_empty(),
                "{} is not marked as a credential file, and is reported as one: {reported:?}",
                f.name
            );
        }
    }
    let bare: AlertDestination =
        serde_json::from_value(json!({ "name": "d", "type": "webhook", "url": "https://h/x" }))
            .unwrap();
    assert_eq!(bare.credential_files().count(), 0);
}

/// REQ: OPS-011 (ADR-156) — a credential file's path and an account or chat that never leaves the
/// node are never shown as they are in the support package.
#[test]
fn ops_011_a_credential_is_never_plain_in_the_support_package() {
    for f in ALERT_FIELDS {
        if f.file.is_some() {
            assert!(
                matches!(f.support, Support::Scan | Support::Secret),
                "{}: a credential file's path is redacted or dropped",
                f.name
            );
        }
        if matches!(f.name, "chat_id" | "username") {
            assert_eq!(
                f.support,
                Support::Secret,
                "{}: the support package leaves it out",
                f.name
            );
        }
    }
}
