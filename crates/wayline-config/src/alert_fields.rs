//! REQ: API-002, OBS-010, OPS-011 (ADR-261, ADR-179, ADR-209, ADR-156) — the one list of what each
//! field of an alert destination is, wherever credentials are handled.
//!
//! [`ALERT_FIELDS`] is the one declared list. It is read by the API's comparison of a written
//! destination with the stored one (`wayline_api::secret_fields`), by the administrator rule and
//! the folder rule on a credential file (`wayline`'s `api_backend`), by the check before sending
//! and its fail-closed stand-in (`wayline`'s `alerts`), and by the support package's
//! classification (`wayline_support::classify`). A test in this crate walks the JSON Schema of
//! [`AlertDestination`] and fails when a field has no entry here (or an entry names a field the
//! type no longer has), so a field added later is a decision made in one place.

use crate::schema::AlertDestination;
use crate::types::SafeString;

/// How the API compares a destination that comes back from an editor with the stored one, and so
/// whether a stored address is put back (ADR-261).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// May change beside an address that is still hidden: the destination's name.
    Tuning,
    /// Holds a credential in its value: it is shown without it (`(hidden)`) and put back from the
    /// stored one when it comes back hidden.
    Carrier,
    /// Says what is sent where and how it is trusted: the kind, the files that hold a token or a
    /// password, the account and chat, the sender and recipients, the CA. A stored address is put back
    /// only while these are as stored. These fields are shown as they are: a change to one of them
    /// (a new recipient, a new chat) is then visible in a diff and in the audit trail.
    Routing,
}

/// What the support package (ADR-156) does with a field's value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Support {
    /// A fixed word (an enum): plain by its type, so it has no row in the support package's table.
    Word,
    /// Shown as it is: a name.
    Plain,
    /// Addresses, host names and paths: through the text redactor.
    Scan,
    /// An address: its credentials, path and query go, its host becomes a pseudonym.
    Url,
    /// Never leaves the node.
    Secret,
}

/// Where the typed destination keeps the path of the credential file a field names.
pub type FileOf = fn(&AlertDestination) -> Option<&SafeString>;

/// One field of an [`AlertDestination`] and what it is.
#[derive(Debug, Clone, Copy)]
pub struct AlertField {
    /// The field's name, as it is written in the configuration and the API.
    pub name: &'static str,
    /// How the API compares it (ADR-261).
    pub placement: Placement,
    /// What the support package does with it (ADR-156).
    pub support: Support,
    /// Whether it is a list of values (the support package's path ends in `[]`).
    pub list: bool,
    /// Set for a field that names a credential file, and says where the typed destination keeps
    /// that path. The node reads the file when it sends and passes what it holds to the
    /// destination (ADR-179): only an administrator sets one through the API, it has to be in a
    /// folder meant for secrets, and a destination whose file is not in one is not sent to unless
    /// this node's own sources define it.
    pub file: Option<FileOf>,
}

fn bot_token_file_of(d: &AlertDestination) -> Option<&SafeString> {
    d.bot_token_file.as_ref()
}

fn token_file_of(d: &AlertDestination) -> Option<&SafeString> {
    d.token_file.as_ref()
}

fn password_file_of(d: &AlertDestination) -> Option<&SafeString> {
    d.password_file.as_ref()
}

use Placement::{Carrier, Routing, Tuning};
use Support::{Plain, Scan, Secret, Url, Word};

/// Every field of an [`AlertDestination`], in the order the type declares them. The guard test
/// (`tests/alert_fields.rs`) holds this to the type's JSON Schema.
const FIELDS: [AlertField; 11] = [
    AlertField {
        name: "name",
        placement: Tuning,
        support: Plain,
        list: false,
        file: None,
    },
    AlertField {
        name: "type",
        placement: Routing,
        support: Word,
        list: false,
        file: None,
    },
    AlertField {
        name: "url",
        placement: Carrier,
        support: Url,
        list: false,
        file: None,
    },
    AlertField {
        name: "bot_token_file",
        placement: Routing,
        support: Scan,
        list: false,
        file: Some(bot_token_file_of),
    },
    AlertField {
        name: "chat_id",
        placement: Routing,
        support: Secret,
        list: false,
        file: None,
    },
    AlertField {
        name: "token_file",
        placement: Routing,
        support: Scan,
        list: false,
        file: Some(token_file_of),
    },
    AlertField {
        name: "from",
        placement: Routing,
        support: Scan,
        list: false,
        file: None,
    },
    AlertField {
        name: "to",
        placement: Routing,
        support: Scan,
        list: true,
        file: None,
    },
    AlertField {
        name: "username",
        placement: Routing,
        support: Secret,
        list: false,
        file: None,
    },
    AlertField {
        name: "password_file",
        placement: Routing,
        support: Scan,
        list: false,
        file: Some(password_file_of),
    },
    AlertField {
        name: "tls_ca",
        placement: Routing,
        support: Scan,
        list: false,
        file: None,
    },
];

/// Every field of an [`AlertDestination`] and what it is: the one list every place that handles a
/// destination's credentials reads.
pub static ALERT_FIELDS: &[AlertField] = &FIELDS;

const fn same(a: Placement, b: Placement) -> bool {
    a as u8 == b as u8
}

/// How many fields [`ALERT_FIELDS`] places as `placement`, for the length of a constant array.
#[must_use]
pub const fn count_placed(placement: Placement) -> usize {
    let mut found = 0;
    let mut i = 0;
    while i < FIELDS.len() {
        if same(FIELDS[i].placement, placement) {
            found += 1;
        }
        i += 1;
    }
    found
}

/// The names of the fields [`ALERT_FIELDS`] places as `placement`, in declaration order, as a
/// constant array (`N` is [`count_placed`] of the same placement: a mismatch does not compile).
#[must_use]
pub const fn names_placed<const N: usize>(placement: Placement) -> [&'static str; N] {
    let mut out = [""; N];
    let mut found = 0;
    let mut i = 0;
    while i < FIELDS.len() {
        if same(FIELDS[i].placement, placement) {
            out[found] = FIELDS[i].name;
            found += 1;
        }
        i += 1;
    }
    assert!(found == N, "N is not the number of fields placed there");
    out
}

/// The names of the fields that name a credential file, in declaration order.
pub fn credential_file_names() -> impl Iterator<Item = &'static str> {
    ALERT_FIELDS
        .iter()
        .filter(|f| f.file.is_some())
        .map(|f| f.name)
}

impl AlertDestination {
    /// The credential files this destination names: the field and the path, in declaration order.
    pub fn credential_files(&self) -> impl Iterator<Item = (&'static str, &SafeString)> + '_ {
        ALERT_FIELDS.iter().filter_map(move |f| {
            f.file
                .and_then(|file_of| file_of(self))
                .map(|path| (f.name, path))
        })
    }
}
