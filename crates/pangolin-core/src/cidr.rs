//! A set of IP addresses and CIDR ranges.
//!
//! One implementation, two users:
//!
//! * the per-site IP rules (`ratelimit::IpRules`) — a whitelist and a
//!   blacklist per site, matched by **longest prefix**;
//! * the origin guard's allowlist (`provider::SiteProviderConfig`) —
//!   the provider's published ranges ∪ the site's manual ranges,
//!   matched by plain membership.
//!
//! Both need the same parse semantics — a bare address is an exact
//! match, a CIDR is a range — so the parsing and the matching live
//! here rather than being written twice.
//!
//! The set is deliberately not concurrent: it is built once (at
//! index-build time or at range-fetch time) and then handed to the
//! request path as an `Arc`, so a reader never takes a lock.
//!
//! ## Why a prefix tree (issue #253)
//!
//! The rules used to be matched by scanning the whole list: the
//! origin guard compared the peer against every published range, and
//! the per-site IP rules did the same twice (whitelist and
//! blacklist). A site with a thousand rules paid a thousand
//! comparisons per request.
//!
//! The networks now live in a **binary prefix tree** (one per address
//! family). A lookup walks the address bit by bit — 32 steps for
//! IPv4, 128 for IPv6 — no matter how many networks the set holds,
//! and the deepest node on the path that carries a prefix length is
//! the longest matching prefix. The semantics are unchanged: the
//! tree stores the *masked* network address of every range, exactly
//! the interval the linear scan compared against.

use std::collections::HashSet;
use std::net::IpAddr;

use ipnet::IpNet;

/// A binary prefix tree over one address family's bits.
///
/// One node per prefix: the path to a node is the sequence of address
/// bits that lead to it, so a node at depth `d` stands for the
/// network "the first `d` bits of the address". A node that carries a
/// prefix length is the **end** of a range; a node without one is
/// only a step on the way to a longer range.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PrefixTree {
    /// The two children: the next bit is 0 or 1.
    children: [Option<Box<PrefixTree>>; 2],
    /// The prefix length of the range that ends at this node.
    terminal: Option<u8>,
}

impl PrefixTree {
    /// Add the range `network / prefix_len`.
    ///
    /// `network` must already be **masked** to `prefix_len` — the
    /// tree compares prefixes, so a range whose host bits are set
    /// would land on the wrong path.
    fn insert(&mut self, network: u128, bits: u8, prefix_len: u8) {
        let mut node = self;
        for depth in 0..prefix_len {
            let bit = ((network >> (bits - 1 - depth)) & 1) as usize;
            node = node.children[bit]
                .get_or_insert_with(|| Box::new(PrefixTree::default()))
                .as_mut();
        }
        node.terminal = Some(prefix_len);
    }

    /// The longest prefix in the tree that contains `addr`.
    fn longest_prefix(&self, addr: u128, bits: u8) -> Option<u8> {
        // A range that covers everything (`/0`) ends at the root.
        let mut best = self.terminal;
        let mut node = self;
        for depth in 0..bits {
            let bit = ((addr >> (bits - 1 - depth)) & 1) as usize;
            let Some(child) = node.children[bit].as_deref() else {
                break;
            };
            node = child;
            if let Some(len) = node.terminal {
                best = Some(len);
            }
        }
        best
    }
}

/// A set of IP addresses and CIDR ranges.
///
/// Membership is by longest prefix: a `/32` beats a `/8`. That is what
/// the IP rules need (a whitelist `/8` must not shadow a blacklist
/// `/32`); for plain membership — the origin guard — the rule reduces
/// to "is the address covered by any entry".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CidrSet {
    /// Bare addresses (an exact match).
    exact: HashSet<IpAddr>,
    /// CIDR ranges, in the order they were added.
    ///
    /// Kept as the **source of truth** for the canonical text form
    /// ([`CidrSet::to_cidrs`]) and for the set's equality: the
    /// prefix trees below are a derived view of them, and a view
    /// cannot reproduce the text a range was written in.
    nets: Vec<IpNet>,
    /// The IPv4 ranges, indexed for lookup.
    v4: PrefixTree,
    /// The IPv6 ranges, indexed for lookup.
    v6: PrefixTree,
}

