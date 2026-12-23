//! The provider registry — what sits in front of pangolin.
//!
//! A **provider** is a front-end CDN or load balancer that forwards
//! the visitor's request to pangolin. The registry is the single
//! place that knows about them: for each provider it holds the
//! first-level headers the visitor IP / geo are read from **and** the
//! source of the provider's published source-IP ranges.
//!
//! Keeping both halves in one registry is the point: a site's header
//! source and its range source can never disagree, and adding the
//! next front CDN is one-place work rather than an edit spread over
//! the header resolver, the settings page and a per-provider fetch
//! loop.
//!
//! ## The two layers
//!
//! | Layer | What it is |
//! | ----- | ---------- |
//! | [`ProviderSpec`] | the static, registry-owned description of a provider |
//! | [`SiteProviderConfig`] | the effective configuration of **one site**: which provider is in front of it, the custom header names (for `custom_lb`), the origin-guard switch and the site's manual allow ranges |
//!
//! A site without a `site_providers` row inherits the global defaults
//! (`system_config`); a site with one overrides them field by field.
//! [`GlobalProviderConfig::resolve`] performs that inheritance.
//!
//! ## The origin guard
//!
//! The guard accepts a request only when the **TCP peer** is inside the
//! site's effective allowlist — the provider's published ranges ∪ the
//! site's manual ranges. It compares the peer, never the resolved
//! visitor IP: behind a CDN / LB the visitor IP comes from a header
//! a bypassing client can forge, so comparing it would not stop a
//! bypass.
//!
//! ## The two capabilities
//!
//! A registry entry buys an operator two **independent** capabilities:
//!
//! * the **real visitor IP** — the header the CDN sets. Every
//!   provider has one, and the resolver reads it generically: the
//!   registry names the header and the *shape* of its value (see
//!   [`ClientIpShape`]), so there is no per-provider branch anywhere;
//! * the **origin protection** — the CDN's published source-IP
//!   ranges. Only the providers that publish a list have it; the
//!   others are guarded with the site's manual ranges.
//!
//! The two halves never depend on each other: a provider without a
//! published list still yields the real visitor IP, and a provider
//! with one cannot make the visitor IP wrong.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use serde::{Deserialize, Serialize};

use crate::cidr::CidrSet;
use crate::types::SystemConfig;

/// A front-end CDN or load balancer.
///
/// The wire values are the strings the persisted rows, the settings
/// form and the `/api/v1` body use — `direct`, `cloudflare`, …
/// `custom_lb` — so the rows written before the rename keep working.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKey {
    /// The TCP peer is the visitor. No header is consulted and the
    /// provider publishes no range list.
    #[default]
    Direct,
    /// Cloudflare is in front. The visitor IP is read from
    /// `CF-Connecting-IP` (and `CF-Connecting-IPv6`), and the
    /// published source-IP ranges come from cloudflare.com.
    Cloudflare,
    /// Fastly is in front. The visitor IP is read from
    /// `Fastly-Client-IP`.
    Fastly,
    /// AWS CloudFront is in front. The visitor IP is the **last**
    /// entry of `X-Forwarded-For` — CloudFront appends the address it
    /// saw to the chain the visitor sent.
    CloudFront,
    /// Bunny is in front. The visitor IP is read from `X-Real-IP`.
    Bunny,
    /// Akamai is in front. The visitor IP is read from
    /// `True-Client-IP`, which only exists when the origin behavior
    /// sends it.
    Akamai,
    /// Azure Front Door is in front. The visitor IP is read from
    /// `X-Azure-SocketIP` — the socket address of the connection,
    /// which the client cannot overwrite.
    #[serde(rename = "azure_front_door")]
    AzureFrontDoor,
    /// CDN77 is in front. The visitor IP is read from `X-Real-IP` —
    /// anonymized by CDN77, which zeroes its last octet.
    Cdn77,
    /// Aliyun CDN / DCDN is in front. The visitor IP is read from
    /// `Ali-Cdn-Real-Ip`. The provider publishes no public range list.
    Aliyun,
    /// Aliyun ESA (Edge Security Acceleration) is in front. The
    /// visitor IP is read from `ali-real-client-ip`. The provider
    /// publishes no public range list.
    #[serde(rename = "aliyun_esa")]
    AliyunEsa,
    /// Tencent Cloud CDN is in front. The visitor IP is the **last**
    /// entry of `X-Forwarded-For`. The provider publishes no public
    /// range list.
    #[serde(rename = "tencent_cdn")]
    TencentCdn,
    /// Tencent EdgeOne is in front. The visitor IP is read from
    /// `EO-Connecting-IP`. The provider publishes no public range
    /// list.
    EdgeOne,
    /// Operator-configured header names (a customer-owned load
    /// balancer). The header names are supplied by the operator; the
    /// provider publishes no range list.
    #[serde(rename = "custom_lb")]
    CustomLb,
}

