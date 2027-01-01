//! Shared destination checks for Core and the browser plugin.
use url::Url;

pub fn local_target(url: &Url) -> bool {
    use std::net::IpAddr;
    let address = match url.host() {
        Some(url::Host::Domain(host)) => {
            let host = host.trim_end_matches('.');
            return !host.contains('.')
                || host.ends_with(".localhost")
                || host.ends_with(".local")
                || host.ends_with(".home.arpa");
        }
        Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip).to_canonical(),
        None => return true,
    };
    match address {
        IpAddr::V4(ip) => {
            ip.is_loopback() || ip.is_unspecified() || ip.is_private() || ip.is_link_local()
        }
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
        }
    }
}

pub fn matches_exception(rule: &str, url: &Url) -> bool {
    if rule == "*" {
        return true;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.');
    if let Ok(net) = rule.parse::<ipnet::IpNet>() {
        return host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| net.contains(&ip));
    }
    let mut pattern = rule;
    if let Some((name, port)) = rule.rsplit_once(':')
        && (!name.contains(':') || name.ends_with(']'))
        && let Ok(port) = port.parse::<u16>()
    {
        if url.port_or_known_default() != Some(port) {
            return false;
        }
        pattern = name;
    }
    if pattern.contains('*') {
        // Windows ProxyOverride and KDE allow wildcard hosts.
        let mut tail = host;
        let mut parts = pattern.split('*');
        let Some(rest) = tail.strip_prefix(parts.next().unwrap_or_default()) else {
            return false;
        };
        tail = rest;
        let last = parts.next_back().unwrap_or_default();
        for piece in parts {
            let Some((_, rest)) = tail.split_once(piece) else {
                return false;
            };
            tail = rest;
        }
        return tail.ends_with(last);
    }
    let domain = pattern.trim_start_matches('.');
    host == domain
        || host.trim_matches(['[', ']']) == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}