impl CidrSet {
    /// An empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add an address or CIDR range.
    ///
    /// `"1.2.3.4"` is stored as an exact address, `"10.0.0.0/8"` as a
    /// range. Returns the normalised text form on success, or a
    /// human-readable error naming the offending value for a malformed
    /// one.
    pub fn insert(&mut self, cidr: &str) -> Result<String, String> {
        let trimmed = cidr.trim();
        if trimmed.is_empty() {
            return Err("empty CIDR".to_string());
        }
        if trimmed.contains('/') {
            let net: IpNet = trimmed
                .parse()
                .map_err(|e| format!("invalid CIDR '{trimmed}': {e}"))?;
            let text = net.to_string();
            if !self.nets.contains(&net) {
                self.nets.push(net);
                self.index(net);
            }
            Ok(text)
        } else {
            let ip: IpAddr = trimmed
                .parse()
                .map_err(|e| format!("invalid IP address '{trimmed}': {e}"))?;
            self.exact.insert(ip);
            Ok(ip.to_string())
        }
    }

    /// True when the set holds no entries at all.
    pub fn is_empty(&self) -> bool {
        self.exact.is_empty() && self.nets.is_empty()
    }

    /// Number of entries in the set.
    pub fn len(&self) -> usize {
        self.exact.len() + self.nets.len()
    }

    /// True when `ip` is covered by the set.
    ///
    /// An exact address matches itself; a CIDR matches every address
    /// inside it. The two families never overlap in practice (an
    /// address inside a range is not also stored as an exact entry),
    /// but both are checked so the answer is right either way.
    pub fn contains(&self, ip: IpAddr) -> bool {
        if self.exact.contains(&ip) {
            return true;
        }
        self.match_range(ip).is_some()
    }

    /// The length of the longest prefix in the set that contains
    /// `ip`, or `None` when the set does not match.
    ///
    /// An exact address matches with a prefix length of 32 (IPv4) or
    /// 128 (IPv6).
    pub fn longest_prefix(&self, ip: IpAddr) -> Option<u8> {
        if self.exact.contains(&ip) {
            return Some(if ip.is_ipv4() { 32 } else { 128 });
        }
        self.match_range(ip)
    }

    /// Index one range for lookup.
    ///
    /// The tree holds the **masked** network address — the interval
    /// the range covers — not the address the range was written with.
    /// `10.0.0.1/8` and `10.0.0.0/8` are the same range, and both
    /// have to match the same addresses.
    fn index(&mut self, net: IpNet) {
        match net.network() {
            IpAddr::V4(a) => self.v4.insert(u32::from(a).into(), 32, net.prefix_len()),
            IpAddr::V6(a) => self.v6.insert(u128::from(a), 128, net.prefix_len()),
        }
    }

    /// The longest prefix among the **ranges** that contains `ip`.
    ///
    /// The exact entries are not consulted here: they are answered
    /// by the callers, which give them their own prefix length.
    fn match_range(&self, ip: IpAddr) -> Option<u8> {
        match ip {
            IpAddr::V4(a) => self.v4.longest_prefix(u32::from(a).into(), 32),
            IpAddr::V6(a) => self.v6.longest_prefix(u128::from(a), 128),
        }
    }

    /// The canonical text form of every entry — the form the
    /// `site_origin_allow` / `provider_ip_lists` tables store.
    ///
    /// Sorted so the persisted form is stable between runs (the
    /// tables key on the text, so an unstable order would create
    /// spurious row churn).
    pub fn to_cidrs(&self) -> Vec<String> {
        let mut out: Vec<String> = self.exact.iter().map(|ip| ip.to_string()).collect();
        out.extend(self.nets.iter().map(|n| n.to_string()));
        out.sort();
        out
    }
}

/// Normalise the text form of an address or range (`1.2.3.4` or
/// `10.0.0.0/8`) into its canonical form.
///
/// This is the one place the canonicalisation lives: the admin UI
/// stores what it returns, and the loaders parse it back.
pub fn normalize_cidr(cidr: &str) -> Result<String, String> {
    let mut set = CidrSet::new();
    set.insert(cidr)
}

/// Whether `cidr` is a **default route** — `0.0.0.0/0` or `::/0`.
///
/// A default route matches every address of its family, so it is not
/// a range: it is "allow everything".
///
/// The origin guard refuses one. A provider's range endpoint that
/// goes offline answers with a notice and the two default routes,
/// and a guard that collected them would stop guarding — silently,
/// and in the direction of letting the whole internet through.
///
/// The check lives here rather than in [`CidrSet::insert`] because
/// the rate limiter's own IP rules are a different thing: a
/// `0.0.0.0/0` **blacklist** entry there means "block everything",
/// and it is legal.
pub fn is_default_route(cidr: &str) -> bool {
    let trimmed = cidr.trim();
    // A bare address is never a default route — only a `/0` range is.
    let Some((_addr, prefix)) = trimmed.rsplit_once('/') else {
        return false;
    };
    matches!(prefix.trim().parse::<u8>(), Ok(0))
}

#[cfg(test)]
mod tests;