impl ProviderKey {
    /// The registry key as it appears on the wire and in the database.
    pub fn as_str(self) -> &'static str {
        match self {
            ProviderKey::Direct => "direct",
            ProviderKey::Cloudflare => "cloudflare",
            ProviderKey::Fastly => "fastly",
            ProviderKey::CloudFront => "cloudfront",
            ProviderKey::Bunny => "bunny",
            ProviderKey::Akamai => "akamai",
            ProviderKey::AzureFrontDoor => "azure_front_door",
            ProviderKey::Cdn77 => "cdn77",
            ProviderKey::Aliyun => "aliyun",
            ProviderKey::AliyunEsa => "aliyun_esa",
            ProviderKey::TencentCdn => "tencent_cdn",
            ProviderKey::EdgeOne => "edgeone",
            ProviderKey::CustomLb => "custom_lb",
        }
    }

    /// Every provider of the registry, in display order.
    ///
    /// The admin UI builds its provider dropdown from this list, so a
    /// provider added to the registry appears without touching a
    /// template. `custom_lb` is the fallback and therefore last.
    pub fn all() -> &'static [ProviderKey] {
        &[
            ProviderKey::Direct,
            ProviderKey::Cloudflare,
            ProviderKey::Fastly,
            ProviderKey::CloudFront,
            ProviderKey::Bunny,
            ProviderKey::Akamai,
            ProviderKey::AzureFrontDoor,
            ProviderKey::Cdn77,
            ProviderKey::Aliyun,
            ProviderKey::AliyunEsa,
            ProviderKey::TencentCdn,
            ProviderKey::EdgeOne,
            ProviderKey::CustomLb,
        ]
    }

    /// The number of providers in the registry.
    ///
    /// The guard's rejection counters are an array of atomics, one
    /// slot per provider (issue #338) — the array's size.
    pub const COUNT: usize = 13;

    /// The index of this provider in the registry.
    ///
    /// The index is the provider's slot in the guard's rejection
    /// counters — an array of atomics, one slot per provider (issue
    /// #338). The order matches [`ProviderKey::all`].
    pub fn index(self) -> usize {
        match self {
            ProviderKey::Direct => 0,
            ProviderKey::Cloudflare => 1,
            ProviderKey::Fastly => 2,
            ProviderKey::CloudFront => 3,
            ProviderKey::Bunny => 4,
            ProviderKey::Akamai => 5,
            ProviderKey::AzureFrontDoor => 6,
            ProviderKey::Cdn77 => 7,
            ProviderKey::Aliyun => 8,
            ProviderKey::AliyunEsa => 9,
            ProviderKey::TencentCdn => 10,
            ProviderKey::EdgeOne => 11,
            ProviderKey::CustomLb => 12,
        }
    }
}

impl std::str::FromStr for ProviderKey {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "direct" => Ok(ProviderKey::Direct),
            "cloudflare" => Ok(ProviderKey::Cloudflare),
            "fastly" => Ok(ProviderKey::Fastly),
            "cloudfront" => Ok(ProviderKey::CloudFront),
            "bunny" => Ok(ProviderKey::Bunny),
            "akamai" => Ok(ProviderKey::Akamai),
            "azure_front_door" => Ok(ProviderKey::AzureFrontDoor),
            "cdn77" => Ok(ProviderKey::Cdn77),
            "aliyun" => Ok(ProviderKey::Aliyun),
            "aliyun_esa" => Ok(ProviderKey::AliyunEsa),
            "tencent_cdn" => Ok(ProviderKey::TencentCdn),
            "edgeone" => Ok(ProviderKey::EdgeOne),
            "custom_lb" => Ok(ProviderKey::CustomLb),
            other => Err(format!("unknown provider: {other}")),
        }
    }
}

impl std::fmt::Display for ProviderKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How a provider's visitor-IP header carries the address.
///
/// The shape is what tells the resolver whether the header's value is
/// one address or a chain of them — the difference between a CDN that
/// publishes the visitor's address and a CDN that **appends** it to
/// the chain the visitor sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClientIpShape {
    /// The header's value **is** one address: the whole string has to
    /// parse as one. A value that happens to be a chain parses
    /// nothing.
    #[default]
    Single,
    /// The header's value is a comma-separated chain; the **rightmost**
    /// entry that parses as an address is the visitor's.
    ///
    /// A CDN that appends the address it saw on the connection puts
    /// the visitor's address at the end of the chain, so the rightmost
    /// entry is the one the visitor cannot forge.
    ChainLast,
}

/// The first-level headers a provider sets.
///
/// `None` means "this provider does not set that value". For
/// `custom_lb` every name is operator-configured and therefore comes
/// from the site / global configuration rather than from the
/// registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProviderHeaders {
    /// The header carrying the visitor's address.
    pub client_ip: Option<&'static str>,
    /// The header carrying the visitor's IPv6 address.
    pub client_ipv6: Option<&'static str>,
    /// The header carrying the visitor's country code.
    pub country: Option<&'static str>,
    /// The header carrying the visitor's region code.
    pub region: Option<&'static str>,
    /// The fallback region header, consulted when `region` is absent.
    pub region_fallback: Option<&'static str>,
    /// The shape of the visitor-IP header's value.
    pub client_ip_shape: ClientIpShape,
    /// The visitor-IP header may hold a synthetic Pseudo-IPv4
    /// (`240.0.0.0/4`); when the IPv6 header is present the IPv6 wins.
    pub pseudo_ipv4: bool,
}

/// One URL a provider publishes its source-IP ranges at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeUrl {
    /// The URL to fetch.
    pub url: &'static str,
    /// A short human label ("IPv4" / "IPv6") shown in the admin UI.
    pub label: &'static str,
}

/// How a provider's range list is encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeParser {
    /// Plain text, one address or CIDR per line (Cloudflare, Bunny,
    /// Akamai).
    TextLines,
    /// A JSON document; a **path table** says where the prefixes are.
    ///
    /// One variant covers every JSON shape: the shapes differ only in
    /// *where the array is*, *where in an element the prefix is* and
    /// *which elements count*, and those are exactly the three
    /// questions a [`JsonRangePath`] answers.
    Json {
        /// The paths the prefixes may live under.
        paths: &'static [JsonRangePath],
    },
}

