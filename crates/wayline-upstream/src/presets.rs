//! Built-in upstream presets (REQ: UPS-004, `spec/04` §3).
//!
//! The catalog (`presets/upstreams.toml`) is compiled in. A preset is never referenced from
//! config: [`Preset::expand`] turns it into explicit `[[upstream]]` entries plus a group, so the
//! running config always shows exactly what's being used.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::endpoint::{Endpoint, Host, Protocol};

const CATALOG: &str = include_str!("../../../presets/upstreams.toml");

/// What a resolver filters on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Filtering {
    None,
    Malware,
    Family,
    Ads,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresetEndpoint {
    pub url: String,
    #[serde(default)]
    pub tls_server_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preset {
    pub id: String,
    pub name: String,
    pub homepage: String,
    /// Incumbents that offer this preset ("pihole", "technitium").
    pub sources: Vec<String>,
    pub filtering: Filtering,
    pub dnssec: bool,
    pub ecs: bool,
    /// Placeholders used in URLs as `{name}`.
    #[serde(default)]
    pub params: Vec<String>,
    pub endpoint: Vec<PresetEndpoint>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    preset: Vec<Preset>,
}

/// The compiled-in catalog. Errors only if the shipped file is malformed (caught by tests).
pub fn catalog() -> Result<&'static [Preset], String> {
    static PARSED: OnceLock<Result<Vec<Preset>, String>> = OnceLock::new();
    PARSED
        .get_or_init(|| {
            toml::from_str::<Catalog>(CATALOG)
                .map(|c| c.preset)
                .map_err(|e| format!("presets/upstreams.toml: {e}"))
        })
        .as_deref()
        .map_err(Clone::clone)
}

/// Looks a preset up by ID.
pub fn find(id: &str) -> Option<&'static Preset> {
    catalog().ok()?.iter().find(|p| p.id == id)
}

/// One expanded `[[upstream]]` entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExpandedUpstream {
    pub name: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_server_name: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub bootstrap: Vec<String>,
}

/// One expanded `[[upstream_group]]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExpandedGroup {
    pub name: String,
    pub members: Vec<String>,
    pub strategy: String,
}

/// Result of expanding a preset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Expansion {
    pub upstream: Vec<ExpandedUpstream>,
    pub upstream_group: Vec<ExpandedGroup>,
    /// Endpoints left out, with the reason (unsupported protocol, IPv6 disabled, ...).
    #[serde(skip)]
    pub skipped: Vec<(String, String)>,
}

impl Expansion {
    /// Ready-to-paste `wayline.toml` snippet.
    pub fn to_toml(&self) -> Result<String, String> {
        toml::to_string(self).map_err(|e| e.to_string())
    }
}

/// An endpoint after parameter substitution, with its parsed form or why it can't be used.
pub type ResolvedEndpoint = (PresetEndpoint, Result<Endpoint, String>);

/// Options for [`Preset::expand`].
#[derive(Clone, Debug, Default)]
pub struct ExpandOptions {
    /// Only these protocols (empty = every supported one).
    pub protocols: Vec<Protocol>,
    /// Values for the preset's `params`.
    pub params: BTreeMap<String, String>,
    /// Leave out IPv6 endpoints.
    pub no_ipv6: bool,
    /// Group name (default: the preset ID).
    pub group: Option<String>,
}

