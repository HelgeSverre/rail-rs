//! Data residency: which countries a destination URL may travel to on its way through RAIL.
//!
//! Shortening a URL hands it to every vendor in the tier, and to every vendor of every nested
//! tier. `--jurisdiction eu` refuses any vendor operated outside the EU, at startup for this
//! tier's own vendors and at provisioning time for nested tiers, whose whole subtree is walked
//! through `/api/tree`. A vendor whose operator RAIL cannot place is treated as outside every
//! jurisdiction. This is not legal advice.

use std::{collections::BTreeSet, fmt, str::FromStr};

use crate::{
    topology::TreeNode,
    upstream::{RedirectService, Upstream},
};

const EU: [&str; 27] = [
    "at", "be", "bg", "hr", "cy", "cz", "dk", "ee", "fi", "fr", "de", "gr", "hu", "ie", "it", "lv",
    "lt", "lu", "mt", "nl", "pl", "pt", "ro", "sk", "si", "es", "se",
];
const EEA_EXTRA: [&str; 3] = ["is", "li", "no"];

/// Where a vendor's operator is established, as an ISO 3166-1 alpha-2 code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    Country(&'static str),
    /// Self-hosted (YOURLS, Kutt, Shlink): wherever the tier running it says it is.
    SelfHosted,
    /// Another RAIL tier: decided by walking its subtree.
    Nested,
    Unknown,
}

/// The operator's country for each vendor. Only vendors whose operator could be placed with
/// reasonable confidence have one; everything else is `Unknown`, which no jurisdiction permits.
pub fn region(upstream: &Upstream) -> Region {
    use Region::{Country, Nested, SelfHosted, Unknown};
    match upstream {
        Upstream::IsGd | Upstream::VGd => Country("gb"),
        Upstream::TinyUrl | Upstream::TinyUrlApi | Upstream::Dub | Upstream::Bitly => Country("us"),
        Upstream::RedirectTo(RedirectService::PostmanEcho) => Country("us"),
        Upstream::RluRu | Upstream::ClckRu => Country("ru"),
        Upstream::Cuttly => Country("pl"),
        Upstream::Rebrandly => Country("ie"),
        Upstream::Linkly => Country("au"),
        Upstream::Yourls(_) | Upstream::Kutt(_) | Upstream::Shlink(_) => SelfHosted,
        Upstream::Rail(_) => Nested,
        Upstream::DaGd
        | Upstream::Ulvis
        | Upstream::SpooMe
        | Upstream::RedirectTo(_)
        | Upstream::XGd
        | Upstream::ShortIo
        | Upstream::Tly => Unknown,
    }
}

/// The set of countries destinations may be sent to. Empty means unrestricted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Jurisdiction {
    allowed: BTreeSet<String>,
    label: String,
}

impl FromStr for Jurisdiction {
    type Err = String;

    /// `any`, or a comma-separated mix of `eu`, `eea` and ISO country codes (`eu,gb`).
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut allowed = BTreeSet::new();
        for part in s.split(',').map(|p| p.trim().to_ascii_lowercase()) {
            match part.as_str() {
                "" => {}
                "any" => return Ok(Self::default()),
                "eu" => allowed.extend(EU.map(String::from)),
                "eea" => allowed.extend(EU.iter().chain(&EEA_EXTRA).map(|c| (*c).to_owned())),
                code if code.len() == 2 && code.bytes().all(|b| b.is_ascii_lowercase()) => {
                    allowed.insert(code.to_owned());
                }
                other => {
                    return Err(format!(
                        "unknown jurisdiction {other:?} (expected any, eu, eea or a two-letter country code)"
                    ));
                }
            }
        }
        Ok(Self {
            allowed,
            label: s.trim().to_ascii_lowercase(),
        })
    }
}

impl fmt::Display for Jurisdiction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_unrestricted() {
            f.write_str("any")
        } else {
            f.write_str(&self.label)
        }
    }
}

impl Jurisdiction {
    pub fn is_unrestricted(&self) -> bool {
        self.allowed.is_empty()
    }

    pub fn permits(&self, country: Option<&str>) -> bool {
        self.is_unrestricted()
            || country.is_some_and(|c| self.allowed.contains(&c.to_ascii_lowercase()))
    }

    /// Why `upstream`, run by a tier in `tier_region`, may not be used; `None` if it may.
    /// Nested tiers are always permitted here: [`Self::violations`] judges their subtree.
    pub fn refuses(&self, upstream: &Upstream, tier_region: Option<&str>) -> Option<String> {
        let country = match region(upstream) {
            Region::Nested => return None,
            Region::Country(c) => Some(c),
            Region::SelfHosted => tier_region,
            Region::Unknown => None,
        };
        (!self.permits(country)).then(|| match country {
            Some(c) => format!("{upstream} ({c})"),
            None => format!("{upstream} (operator's country unknown)"),
        })
    }

    /// Every vendor or tier in `tree` that sends destinations outside this jurisdiction.
    pub fn violations(&self, tree: &TreeNode) -> Vec<String> {
        let mut out = Vec::new();
        self.walk(tree, None, &mut out);
        out
    }

    fn walk(&self, node: &TreeNode, tier_region: Option<&str>, out: &mut Vec<String>) {
        match node {
            TreeNode::Rail {
                instance,
                region,
                upstreams,
                ..
            } => {
                if !self.permits(region.as_deref()) {
                    out.push(format!(
                        "tier {instance} ({})",
                        region.as_deref().unwrap_or("no region declared")
                    ));
                }
                for child in upstreams {
                    self.walk(child, region.as_deref(), out);
                }
            }
            TreeNode::Shortener { name } => match name.parse::<Upstream>() {
                Ok(upstream) => out.extend(self.refuses(&upstream, tier_region)),
                Err(_) => out.push(format!("{name} (not a vendor RAIL knows)")),
            },
            TreeNode::Unreachable { public_url, .. } => {
                out.push(format!(
                    "{public_url} (unreachable, so its vendors cannot be verified)"
                ));
            }
            TreeNode::Cycle { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_jurisdictions() {
        let eu: Jurisdiction = "eu".parse().unwrap();
        assert!(eu.permits(Some("de")));
        assert!(!eu.permits(Some("no")));
        assert!(!eu.permits(None));
        let eea: Jurisdiction = "EEA".parse().unwrap();
        assert!(eea.permits(Some("no")));
        let custom: Jurisdiction = "eu, gb".parse().unwrap();
        assert!(custom.permits(Some("gb")));
        assert!("any".parse::<Jurisdiction>().unwrap().permits(None));
        assert!("narnia".parse::<Jurisdiction>().is_err());
    }

    #[test]
    fn refuses_vendors_outside_the_jurisdiction() {
        let eu: Jurisdiction = "eu".parse().unwrap();
        assert_eq!(
            eu.refuses(&Upstream::ClckRu, None).as_deref(),
            Some("clck.ru (ru)")
        );
        assert_eq!(eu.refuses(&Upstream::Cuttly, None), None);
        assert!(
            eu.refuses(&Upstream::DaGd, None)
                .unwrap()
                .contains("unknown")
        );
        let kutt: Upstream = "kutt+https://kutt.example.de".parse().unwrap();
        assert_eq!(eu.refuses(&kutt, Some("de")), None);
        assert!(eu.refuses(&kutt, None).is_some());
    }
}