/// Where one JSON range list holds its prefixes.
///
/// A path is a **table**, not a branch in the parser: adding the next
/// CDN whose list is JSON is one row, not one arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonRangePath {
    /// The name of the field holding the elements. The empty string
    /// means "the document itself is the array".
    pub array: &'static str,
    /// The dot-separated path from an element to the prefix. The empty
    /// string means "the element is the prefix".
    pub value_path: &'static str,
    /// The sibling field that decides whether an element counts. The
    /// empty string means "every element counts".
    pub filter_field: &'static str,
    /// The value the `filter_field` has to have. The empty string
    /// means "every element counts".
    pub filter_value: &'static str,
}

/// Where a provider's published source-IP ranges come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeSource {
    /// The URLs to fetch. Each URL keeps its own `ETag` /
    /// `Last-Modified` validator, so one of them changing does not
    /// re-download the others.
    pub urls: &'static [RangeUrl],
    /// How the body is encoded.
    pub parser: RangeParser,
}

/// Everything the code base knows about one provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderSpec {
    /// The registry key.
    pub key: ProviderKey,
    /// The display label shown in the admin UI.
    pub label: &'static str,
    /// A one-paragraph explanation shown next to the label in the
    /// admin UI. It lives here so a provider added to the registry
    /// needs no template edit.
    ///
    /// It is the **short summary** the dashboard reads (`GET
    /// /api/v1/providers`). The admin UI's own wording — the one
    /// that carries the operator's caveats and the CDN-side switches
    /// — lives in the i18n catalogue (`common.provider.<key>.
    /// description`); the two are deliberately different texts, not
    /// two copies of one.
    pub description: &'static str,
    /// The first-level headers this provider sets.
    pub headers: ProviderHeaders,
    /// Where the provider's published source-IP ranges come from.
    /// `None` → the provider publishes no list; only manual ranges
    /// apply.
    pub ranges: Option<RangeSource>,
}

/// The `direct` provider — the TCP peer is the visitor.
const DIRECT_SPEC: ProviderSpec = ProviderSpec {
    key: ProviderKey::Direct,
    label: "Direct",
    description: "The TCP peer address is the visitor. No header lookup. Use when \
                  pangolin is reached directly (no CDN / LB).",
    headers: ProviderHeaders {
        client_ip: None,
        client_ipv6: None,
        country: None,
        region: None,
        region_fallback: None,
        client_ip_shape: ClientIpShape::Single,
        pseudo_ipv4: false,
    },
    ranges: None,
};

/// The Cloudflare provider.
const CLOUDFLARE_SPEC: ProviderSpec = ProviderSpec {
    key: ProviderKey::Cloudflare,
    label: "Cloudflare",
    description: "Read the CF-Connecting-IP header. Cloudflare also publishes the \
                  source-IP ranges its edges connect from, which the origin guard uses.",
    headers: ProviderHeaders {
        client_ip: Some("CF-Connecting-IP"),
        client_ipv6: Some("CF-Connecting-IPv6"),
        country: Some("CF-IPCountry"),
        region: Some("CF-Region-Code"),
        region_fallback: Some("CF-Region"),
        client_ip_shape: ClientIpShape::Single,
        pseudo_ipv4: true,
    },
    ranges: Some(RangeSource {
        urls: &[
            RangeUrl {
                url: "https://www.cloudflare.com/ips-v4",
                label: "IPv4",
            },
            RangeUrl {
                url: "https://www.cloudflare.com/ips-v6",
                label: "IPv6",
            },
        ],
        parser: RangeParser::TextLines,
    }),
};

/// The Fastly provider.
const FASTLY_SPEC: ProviderSpec = ProviderSpec {
    key: ProviderKey::Fastly,
    label: "Fastly",
    description: "Read the Fastly-Client-IP header. Fastly does not protect that \
                  header from modification at the edge, so a client that sets it is \
                  believed — set it in VCL (set req.http.Fastly-Client-IP = \
                  client.ip;) unless the service already does. Fastly also publishes \
                  the source-IP ranges its edges connect from, which the origin guard \
                  uses.",
    headers: ProviderHeaders {
        client_ip: Some("Fastly-Client-IP"),
        client_ipv6: None,
        country: Some("Fastly-Geo-Country"),
        region: Some("Fastly-Geo-Region"),
        region_fallback: None,
        client_ip_shape: ClientIpShape::Single,
        pseudo_ipv4: false,
    },
    ranges: Some(RangeSource {
        urls: &[RangeUrl {
            url: "https://api.fastly.com/public-ip-list",
            label: "IPv4 + IPv6",
        }],
        parser: RangeParser::Json {
            paths: &[
                JsonRangePath {
                    array: "addresses",
                    value_path: "",
                    filter_field: "",
                    filter_value: "",
                },
                JsonRangePath {
                    array: "ipv6_addresses",
                    value_path: "",
                    filter_field: "",
                    filter_value: "",
                },
            ],
        },
    }),
};