fn valid_param(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 64
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Preset {
    /// Endpoints after substituting parameters, paired with their parsed form (or why not).
    pub fn endpoints(
        &self,
        params: &BTreeMap<String, String>,
    ) -> Result<Vec<ResolvedEndpoint>, String> {
        let missing: Vec<_> = self
            .params
            .iter()
            .filter(|p| !params.contains_key(*p))
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "preset `{}` needs: {}",
                self.id,
                missing
                    .iter()
                    .map(|p| format!("--param {p}=..."))
                    .collect::<Vec<_>>()
                    .join(" ")
            ));
        }
        let mut out = Vec::new();
        for ep in &self.endpoint {
            let mut url = ep.url.clone();
            for name in &self.params {
                let v = &params[name];
                if !valid_param(v) {
                    return Err(format!(
                        "parameter `{name}`: only letters, digits, `-`, `_` allowed"
                    ));
                }
                url = url.replace(&format!("{{{name}}}"), v);
            }
            let parsed = Endpoint::parse(&url);
            out.push((
                PresetEndpoint {
                    url,
                    tls_server_name: ep.tls_server_name.clone(),
                },
                parsed,
            ));
        }
        Ok(out)
    }

    /// Plain IPv4 addresses this provider publishes, used as bootstrap for its hostnames.
    fn own_bootstrap(&self) -> Vec<String> {
        self.endpoint
            .iter()
            .filter_map(|e| Endpoint::parse(&e.url).ok())
            .filter(|e| e.protocol == Protocol::Udp)
            .filter_map(|e| match e.host {
                Host::Ip(ip) if ip.is_ipv4() => Some(ip.to_string()),
                _ => None,
            })
            .take(2)
            .collect()
    }

    /// Expands into explicit upstreams and one `fastest` group.
    pub fn expand(&self, opts: &ExpandOptions) -> Result<Expansion, String> {
        let bootstrap = self.own_bootstrap();
        let group = opts.group.clone().unwrap_or_else(|| self.id.clone());
        let mut upstream = Vec::new();
        let mut skipped = Vec::new();
        let mut counters: BTreeMap<Protocol, usize> = BTreeMap::new();
        for (ep, parsed) in self.endpoints(&opts.params)? {
            let parsed = match parsed {
                Ok(p) => p,
                Err(e) => {
                    skipped.push((ep.url, e));
                    continue;
                }
            };
            if !opts.protocols.is_empty() && !opts.protocols.contains(&parsed.protocol) {
                continue;
            }
            if opts.no_ipv6 && matches!(parsed.host, Host::Ip(ip) if ip.is_ipv6()) {
                skipped.push((ep.url, "IPv6 disabled".into()));
                continue;
            }
            let n = counters.entry(parsed.protocol).or_insert(0);
            *n += 1;
            upstream.push(ExpandedUpstream {
                name: format!("{}-{}-{n}", self.id, parsed.protocol),
                url: ep.url,
                tls_server_name: ep.tls_server_name,
                bootstrap: if matches!(parsed.host, Host::Name(_)) {
                    bootstrap.clone()
                } else {
                    Vec::new()
                },
            });
        }
        if upstream.is_empty() {
            return Err(format!(
                "preset `{}`: no usable endpoints for the chosen options",
                self.id
            ));
        }
        let members = upstream.iter().map(|u| u.name.clone()).collect();
        Ok(Expansion {
            upstream,
            upstream_group: vec![ExpandedGroup {
                name: group,
                members,
                strategy: "fastest".into(),
            }],
            skipped,
        })
    }

    /// Protocols this preset offers (whether or not Wayline supports them yet).
    pub fn protocols(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .endpoint
            .iter()
            .filter_map(|e| e.url.split_once("://").map(|(s, _)| s.to_string()))
            .collect();
        v.dedup();
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ups_004_catalog_parses_and_ids_are_unique() {
        let c = catalog().unwrap();
        let mut ids: Vec<_> = c.iter().map(|p| p.id.as_str()).collect();
        ids.sort_unstable();
        let n = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), n, "duplicate preset ids");
    }

    #[test]
    fn ups_004_every_pihole_preset_is_present() {
        // The Pi-hole web UI's upstream presets.
        for id in [
            "google",
            "opendns",
            "level3",
            "comodo",
            "quad9",
            "quad9-unfiltered",
            "quad9-ecs",
            "cloudflare",
        ] {
            let p = find(id).unwrap_or_else(|| panic!("missing Pi-hole preset {id}"));
            assert!(
                p.sources.iter().any(|s| s == "pihole"),
                "{id} should be tagged pihole"
            );
        }
    }

    #[test]
    fn ups_004_common_technitium_providers_are_present() {
        for id in [
            "cloudflare",
            "google",
            "quad9",
            "adguard",
            "nextdns",
            "mullvad",
            "controld",
        ] {
            assert!(find(id).is_some(), "missing {id}");
        }
    }

    #[test]
    fn ups_004_every_endpoint_parses_or_is_a_known_future_protocol() {
        for p in catalog().unwrap() {
            let params = p
                .params
                .iter()
                .map(|k| (k.clone(), "abc123".to_string()))
                .collect();
            for (ep, parsed) in p.endpoints(&params).unwrap() {
                match parsed {
                    Ok(e) => {
                        if e.protocol == Protocol::Tls && matches!(e.host, Host::Ip(_)) {
                            assert!(
                                ep.tls_server_name.is_some(),
                                "{}: IP DoT needs tls_server_name",
                                ep.url
                            );
                        }
                    }
                    Err(err) => assert!(ep.url.starts_with("quic://"), "{}: {err}", ep.url),
                }
            }
        }
    }

    #[test]
    fn ups_004_expansion_is_valid_config() {
        let exp = find("quad9")
            .unwrap()
            .expand(&ExpandOptions::default())
            .unwrap();
        assert!(exp.upstream.iter().any(|u| u.url.starts_with("tls://")));
        let doh = exp
            .upstream
            .iter()
            .find(|u| u.url.starts_with("https://"))
            .unwrap();
        assert_eq!(
            doh.bootstrap,
            vec!["9.9.9.9", "149.112.112.112"],
            "own IPs bootstrap own hostnames"
        );
        let text = exp.to_toml().unwrap();
        let loaded = wayline_config::Loader::new()
            .toml_str("preset.toml", text.clone())
            .env(Vec::<(String, String)>::new())
            .load()
            .unwrap_or_else(|e| panic!("{e:?}\n{text}"));
        assert_eq!(loaded.config.upstream_group[0].name.as_str(), "quad9");
    }

    #[test]
    fn ups_004_templated_presets_need_params_and_include_doq() {
        let p = find("nextdns").unwrap();
        assert!(
            p.expand(&ExpandOptions::default())
                .unwrap_err()
                .contains("--param profile=")
        );
        let mut opts = ExpandOptions::default();
        opts.params.insert("profile".into(), "a1b2c3".into());
        let exp = p.expand(&opts).unwrap();
        assert_eq!(exp.upstream[0].url, "tls://a1b2c3.dns.nextdns.io");
        // UPS-002 (T7.7) — DoQ endpoints expand like the rest.
        assert!(exp.skipped.is_empty(), "{:?}", exp.skipped);
        assert!(
            exp.upstream
                .iter()
                .any(|u| u.url == "quic://a1b2c3.dns.nextdns.io")
        );
        opts.params.insert("profile".into(), "bad/../x".into());
        assert!(p.expand(&opts).is_err(), "parameters are validated");
    }

    #[test]
    fn ups_004_protocol_filter_and_ipv6_toggle() {
        let opts = ExpandOptions {
            protocols: vec![Protocol::Udp],
            no_ipv6: true,
            ..ExpandOptions::default()
        };
        let exp = find("cloudflare").unwrap().expand(&opts).unwrap();
        assert_eq!(exp.upstream.len(), 2);
        assert!(exp.upstream.iter().all(|u| u.url.starts_with("udp://1.")));
    }

    #[test]
    fn ups_004_names_are_unique() {
        let c = catalog().unwrap();
        let mut names: Vec<_> = c.iter().map(|p| p.name.as_str()).collect();
        names.sort_unstable();
        let n = names.len();
        names.dedup();
        assert_eq!(names.len(), n, "duplicate preset names");
    }

    fn urls(p: &Preset) -> Vec<&str> {
        p.endpoint.iter().map(|e| e.url.as_str()).collect()
    }

    #[test]
    fn ups_004_alidns_lists_the_documented_free_service_addresses() {
        let p = find("alidns").expect("missing alidns");
        // Plain DNS only: the addresses the provider documents for its free service.
        assert_eq!(
            urls(p),
            [
                "udp://223.5.5.5",
                "udp://223.6.6.6",
                "udp://[2400:3200::1]",
                "udp://[2400:3200:baba::1]",
            ]
        );
        assert_eq!(p.filtering, Filtering::None);
        assert_eq!(p.params, Vec::<String>::new());
        // The name states the operator only; the homepage is the provider's notice for the free
        // service.
        assert_eq!(p.name, "AliDNS (Alibaba Cloud)");
        assert_eq!(
            p.homepage,
            "https://www.alibabacloud.com/help/en/dns/free-service-disclaimer"
        );
        // Not stated in the documentation: neither claimed.
        assert!(!p.dnssec && !p.ecs);
    }

    #[test]
    fn ups_004_alidns_has_no_encrypted_endpoint() {
        let p = find("alidns").unwrap();
        assert_eq!(p.protocols(), ["udp"]);
        // Asking for encrypted endpoints only is an error, never a fall back to plain DNS.
        let encrypted = ExpandOptions {
            protocols: vec![Protocol::Tls, Protocol::Https],
            ..ExpandOptions::default()
        };
        assert_eq!(
            p.expand(&encrypted).unwrap_err(),
            "preset `alidns`: no usable endpoints for the chosen options"
        );
        // Plain DNS is what the preset offers.
        let plain = ExpandOptions {
            protocols: vec![Protocol::Udp],
            ..ExpandOptions::default()
        };
        assert_eq!(p.expand(&plain).unwrap().upstream.len(), 4);
    }

    #[test]
    fn ups_004_dnspod_lists_the_documented_public_dns_endpoints() {
        let p = find("dnspod").expect("missing dnspod");
        assert_eq!(
            urls(p),
            [
                "udp://119.29.29.29",
                "udp://[2402:4e00::]",
                "udp://[2402:4e00:1::]",
                "tls://dot.pub",
                "https://doh.pub/dns-query",
            ]
        );
        assert_eq!(p.filtering, Filtering::None);
        assert_eq!(p.params, Vec::<String>::new());
        assert!(p.name.contains("mainland China"), "{}", p.name);
        // The documentation says its resolvers support ECS; it says nothing about DNSSEC.
        assert!(p.ecs && !p.dnssec);
    }

    #[test]
    fn ups_004_dnspod_encrypted_only_gives_dot_and_doh() {
        let p = find("dnspod").unwrap();
        // Without a protocol choice the group holds the plain addresses next to the encrypted ones.
        let all = p.expand(&ExpandOptions::default()).unwrap();
        let all_urls: Vec<&str> = all.upstream.iter().map(|u| u.url.as_str()).collect();
        assert_eq!(
            all_urls,
            [
                "udp://119.29.29.29",
                "udp://[2402:4e00::]",
                "udp://[2402:4e00:1::]",
                "tls://dot.pub",
                "https://doh.pub/dns-query",
            ]
        );
        // `--proto tls,https` keeps the two encrypted endpoints, bootstrapped as before.
        let opts = ExpandOptions {
            protocols: vec![Protocol::Tls, Protocol::Https],
            ..ExpandOptions::default()
        };
        let enc = p.expand(&opts).unwrap();
        let enc_urls: Vec<&str> = enc.upstream.iter().map(|u| u.url.as_str()).collect();
        assert_eq!(enc_urls, ["tls://dot.pub", "https://doh.pub/dns-query"]);
        assert!(enc.upstream.iter().all(|u| u.bootstrap == ["119.29.29.29"]));
    }

    #[test]
    fn ups_004_alidns_and_dnspod_expand_to_valid_config() {
        // (preset, number of transports it offers, number of hostname endpoints)
        for (id, transports, hostnames) in [("alidns", 1, 0), ("dnspod", 3, 2)] {
            let p = find(id).unwrap();
            let exp = p.expand(&ExpandOptions::default()).unwrap();
            assert!(exp.skipped.is_empty(), "{id}: {:?}", exp.skipped);
            // One group named after the preset, every endpoint a member.
            assert_eq!(exp.upstream_group[0].name, id);
            assert_eq!(exp.upstream_group[0].members.len(), exp.upstream.len());
            // Only hostname endpoints are bootstrapped, from the provider's own IPv4 address.
            let bootstrapped: Vec<_> = exp
                .upstream
                .iter()
                .filter(|u| !u.bootstrap.is_empty())
                .collect();
            assert_eq!(bootstrapped.len(), hostnames, "{id}");
            if id == "dnspod" {
                assert!(bootstrapped.iter().all(|u| u.bootstrap == ["119.29.29.29"]));
                // Names on the certificate are the host names themselves: no pinned name.
                assert!(exp.upstream.iter().all(|u| u.tls_server_name.is_none()));
            }
            let text = exp.to_toml().unwrap();
            let loaded = wayline_config::Loader::new()
                .toml_str("preset.toml", text.clone())
                .env(Vec::<(String, String)>::new())
                .load()
                .unwrap_or_else(|e| panic!("{id}: {e:?}\n{text}"));
            assert_eq!(loaded.config.upstream_group[0].name.as_str(), id);
            // IPv6 off leaves the IPv4 and hostname endpoints.
            let opts = ExpandOptions {
                no_ipv6: true,
                ..ExpandOptions::default()
            };
            let v4 = p.expand(&opts).unwrap();
            assert_eq!(v4.upstream.len(), exp.upstream.len() - 2, "{id}");
            let schemes: std::collections::BTreeSet<_> = p.protocols().into_iter().collect();
            assert_eq!(schemes.len(), transports, "{id}: {schemes:?}");
        }
    }
}