/// The AWS CloudFront provider.
const CLOUDFRONT_SPEC: ProviderSpec = ProviderSpec {
    key: ProviderKey::CloudFront,
    label: "CloudFront",
    description: "Read the last entry of the X-Forwarded-For header: CloudFront \
                  appends the address it saw to the chain, so the last entry is the \
                  one a visitor cannot forge. A proxy hop between CloudFront and \
                  the origin — Origin Shield, for instance — appends its own \
                  address to the end of the chain, and the last entry is then that \
                  hop's. CloudFront also publishes the source-IP ranges its edges \
                  connect from.",
    headers: ProviderHeaders {
        client_ip: Some("X-Forwarded-For"),
        client_ipv6: None,
        country: Some("CloudFront-Viewer-Country"),
        region: Some("CloudFront-Viewer-Country-Region"),
        region_fallback: None,
        client_ip_shape: ClientIpShape::ChainLast,
        pseudo_ipv4: false,
    },
    ranges: Some(RangeSource {
        urls: &[RangeUrl {
            url: "https://ip-ranges.amazonaws.com/ip-ranges.json",
            label: "IPv4 + IPv6",
        }],
        parser: RangeParser::Json {
            paths: &[
                JsonRangePath {
                    array: "prefixes",
                    value_path: "ip_prefix",
                    filter_field: "service",
                    filter_value: "CLOUDFRONT_ORIGIN_FACING",
                },
                JsonRangePath {
                    array: "ipv6_prefixes",
                    value_path: "ipv6_prefix",
                    filter_field: "service",
                    filter_value: "CLOUDFRONT_ORIGIN_FACING",
                },
            ],
        },
    }),
};

/// The Bunny provider.
const BUNNY_SPEC: ProviderSpec = ProviderSpec {
    key: ProviderKey::Bunny,
    label: "Bunny",
    description: "Read the X-Real-IP header. Bunny also publishes the source-IP \
                  ranges its edges connect from, which the origin guard uses.",
    headers: ProviderHeaders {
        client_ip: Some("X-Real-IP"),
        client_ipv6: None,
        country: Some("CDN-RequestCountryCode"),
        region: Some("CDN-RequestStateCode"),
        region_fallback: None,
        client_ip_shape: ClientIpShape::Single,
        pseudo_ipv4: false,
    },
    ranges: Some(RangeSource {
        urls: &[
            RangeUrl {
                url: "https://api.bunny.net/system/edgeserverlist/plain",
                label: "IPv4",
            },
            RangeUrl {
                url: "https://api.bunny.net/system/edgeserverlist/ipv6/plain",
                label: "IPv6",
            },
        ],
        parser: RangeParser::TextLines,
    }),
};

/// The Akamai provider.
const AKAMAI_SPEC: ProviderSpec = ProviderSpec {
    key: ProviderKey::Akamai,
    label: "Akamai",
    description: "Read the True-Client-IP header, which the origin behavior has to \
                  send explicitly. Akamai publishes a source-IP range list, but it \
                  applies to the products that support the Origin IP ACL feature.",
    headers: ProviderHeaders {
        client_ip: Some("True-Client-IP"),
        client_ipv6: None,
        country: None,
        region: None,
        region_fallback: None,
        client_ip_shape: ClientIpShape::Single,
        pseudo_ipv4: false,
    },
    ranges: Some(RangeSource {
        urls: &[
            RangeUrl {
                url: "https://techdocs.akamai.com/property-manager/pdfs/akamai_ipv4_CIDRs.txt",
                label: "IPv4",
            },
            RangeUrl {
                url: "https://techdocs.akamai.com/property-manager/pdfs/akamai_ipv6_CIDRs.txt",
                label: "IPv6",
            },
        ],
        parser: RangeParser::TextLines,
    }),
};

/// The Azure Front Door provider.
const AZURE_FRONT_DOOR_SPEC: ProviderSpec = ProviderSpec {
    key: ProviderKey::AzureFrontDoor,
    label: "Azure Front Door",
    description: "Read the X-Azure-SocketIP header — the socket address of the \
                  connection, which the client cannot overwrite. Azure Front Door \
                  publishes the source-IP ranges of its backends; they are fetched \
                  from Microsoft's own service-tag endpoint.",
    headers: ProviderHeaders {
        client_ip: Some("X-Azure-SocketIP"),
        client_ipv6: None,
        country: None,
        region: None,
        region_fallback: None,
        client_ip_shape: ClientIpShape::Single,
        pseudo_ipv4: false,
    },
    ranges: Some(RangeSource {
        // Two clouds, two lists: a 21Vianet customer is behind the
        // China ranges only.
        urls: &[
            RangeUrl {
                url: "https://azservicetags.azurewebsites.net/api/servicetag/AzureFrontDoor.Backend?cloudId=Public",
                label: "Public",
            },
            RangeUrl {
                url: "https://azservicetags.azurewebsites.net/api/servicetag/AzureFrontDoor.Backend?cloudId=China",
                label: "China",
            },
        ],
        parser: RangeParser::Json {
            paths: &[JsonRangePath {
                array: "",
                value_path: "serviceTag.properties.addressPrefixes",
                filter_field: "",
                filter_value: "",
            }],
        },
    }),
};

/// The CDN77 provider.
const CDN77_SPEC: ProviderSpec = ProviderSpec {
    key: ProviderKey::Cdn77,
    label: "CDN77",
    description: "Read the X-Real-IP header. CDN77 anonymizes the visitor's \
                  address — it zeroes the last octet — so the per-IP rate limits \
                  degrade to a /24. CDN77 also publishes the source-IP ranges its \
                  edges connect from.",
    headers: ProviderHeaders {
        client_ip: Some("X-Real-IP"),
        client_ipv6: None,
        country: Some("X-Client-Geo-Country"),
        region: None,
        region_fallback: None,
        client_ip_shape: ClientIpShape::Single,
        pseudo_ipv4: false,
    },
    ranges: Some(RangeSource {
        urls: &[RangeUrl {
            url: "https://prefixlists.tools.cdn77.com/public_lmax_prefixes.json",
            label: "IPv4",
        }],
        parser: RangeParser::Json {
            paths: &[JsonRangePath {
                array: "prefixes",
                value_path: "prefix",
                filter_field: "",
                filter_value: "",
            }],
        },
    }),
};

/// The Aliyun CDN / DCDN provider.
const ALIYUN_SPEC: ProviderSpec = ProviderSpec {
    key: ProviderKey::Aliyun,
    label: "Aliyun CDN",
    description: "Read the Ali-Cdn-Real-Ip header. Aliyun publishes no public \
                  source-IP range list, so the origin guard uses the site's manual \
                  ranges only.",
    headers: ProviderHeaders {
        client_ip: Some("Ali-Cdn-Real-Ip"),
        client_ipv6: None,
        country: None,
        region: None,
        region_fallback: None,
        client_ip_shape: ClientIpShape::Single,
        pseudo_ipv4: false,
    },
    ranges: None,
};

/// The Aliyun ESA provider.
const ALIYUN_ESA_SPEC: ProviderSpec = ProviderSpec {
    key: ProviderKey::AliyunEsa,
    label: "Aliyun ESA",
    description: "Read the ali-real-client-ip header. ESA adds it — and the \
                  ali-ip-country header — through its Managed Transform feature, so \
                  it only exists once that is enabled. Aliyun ESA publishes no \
                  public source-IP range list, so the origin guard uses the site's \
                  manual ranges only.",
    headers: ProviderHeaders {
        client_ip: Some("ali-real-client-ip"),
        client_ipv6: None,
        country: Some("ali-ip-country"),
        region: None,
        region_fallback: None,
        client_ip_shape: ClientIpShape::Single,
        pseudo_ipv4: false,
    },
    ranges: None,
};

/// The Tencent Cloud CDN provider.
const TENCENT_CDN_SPEC: ProviderSpec = ProviderSpec {
    key: ProviderKey::TencentCdn,
    label: "Tencent CDN",
    description: "Read the last entry of the X-Forwarded-For header: Tencent CDN \
                  appends the visitor's address to the chain, so the last entry is \
                  the one a visitor cannot forge. A middle hop between the CDN and \
                  the origin — the 中间源, for instance — appends its own address to \
                  the end of the chain, and the last entry is then that hop's. \
                  Tencent publishes no public source-IP range list, so the origin \
                  guard uses the site's manual ranges only.",
    headers: ProviderHeaders {
        client_ip: Some("X-Forwarded-For"),
        client_ipv6: None,
        country: None,
        region: None,
        region_fallback: None,
        client_ip_shape: ClientIpShape::ChainLast,
        pseudo_ipv4: false,
    },
    ranges: None,
};

/// The Tencent EdgeOne provider.
const EDGEONE_SPEC: ProviderSpec = ProviderSpec {
    key: ProviderKey::EdgeOne,
    label: "EdgeOne",
    description: "Read the EO-Connecting-IP header — the address of the client that \
                  opened the connection. EdgeOne publishes no public source-IP \
                  range list, so the origin guard uses the site's manual ranges only.",
    headers: ProviderHeaders {
        client_ip: Some("EO-Connecting-IP"),
        client_ipv6: None,
        country: None,
        region: None,
        region_fallback: None,
        client_ip_shape: ClientIpShape::Single,
        pseudo_ipv4: false,
    },
    ranges: None,
};

/// The `custom_lb` provider — the header names are operator-supplied.
const CUSTOM_LB_SPEC: ProviderSpec = ProviderSpec {
    key: ProviderKey::CustomLb,
    label: "Custom LB",
    description: "Read the header names configured below — one per value. An unset \
                  name yields an empty value. The load balancer publishes no range \
                  list, so the origin guard uses the site's manual ranges only.",
    headers: ProviderHeaders {
        client_ip: None,
        client_ipv6: None,
        country: None,
        region: None,
        region_fallback: None,
        client_ip_shape: ClientIpShape::Single,
        pseudo_ipv4: false,
    },
    ranges: None,
};

/// The registry lookup — the only way to reach a provider's spec.
pub fn spec(key: ProviderKey) -> &'static ProviderSpec {
    match key {
        ProviderKey::Direct => &DIRECT_SPEC,
        ProviderKey::Cloudflare => &CLOUDFLARE_SPEC,
        ProviderKey::Fastly => &FASTLY_SPEC,
        ProviderKey::CloudFront => &CLOUDFRONT_SPEC,
        ProviderKey::Bunny => &BUNNY_SPEC,
        ProviderKey::Akamai => &AKAMAI_SPEC,
        ProviderKey::AzureFrontDoor => &AZURE_FRONT_DOOR_SPEC,
        ProviderKey::Cdn77 => &CDN77_SPEC,
        ProviderKey::Aliyun => &ALIYUN_SPEC,
        ProviderKey::AliyunEsa => &ALIYUN_ESA_SPEC,
        ProviderKey::TencentCdn => &TENCENT_CDN_SPEC,
        ProviderKey::EdgeOne => &EDGEONE_SPEC,
        ProviderKey::CustomLb => &CUSTOM_LB_SPEC,
    }
}

/// The per-site provider override, as stored in `site_providers`.
///
/// Every field is optional: an unset field inherits the global
/// default. A site without a row at all inherits everything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SiteProviderOverride {
    /// Which provider is in front of the site. `None` → inherit the
    /// global default.
    pub provider: Option<ProviderKey>,
    /// The header carrying the visitor's IP (`custom_lb` only).
    /// `None` → inherit the global name.
    pub client_ip_header: Option<String>,
    /// The header carrying the visitor's country (`custom_lb` only).
    /// `None` → inherit the global name.
    pub country_header: Option<String>,
    /// The header carrying the visitor's region (`custom_lb` only).
    /// `None` → inherit the global name.
    pub region_header: Option<String>,
    /// The origin-guard switch. `None` → inherit the global default,
    /// `Some(false)` → off, `Some(true)` → on.
    pub origin_guard_enabled: Option<bool>,
}

/// The global provider defaults (`system_config`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GlobalProviderConfig {
    /// The provider in front of every site that does not override it.
    pub provider: ProviderKey,
    /// The global header name for the visitor's IP (`custom_lb` only).
    pub client_ip_header: Option<String>,
    /// The global header name for the visitor's country.
    pub country_header: Option<String>,
    /// The global header name for the visitor's region.
    pub region_header: Option<String>,
    /// The global default of the origin guard.
    pub origin_guard_enabled: bool,
}

impl GlobalProviderConfig {
    /// Read the global defaults out of the `system_config` singleton.
    pub fn from_system_config(cfg: &SystemConfig) -> Self {
        Self {
            provider: cfg.provider,
            client_ip_header: cfg.client_ip_header.clone(),
            country_header: cfg.client_country_header.clone(),
            region_header: cfg.client_region_header.clone(),
            origin_guard_enabled: cfg.origin_guard_enabled,
        }
    }

    /// The effective configuration of a site: its own override with
    /// the global defaults filled in.
    ///
    /// An unset site field falls back to the global one; the guard
    /// switch inherits as a tri-state (`None` → the global default).
    pub fn resolve(&self, over: &SiteProviderOverride) -> SiteProviderConfig {
        SiteProviderConfig {
            provider: over.provider.unwrap_or(self.provider),
            client_ip_header: over
                .client_ip_header
                .clone()
                .or_else(|| self.client_ip_header.clone()),
            country_header: over
                .country_header
                .clone()
                .or_else(|| self.country_header.clone()),
            region_header: over
                .region_header
                .clone()
                .or_else(|| self.region_header.clone()),
            origin_guard_enabled: over
                .origin_guard_enabled
                .unwrap_or(self.origin_guard_enabled),
            manual_ranges: CidrSet::new(),
        }
    }
}

/// The effective provider configuration of one site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteProviderConfig {
    /// Which provider is in front of the site.
    pub provider: ProviderKey,
    /// The header carrying the visitor's IP (`custom_lb` only).
    pub client_ip_header: Option<String>,
    /// The header carrying the visitor's country (`custom_lb` only).
    pub country_header: Option<String>,
    /// The header carrying the visitor's region (`custom_lb` only).
    pub region_header: Option<String>,
    /// Whether the origin guard is on for this site.
    pub origin_guard_enabled: bool,
    /// The site's manual allow ranges, unioned with the provider's
    /// published ones.
    pub manual_ranges: CidrSet,
}

impl Default for SiteProviderConfig {
    fn default() -> Self {
        Self {
            provider: ProviderKey::Direct,
            client_ip_header: None,
            country_header: None,
            region_header: None,
            origin_guard_enabled: false,
            manual_ranges: CidrSet::new(),
        }
    }
}

impl SiteProviderConfig {
    /// The registry entry of this site's provider.
    pub fn spec(&self) -> &'static ProviderSpec {
        spec(self.provider)
    }

    /// The first-level header names this configuration consults.
    ///
    /// The fixed names come from the registry (see [`crate::provider::spec`]);
    /// only `custom_lb` uses the operator-configured names.
    ///
    /// The request path does **not** call this: the names are
    /// precomputed into the routing revision when the index is built
    /// (issue #253) and the request path reads them from there.
    pub fn first_level_headers(&self) -> Vec<String> {
        match self.provider {
            ProviderKey::Direct => Vec::new(),
            ProviderKey::CustomLb => {
                let mut names = Vec::new();
                for key in [
                    self.client_ip_header.as_deref(),
                    self.country_header.as_deref(),
                    self.region_header.as_deref(),
                ]
                .into_iter()
                .flatten()
                {
                    if !names.iter().any(|n| n == key) {
                        names.push(key.to_string());
                    }
                }
                names
            }
            provider => {
                // Every other provider names its headers in the
                // registry — the resolver consults exactly these, so
                // the snapshot has to carry exactly these.
                let headers = spec(provider).headers;
                [
                    headers.client_ip,
                    headers.client_ipv6,
                    headers.country,
                    headers.region,
                    headers.region_fallback,
                ]
                .into_iter()
                .flatten()
                .map(|n| n.to_string())
                .collect()
            }
        }
    }

    /// Whether the site's effective allowlist is empty.
    ///
    /// The effective allowlist is the provider's published ranges ∪ the
    /// site's manual ranges. An empty one means the guard has nothing
    /// to work with — either the provider publishes no list, or the
    /// list has never been fetched.
    ///
    /// The guard fails **open** in that case (see [`Self::allows_peer`]),
    /// so the caller is expected to warn the operator.
    pub fn has_empty_allowlist(&self, provider_ranges: &CidrSet) -> bool {
        provider_ranges.is_empty() && self.manual_ranges.is_empty()
    }

    /// Whether `peer` is inside the site's effective allowlist.
    ///
    /// The comparison is against the **peer**, never the resolved
    /// visitor IP: behind a CDN / LB the visitor IP comes from a
    /// header a bypassing client can forge.
    ///
    /// An empty allowlist fails **open** (the request is not
    /// rejected): an empty list would otherwise reject every request,
    /// including the first one after a fresh install.
    ///
    /// The effective allowlist is the **union** of the provider's
    /// published ranges and the site's manual ones, so membership is
    /// checked against both sets — no union is materialised. This
    /// runs on the request hot path, where cloning the provider's
    /// range set (hundreds of entries) per request would be a
    /// needless allocation.
    pub fn allows_peer(&self, peer: Option<IpAddr>, provider_ranges: &CidrSet) -> bool {
        let Some(peer) = peer else {
            // No peer address at all — there is nothing to compare
            // against, so the request is not rejected.
            return true;
        };
        if self.has_empty_allowlist(provider_ranges) {
            return true;
        }
        provider_ranges.contains(peer) || self.manual_ranges.contains(peer)
    }
}

/// The published source-IP ranges of every provider, as the request
/// path reads them: provider → the union of the ranges fetched from
/// that provider's range URLs.
///
/// The whole table is published as one snapshot (issue #331), so a
/// reader sees either every provider's previous set or every
/// provider's new one — never a half-refreshed table.
pub type ProviderRanges = HashMap<ProviderKey, Arc<CidrSet>>;

/// The range set a provider without published ranges is answered
/// with.
///
/// The origin guard reads the provider's ranges on every request it
/// guards, and a provider that publishes none — `direct`,
/// `custom_lb`, or a `cloudflare` deployment whose list has never
/// been fetched — used to get a freshly allocated empty `CidrSet` per
/// request. One process-wide instance answers all of them: the guard
/// only ever *reads* it (issue #331, see
/// `missing_provider_ranges_returns_shared_empty_set`).
pub static EMPTY_RANGES: LazyLock<CidrSet> = LazyLock::new(CidrSet::new);

/// The published ranges of `provider`, or the shared empty set when
/// the provider has none.
///
/// A miss is the common case on a `direct` deployment, so it must not
/// allocate: the returned reference is either the table's own set or
/// [`EMPTY_RANGES`].
pub fn ranges_for(map: &ProviderRanges, provider: ProviderKey) -> &CidrSet {
    match map.get(&provider) {
        Some(set) => set,
        None => &EMPTY_RANGES,
    }
}

/// How many identical rejections are logged per provider: the first
/// one, then every 1000th.
///
/// Mirrors the rate limiter's own log rate-limit (`LOG_EVERY` in
/// `ratelimit`) — a bypass attempt must not be able to flood the log.
pub const GUARD_LOG_EVERY: u64 = 1000;

/// The origin-guard rejection counters — one per provider.
///
/// The counter doubles as the log rate-limit: the first rejection of a
/// provider is logged, then every [`GUARD_LOG_EVERY`]-th one.
///
/// Guard rejections are answered inside the request filter and
/// therefore never reach the access log, so without a counter the
/// operator would have no way of seeing bypass attempts at all.
///
/// The counters are **atomics**, one slot per provider: the counter
/// used to be a `Mutex<HashMap>`, and a lock on the request path for
/// a counter that only ever grows (issue #338).
#[derive(Debug)]
pub struct GuardRejectionCounter {
    counts: [AtomicU64; ProviderKey::COUNT],
}

impl Default for GuardRejectionCounter {
    fn default() -> Self {
        // A provider added to the registry must get its own slot.
        debug_assert_eq!(ProviderKey::all().len(), ProviderKey::COUNT);
        Self {
            counts: [const { AtomicU64::new(0) }; ProviderKey::COUNT],
        }
    }
}

impl GuardRejectionCounter {
    /// A counter with no rejections recorded.
    pub fn new() -> Self {
        Self::default()
    }

    /// Count one rejection of `provider`.
    ///
    /// Returns `true` when the rejection should be logged.
    pub fn record(&self, provider: ProviderKey) -> bool {
        // The counter only grows, and the log rate-limit does not
        // need the operations to be ordered against each other.
        let n = self.counts[provider.index()].fetch_add(1, Ordering::Relaxed) + 1;
        n == 1 || n.is_multiple_of(GUARD_LOG_EVERY)
    }

    /// The number of rejections of `provider` so far.
    pub fn get(&self, provider: ProviderKey) -> u64 {
        self.counts[provider.index()].load(Ordering::Relaxed)
    }

    /// The counters of every provider that saw a rejection.
    ///
    /// A provider that never saw a rejection is **not** listed: the
    /// snapshot is the operator's view of the bypass attempts, and a
    /// zero is not an attempt.
    pub fn snapshot(&self) -> std::collections::HashMap<ProviderKey, u64> {
        ProviderKey::all()
            .iter()
            .filter_map(|provider| {
                let count = self.get(*provider);
                (count > 0).then_some((*provider, count))
            })
            .collect()
    }
}

/// Parse a provider's range list.
///
/// `TextLines` is plain text with one address or CIDR per line
/// (Cloudflare). Blank lines are skipped.
///
/// `Json` walks the path table and collects the prefixes it points
/// at.
///
/// A malformed value fails the **whole** parse: a truncated or
/// substituted body must not silently shrink the allowlist — the
/// caller keeps the stored ranges in force instead.
///
/// A **default route** (`0.0.0.0/0`, `::/0`) fails the whole parse
/// too: a range list that holds one is not a range list, it is
/// "allow the whole internet". A provider's range endpoint that goes
/// offline answers with exactly that, and the guard would silently
/// stop guarding.
pub fn parse_ranges(parser: RangeParser, body: &str) -> Result<CidrSet, String> {
    match parser {
        RangeParser::TextLines => {
            let mut set = CidrSet::new();
            for (i, line) in body.lines().enumerate() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                insert_range(&mut set, line).map_err(|e| format!("line {}: {e}", i + 1))?;
            }
            Ok(set)
        }
        RangeParser::Json { paths } => parse_json_ranges(paths, body),
    }
}

/// Add one range to the set, refusing the default route.
///
/// The default route matches every address, so a list that holds one
/// is not a list of ranges — it is "allow the whole internet". A
/// provider's range endpoint that goes offline answers with exactly
/// that, and the guard would stop guarding.
fn insert_range(set: &mut CidrSet, prefix: &str) -> Result<(), String> {
    if crate::cidr::is_default_route(prefix) {
        return Err(format!(
            "the default route '{prefix}' matches every address — it is not a range"
        ));
    }
    set.insert(prefix).map(|_| ())
}

/// Parse a JSON range list through the path table.
///
/// The table is walked in order and every prefix any path points at
/// is collected — a document may hold the IPv4 and the IPv6 ranges
/// under two different names (Fastly), or one path may hold both
/// (Azure).
fn parse_json_ranges(paths: &[JsonRangePath], body: &str) -> Result<CidrSet, String> {
    let document: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("the range list is not valid JSON: {e}"))?;
    let mut set = CidrSet::new();
    for path in paths {
        for prefix in prefixes_at(&document, path)? {
            insert_range(&mut set, &prefix)?;
        }
    }
    Ok(set)
}

/// The prefixes one path points at.
///
/// An empty result is not an error: the path may simply not be in
/// this document (a provider may publish its IPv6 ranges under a
/// different name). The caller sees an empty set and the fetch fails
/// on that.
fn prefixes_at(document: &serde_json::Value, path: &JsonRangePath) -> Result<Vec<String>, String> {
    let elements: Vec<&serde_json::Value> = if path.array.is_empty() {
        // The document itself is the array.
        match document.as_array() {
            Some(elements) => elements.iter().collect(),
            None => return Ok(Vec::new()),
        }
    } else {
        match document.get(path.array).and_then(|v| v.as_array()) {
            Some(elements) => elements.iter().collect(),
            None => return Ok(Vec::new()),
        }
    };

    let mut prefixes = Vec::new();
    for element in elements {
        if !element_matches(element, path) {
            continue;
        }
        let value = resolve_path(element, path.value_path);
        match value {
            Some(serde_json::Value::String(text)) => prefixes.push(text.to_string()),
            Some(serde_json::Value::Array(items)) => {
                for item in items {
                    let Some(text) = item.as_str() else {
                        return Err(format!(
                            "the range list holds a non-string entry under '{}'",
                            path.value_path
                        ));
                    };
                    prefixes.push(text.to_string());
                }
            }
            Some(_) => {
                return Err(format!(
                    "the range list holds a non-string entry under '{}'",
                    path.value_path
                ));
            }
            // The path does not exist in this element: it belongs to
            // another shape of the same document.
            None => {}
        }
    }
    Ok(prefixes)
}

/// Whether an element passes the path's sibling filter.
///
/// An element without the filter field does **not** pass: the filter
/// is what keeps the ranges of another service out of the allowlist
/// (CloudFront's `ip-ranges.json` holds every AWS service's ranges).
fn element_matches(element: &serde_json::Value, path: &JsonRangePath) -> bool {
    if path.filter_field.is_empty() {
        return true;
    }
    element.get(path.filter_field).and_then(|v| v.as_str()) == Some(path.filter_value)
}

/// The value a dot-separated path points at inside an element.
///
/// An empty path means "the element itself".
fn resolve_path<'a>(element: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    if path.is_empty() {
        return Some(element);
    }
    let mut current = element;
    for segment in path.split('.') {
        current = current.get(segment)?;
    }
    Some(current)
}

/// The stored range list of one `(provider, url)` pair.
///
/// This is the persisted form of what the fetch service downloaded:
/// the ranges themselves plus the validators of the last successful
/// request and the outcome of the last attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderIpList {
    /// The provider the list belongs to.
    pub provider: ProviderKey,
    /// The URL the list was fetched from.
    pub url: String,
    /// The ranges, in their canonical text form, one per line.
    pub cidrs: String,
    /// When the list was last fetched (successfully or not).
    pub fetched_at: chrono::DateTime<chrono::Utc>,
    /// The `ETag` validator of the last successful response.
    pub etag: Option<String>,
    /// The `Last-Modified` validator of the last successful response.
    pub last_modified: Option<String>,
    /// `ok` after a successful fetch, `error` after a failed one.
    pub status: String,
    /// The error text of the last failed fetch.
    pub last_error: Option<String>,
}

/// The status of a range list that was fetched successfully.
pub const STATUS_OK: &str = "ok";
/// The status of a range list whose last fetch failed.
pub const STATUS_ERROR: &str = "error";

impl ProviderIpList {
    /// The stored ranges, parsed into a set.
    ///
    /// A malformed line is skipped rather than failing the whole set:
    /// the stored list was validated when it was written, so a
    /// malformed line can only come from a hand-edited row, and
    /// dropping it is safer than dropping every range with it.
    pub fn to_cidr_set(&self) -> CidrSet {
        let mut set = CidrSet::new();
        for line in self.cidrs.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let _ = set.insert(line);
        }
        set
    }
}

#[cfg(test)]
mod tests;
